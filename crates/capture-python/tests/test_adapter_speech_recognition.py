from __future__ import annotations

import struct
import subprocess
import sys
import sysconfig
import threading
import types
import unittest

import capture_system_or_process_audio as cspa
from capture_system_or_process_audio.adapters import _core, speech_recognition as sr_adapter


class _MonoInt16SyntheticStream:
    """Deterministic 1-channel int16 (2 B/frame) stream double."""

    def __init__(self, samples: list[int]) -> None:
        self._raw = bytearray(struct.pack(f"<{len(samples)}h", *samples))
        self._pos = 0

    def input_handles(self) -> list[object]:
        return []

    def read_into(self, destination, frames: int, timeout_ms: int = 200, cancel=None):
        del timeout_ms, cancel
        avail_frames = (len(self._raw) - self._pos) // 2
        take = min(int(frames), avail_frames)
        mv = memoryview(destination).cast("B")
        nbytes = take * 2
        if nbytes > 0:
            mv[:nbytes] = self._raw[self._pos : self._pos + nbytes]
            self._pos += nbytes

        class _Out:
            pass

        out = _Out()
        out.frames = take
        out.failure = None
        out.reason = cspa.PartialReason.EOF if take == 0 else cspa.PartialReason.COMPLETE
        return out

    def stop(self, mode=None) -> None:
        del mode

    def wait_cleanup(self) -> bool:
        return True


class SpeechRecognitionAdapterTests(unittest.TestCase):
    def test_01_dynamic_isinstance_audio_source_and_attributes(self) -> None:
        mock_sr = types.ModuleType("speech_recognition")

        class MockAudioSource:
            pass

        mock_sr.AudioSource = MockAudioSource  # type: ignore[attr-defined]
        old_mod = sys.modules.get("speech_recognition")
        sys.modules["speech_recognition"] = mock_sr
        try:
            src = sr_adapter.make_audio_source(
                sample_rate=16_000,
                chunk_size=512,
                _stream_factory=lambda: _MonoInt16SyntheticStream(list(range(1024))),
            )
            self.assertIsInstance(src, MockAudioSource)
            self.assertIsInstance(src, sr_adapter.CspaAudioSource)
            self.assertEqual(src.SAMPLE_RATE, 16_000)
            self.assertEqual(src.SAMPLE_WIDTH, 2)
            self.assertEqual(src.CHUNK, 512)
            self.assertIsNone(src.stream)

            mic_src = sr_adapter.Microphone(
                sample_rate=16_000,
                chunk_size=256,
                _stream_factory=lambda: _MonoInt16SyntheticStream(list(range(512))),
            )
            self.assertIsInstance(mic_src, MockAudioSource)
            self.assertEqual(mic_src.targets[0].kind, cspa.TargetKind.DEFAULT_INPUT)

            loop_src = sr_adapter.LoopbackSource(
                sample_rate=16_000,
                chunk_size=256,
                _stream_factory=lambda: _MonoInt16SyntheticStream(list(range(512))),
            )
            self.assertIsInstance(loop_src, MockAudioSource)
            self.assertEqual(loop_src.targets[0].kind, cspa.TargetKind.DEFAULT_OUTPUT)
        finally:
            if old_mod is None:
                sys.modules.pop("speech_recognition", None)
            else:
                sys.modules["speech_recognition"] = old_mod

    def test_02_recognizer_chunk_reads_reentry_guard_and_eof(self) -> None:
        samples = [((i * 37) % 20000) - 10000 for i in range(1200)]
        src = sr_adapter.LoopbackSource(
            sample_rate=16_000,
            chunk_size=512,
            _stream_factory=lambda: _MonoInt16SyntheticStream(samples),
        )

        with src as entered:
            self.assertIs(entered, src)
            self.assertIsNotNone(src.stream)
            # Nested __enter__ while active must raise AssertionError matching SpeechRecognition:
            with self.assertRaises(AssertionError):
                src.__enter__()

            assert src.stream is not None
            b1 = src.stream.read(512)
            self.assertEqual(len(b1), 1024)
            self.assertEqual(list(struct.unpack("<512h", b1)), samples[:512])

            b2 = src.stream.read(512)
            self.assertEqual(len(b2), 1024)
            self.assertEqual(list(struct.unpack("<512h", b2)), samples[512:1024])

            b_tail = src.stream.read(512)
            self.assertEqual(len(b_tail), 176 * 2)
            self.assertEqual(list(struct.unpack("<176h", b_tail)), samples[1024:])

            # Subsequent read at EOF returns b"" so Recognizer.record/listen terminates cleanly:
            self.assertEqual(src.stream.read(512), b"")

        self.assertIsNone(src.stream)

    def test_03_listen_in_background_worker_thread_enter_and_no_pyaudio_no_numpy(self) -> None:
        # Constructed on main thread, entered inside spawned worker thread (listen_in_background pattern):
        src = sr_adapter.Microphone(
            sample_rate=16_000,
            chunk_size=256,
            _stream_factory=lambda: _MonoInt16SyntheticStream([100] * 512),
        )
        captured: list[int] = []
        done = threading.Event()

        def bg_worker() -> None:
            with src as s:
                assert s.stream is not None
                chunk = s.stream.read(s.CHUNK)
                captured.append(len(chunk))
            done.set()

        t = threading.Thread(target=bg_worker)
        t.start()
        self.assertTrue(done.wait(timeout=5.0))
        t.join(timeout=5.0)
        self.assertEqual(captured, [512])
        self.assertIsNone(src.stream)

        # Subprocess check blocking BOTH numpy and pyaudio:
        code = (
            "import sys\n"
            "sys.modules['numpy'] = None\n"
            "sys.modules['pyaudio'] = None\n"
            "import capture_system_or_process_audio as cspa\n"
            "from capture_system_or_process_audio.adapters import speech_recognition as sra\n"
            "svc = cspa.DiscoveryService(os=cspa.PlatformOs.LINUX)\n"
            "svc.seed_demo_inventory()\n"
            "from capture_system_or_process_audio.adapters import _core\n"
            "names = sra.Microphone.list_microphone_names(_table=_core.DeviceIndexTable.from_service(svc))\n"
            "assert len(names) == 2\n"
        )
        proc = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, check=False)
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_04_eight_thread_free_threaded_concurrency(self) -> None:
        if sysconfig.get_config_var("Py_GIL_DISABLED") == 1 and hasattr(sys, "_is_gil_enabled"):
            self.assertFalse(sys._is_gil_enabled())

        num_threads = 8
        barrier = threading.Barrier(num_threads)
        errors: list[str] = []
        lock = threading.Lock()

        def worker() -> None:
            try:
                barrier.wait(timeout=10.0)
                for _ in range(15):
                    src = sr_adapter.LoopbackSource(
                        sample_rate=16_000,
                        chunk_size=128,
                        _stream_factory=lambda: _MonoInt16SyntheticStream(list(range(256))),
                    )
                    with src as s:
                        assert s.stream is not None
                        raw = s.stream.read(256)
                        if len(raw) != 512:
                            raise AssertionError(f"bad len {len(raw)}")
            except BaseException as exc:
                with lock:
                    errors.append(repr(exc))

        threads = [threading.Thread(target=worker) for _ in range(num_threads)]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=20.0)
        self.assertEqual(errors, [])


if __name__ == "__main__":
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(SpeechRecognitionAdapterTests)
    runner = unittest.TextTestRunner(stream=sys.stdout, verbosity=2)
    res = runner.run(suite)
    sys.exit(0 if res.wasSuccessful() else 1)
