from __future__ import annotations

import asyncio
import fractions
import struct
import subprocess
import sys
import sysconfig
import threading
import types
import unittest

import capture_system_or_process_audio as cspa
from capture_system_or_process_audio.adapters import _core, stt


def _has_numpy() -> bool:
    try:
        import numpy  # noqa: F401

        return True
    except ImportError:
        return False


class _MonoStreamDouble:
    """Deterministic 1-channel float32 or int16 stream double with odd native chunking."""

    def __init__(self, raw_bytes: bytes, bytes_per_frame: int, chunk_frames: int = 137) -> None:
        self._raw = raw_bytes
        self._bpf = bytes_per_frame
        self._chunk = chunk_frames
        self._pos = 0

    def input_handles(self) -> list[object]:
        return []

    def read_into(self, destination, frames: int, timeout_ms: int = 200, cancel=None):
        del timeout_ms, cancel
        avail = (len(self._raw) - self._pos) // self._bpf
        take = min(int(frames), self._chunk, avail)
        mv = memoryview(destination).cast("B")
        nbytes = take * self._bpf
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


class SttAdapterTests(unittest.TestCase):
    @unittest.skipUnless(_has_numpy(), "NumPy required for WhisperStream & VadStream tests")
    def test_01_whisper_stream_sync_and_async_50pct_overlap_sliding_windows(self) -> None:
        import numpy as np

        # 2,400 samples @ 16 kHz (0.15 s), window = 0.05 s (800 samples), step = 0.025 s (400 samples)
        # Expected 5 exact overlapping windows: [0:800], [400:1200], [800:1600], [1200:2000], [1600:2400]
        ref = np.linspace(-0.9, 0.9, 2400, dtype=np.float32)
        raw_bytes = ref.tobytes()

        windows = list(
            stt.iter_whisper_chunks(
                window_seconds=0.05,
                step_seconds=0.025,
                sample_rate=16_000,
                _stream_factory=lambda: _MonoStreamDouble(raw_bytes, bytes_per_frame=4, chunk_frames=137),
            )
        )
        self.assertEqual(len(windows), 5)
        for idx, win in enumerate(windows):
            self.assertEqual(win.ndim, 1)
            self.assertEqual(win.shape, (800,))
            self.assertEqual(win.dtype, np.float32)
            start = idx * 400
            np.testing.assert_array_equal(win, ref[start : start + 800])

        # Mutating a yielded window must NOT corrupt subsequent windows:
        windows[0][:] = 99.0
        np.testing.assert_array_equal(windows[1][:400], ref[400:800])

        # Asyncio iterator parity:
        async def _collect_async() -> list[Any]:
            out = []
            async for w in stt.aiter_whisper_chunks(
                window_seconds=0.05,
                step_seconds=0.025,
                sample_rate=16_000,
                _stream_factory=lambda: _MonoStreamDouble(raw_bytes, bytes_per_frame=4, chunk_frames=113),
            ):
                out.append(w)
            return out

        async_windows = asyncio.run(_collect_async())
        self.assertEqual(len(async_windows), 5)
        for w_sync, w_async in zip(
            [ref[i * 400 : i * 400 + 800] for i in range(5)],
            async_windows,
            strict=True,
        ):
            np.testing.assert_array_equal(w_sync, w_async)

    @unittest.skipUnless(_has_numpy(), "NumPy required for VadStream tests")
    def test_02_vad_stream_silero_512_float32_and_webrtc_480_int16(self) -> None:
        import numpy as np

        # 1,600 samples -> 3 full 512-sample Silero VAD frames (1,536 samples); partial 64-sample tail dropped cleanly
        f32_src = np.arange(1600, dtype=np.float32) / 1600.0
        with stt.VadStream(
            frame_length=512,
            sample_rate=16_000,
            dtype="float32",
            _stream_factory=lambda: _MonoStreamDouble(f32_src.tobytes(), bytes_per_frame=4, chunk_frames=200),
        ) as vs:
            frames = list(vs)
        self.assertEqual(len(frames), 3)
        for i, fr in enumerate(frames):
            self.assertEqual(fr.shape, (512,))
            self.assertEqual(fr.dtype, np.float32)
            np.testing.assert_array_equal(fr, f32_src[i * 512 : (i + 1) * 512])

        # WebRTC 480-sample int16 frames:
        i16_src = np.arange(-480, 480, dtype=np.int16)
        with stt.VadStream(
            frame_length=480,
            sample_rate=16_000,
            dtype="int16",
            _stream_factory=lambda: _MonoStreamDouble(i16_src.tobytes(), bytes_per_frame=2, chunk_frames=191),
        ) as vs16:
            frames16 = list(vs16)
        self.assertEqual(len(frames16), 2)
        np.testing.assert_array_equal(frames16[0], i16_src[:480])
        np.testing.assert_array_equal(frames16[1], i16_src[480:])

    def test_03_pvrecorder_drop_in_list_int_and_no_numpy_isolation(self) -> None:
        expected = [((i * 19) % 30000) - 15000 for i in range(1024)]
        raw = struct.pack("<1024h", *expected)

        svc = cspa.DiscoveryService(os=cspa.PlatformOs.WINDOWS)
        svc.seed_demo_inventory()
        table = _core.DeviceIndexTable.from_service(svc)
        devs = stt.PvRecorder.get_available_devices(_table=table)
        self.assertEqual(len(devs), 2)

        rec = stt.PvRecorder(
            frame_length=512,
            device_index=-1,
            _device_table=table,
            _stream_factory=lambda: _MonoStreamDouble(raw, bytes_per_frame=2, chunk_frames=150),
        )
        self.assertEqual(rec.sample_rate, 16_000)
        self.assertEqual(rec.frame_length, 512)
        self.assertFalse(rec.is_recording)
        with self.assertRaises(RuntimeError):
            rec.read()

        rec.start()
        self.assertTrue(rec.is_recording)
        f1 = rec.read()
        f2 = rec.read()
        self.assertIsInstance(f1, list)
        self.assertEqual(f1, expected[:512])
        self.assertEqual(f2, expected[512:1024])
        rec.stop()
        self.assertFalse(rec.is_recording)
        rec.delete()

        # Subprocess check confirming PvRecorder works when numpy is blocked:
        code = (
            "import struct, sys\n"
            "sys.modules['numpy'] = None\n"
            "import capture_system_or_process_audio as cspa\n"
            "from capture_system_or_process_audio.adapters import stt\n"
            "assert stt.PvRecorder is not None\n"
        )
        proc = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, check=False)
        self.assertEqual(proc.returncode, 0, proc.stderr)

    @unittest.skipUnless(_has_numpy(), "NumPy required for PyAV frame tests")
    def test_04_pyav_packed_and_planar_shapes_and_mock_audio_frame(self) -> None:
        import numpy as np

        mgr = cspa._synthetic_segmented_demo()
        out = mgr.read(4, 50, None)
        blk = out.blocks[0]  # 2 stereo float32 frames: [[0.25, -0.25], [0.5, -0.5]]

        packed, p_fmt, p_lay = stt.reshape_for_pyav(blk, planar=False)
        self.assertEqual(packed.shape, (1, 4))
        self.assertEqual(p_fmt, "flt")
        self.assertEqual(p_lay, "stereo")
        np.testing.assert_allclose(packed, np.array([[0.25, -0.25, 0.5, -0.5]], dtype=np.float32))

        planar, pl_fmt, pl_lay = stt.reshape_for_pyav(blk, planar=True)
        self.assertEqual(planar.shape, (2, 2))
        self.assertTrue(planar.flags.c_contiguous)
        self.assertEqual(pl_fmt, "fltp")
        self.assertEqual(pl_lay, "stereo")
        np.testing.assert_allclose(planar, np.array([[0.25, 0.5], [-0.25, -0.5]], dtype=np.float32))
        mgr.stop(cspa.StopMode.ABORT)

        # Mock PyAV `av.AudioFrame.from_ndarray` contract check:
        mock_av = types.ModuleType("av")

        class MockAudioFrame:
            def __init__(self, array, format: str, layout: str) -> None:
                # Enforce PyAV's exact shape rule!
                if not format.endswith("p") and array.shape[0] != 1:
                    raise ValueError("Expected packed array.shape[0] to equal 1")
                self.array = array
                self.format = format
                self.layout = layout
                self.sample_rate = 0
                self.pts = None
                self.time_base = None

            @classmethod
            def from_ndarray(cls, array, format: str = "s16", layout: str = "stereo"):
                return cls(array, format=format, layout=layout)

        mock_av.AudioFrame = MockAudioFrame  # type: ignore[attr-defined]
        old_av = sys.modules.get("av")
        sys.modules["av"] = mock_av
        try:
            s16_2d = np.array([[100, -100], [200, -200], [300, -300]], dtype=np.int16)
            fr = stt.to_pyav_frame(s16_2d, sample_rate=48_000, pts=960, planar=False)
            self.assertEqual(fr.format, "s16")
            self.assertEqual(fr.layout, "stereo")
            self.assertEqual(fr.array.shape, (1, 6))
            self.assertEqual(fr.sample_rate, 48_000)
            self.assertEqual(fr.pts, 960)
            self.assertEqual(fr.time_base, fractions.Fraction(1, 48_000))
        finally:
            if old_av is None:
                sys.modules.pop("av", None)
            else:
                sys.modules["av"] = old_av

    def test_05_eight_thread_free_threaded_concurrency(self) -> None:
        if sysconfig.get_config_var("Py_GIL_DISABLED") == 1 and hasattr(sys, "_is_gil_enabled"):
            self.assertFalse(sys._is_gil_enabled())

        raw = struct.pack("<256h", *range(256))
        num_threads = 8
        barrier = threading.Barrier(num_threads)
        errors: list[str] = []
        lock = threading.Lock()

        def worker() -> None:
            try:
                barrier.wait(timeout=10.0)
                for _ in range(15):
                    with stt.PvRecorder(
                        frame_length=256,
                        _stream_factory=lambda: _MonoStreamDouble(raw, bytes_per_frame=2, chunk_frames=100),
                    ) as rec:
                        vals = rec.read()
                        if vals != list(range(256)):
                            raise AssertionError("PvRecorder concurrent mismatch")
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
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(SttAdapterTests)
    runner = unittest.TextTestRunner(stream=sys.stdout, verbosity=2)
    res = runner.run(suite)
    sys.exit(0 if res.wasSuccessful() else 1)
