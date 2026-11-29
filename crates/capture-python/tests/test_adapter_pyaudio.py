from __future__ import annotations

import struct
import subprocess
import sys
import sysconfig
import threading
import time
import unittest

import capture_system_or_process_audio as cspa
from capture_system_or_process_audio.adapters import _core, pyaudio as pa


class PyAudioAdapterTests(unittest.TestCase):
    def _seeded_table(self) -> _core.DeviceIndexTable:
        svc = cspa.DiscoveryService(os=cspa.PlatformOs.WINDOWS)
        svc.seed_demo_inventory()
        return _core.DeviceIndexTable.from_service(svc)

    def test_01_constants_sample_sizes_and_format_from_width_footgun_parity(self) -> None:
        self.assertEqual(pa.paFloat32, 1)
        self.assertEqual(pa.paInt32, 2)
        self.assertEqual(pa.paInt24, 4)
        self.assertEqual(pa.paInt16, 8)
        self.assertEqual(pa.paInt8, 16)
        self.assertEqual(pa.paUInt8, 32)
        self.assertEqual(pa.paContinue, 0)
        self.assertEqual(pa.paComplete, 1)
        self.assertEqual(pa.paAbort, 2)
        self.assertEqual(pa.paInputOverflowed, -9981)
        self.assertIs(pa.PyAudio.Stream, pa.Stream)

        self.assertEqual(pa.get_sample_size(pa.paFloat32), 4)
        self.assertEqual(pa.get_sample_size(pa.paInt32), 4)
        self.assertEqual(pa.get_sample_size(pa.paInt24), 3)
        self.assertEqual(pa.get_sample_size(pa.paInt16), 2)
        self.assertEqual(pa.get_sample_size(pa.paInt8), 1)
        self.assertEqual(pa.get_sample_size(pa.paUInt8), 1)

        # Critical upstream parity: width == 4 returns paFloat32, NOT paInt32!
        self.assertEqual(pa.get_format_from_width(1, unsigned=True), pa.paUInt8)
        self.assertEqual(pa.get_format_from_width(1, unsigned=False), pa.paInt8)
        self.assertEqual(pa.get_format_from_width(2), pa.paInt16)
        self.assertEqual(pa.get_format_from_width(3), pa.paInt24)
        self.assertEqual(pa.get_format_from_width(4), pa.paFloat32)

    def test_02_all_six_formats_exact_byte_lengths_and_zero_numpy_requirement(self) -> None:
        table = self._seeded_table()
        cases = [
            (pa.paFloat32, "f32", 4),
            (pa.paInt32, "i32", 4),
            (pa.paInt24, "i24", 3),
            (pa.paInt16, "i16", 2),
            (pa.paInt8, "i16", 1),
            (pa.paUInt8, "i16", 1),
        ]
        with pa.PyAudio(_device_table=table) as p:
            for fmt_const, synth_fmt, width_b in cases:
                with p.open(
                    format=fmt_const,
                    channels=2,
                    rate=48_000,
                    input=True,
                    frames_per_buffer=512,
                    _stream_factory=lambda sf=synth_fmt: cspa._synthetic_mixed_demo(
                        sample_format=sf, active_batches=2
                    ),
                ) as st:
                    data = st.read(512, exception_on_overflow=False)
                    self.assertIsInstance(data, bytes)
                    self.assertEqual(len(data), 512 * 2 * width_b)

        # Verify pure-stdlib execution when numpy is completely blocked:
        code = (
            "import sys\n"
            "sys.modules['numpy'] = None\n"
            "import capture_system_or_process_audio as cspa\n"
            "from capture_system_or_process_audio.adapters import pyaudio as pa\n"
            "with pa.PyAudio() as p:\n"
            "    with p.open(format=pa.paInt16, channels=2, rate=48000, input=True, "
            "_stream_factory=lambda: cspa._synthetic_mixed_demo(sample_format='i16', active_batches=1)) as s:\n"
            "        raw = s.read(256)\n"
            "        assert len(raw) == 256 * 2 * 2\n"
        )
        proc = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, check=False)
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_03_overflow_exception_modes_and_closed_stream_errors(self) -> None:
        table = self._seeded_table()
        with pa.PyAudio(_device_table=table) as p:
            # 1. exception_on_overflow=True raises OSError(-9981) without destroying stream by default:
            st = p.open(
                format=pa.paFloat32,
                channels=2,
                rate=48_000,
                input=True,
                _stream_factory=lambda: cspa._synthetic_failure_demo(cspa.FailureKind.QUEUE_OVERFLOW),
            )
            _, buf = st._session.current_handles()
            threading.Timer(0.02, buf.cancel).start()
            with self.assertRaises(OSError) as ctx:
                st.read(16, exception_on_overflow=True)
            self.assertEqual(ctx.exception.errno, pa.paInputOverflowed)
            self.assertFalse(st._session.closed)
            st.close()

            # 2. close_on_overflow_exception=True closes stream on overflow (strict C-PyAudio mode):
            st_strict = p.open(
                format=pa.paFloat32,
                channels=2,
                rate=48_000,
                input=True,
                close_on_overflow_exception=True,
                _stream_factory=lambda: cspa._synthetic_failure_demo(cspa.FailureKind.POOL_EXHAUSTION),
            )
            _, buf2 = st_strict._session.current_handles()
            threading.Timer(0.02, buf2.cancel).start()
            with self.assertRaises(OSError) as ctx2:
                st_strict.read(16, exception_on_overflow=True)
            self.assertEqual(ctx2.exception.errno, pa.paInputOverflowed)
            self.assertTrue(st_strict._session.closed)
            with self.assertRaises(OSError) as closed_ctx:
                st_strict.read(16)
            self.assertEqual(closed_ctx.exception.errno, pa.paBadStreamPtr)

            # 3. exception_on_overflow=False suppresses OSError(-9981):
            st_ignore = p.open(
                format=pa.paFloat32,
                channels=2,
                rate=48_000,
                input=True,
                _stream_factory=lambda: cspa._synthetic_failure_demo(cspa.FailureKind.QUEUE_OVERFLOW),
            )
            _, buf3 = st_ignore._session.current_handles()
            threading.Timer(0.02, buf3.cancel).start()
            res_bytes = st_ignore.read(16, exception_on_overflow=False)
            self.assertEqual(res_bytes, b"")
            st_ignore.close()

    def test_04_stream_callback_snake_case_time_info_flags_and_tuple_validation(self) -> None:
        table = self._seeded_table()
        seen_chunks: list[bytes] = []
        seen_keys: set[str] = set()

        def good_cb(in_data, frame_count, time_info, status_flags):
            seen_keys.update(time_info.keys())
            assert in_data is not None and len(in_data) == frame_count * 8
            seen_chunks.append(in_data)
            if len(seen_chunks) >= 3:
                return (None, pa.paComplete)
            return (None, pa.paContinue)

        with pa.PyAudio(_device_table=table) as p:
            st = p.open(
                format=pa.paFloat32,
                channels=2,
                rate=48_000,
                input=True,
                frames_per_buffer=200,
                stream_callback=good_cb,
                _stream_factory=lambda: cspa._synthetic_mixed_demo(sample_format="f32", active_batches=3),
            )
            # Calling read() on a callback stream must raise paCanNotReadFromACallbackStream:
            with self.assertRaises(OSError) as rd_err:
                st.read(200)
            self.assertEqual(rd_err.exception.errno, pa.paCanNotReadFromACallbackStream)

            deadline = time.perf_counter() + 3.0
            while st.is_active() and time.perf_counter() < deadline:
                time.sleep(0.01)
            self.assertFalse(st.is_active())
            self.assertTrue(st.is_stopped())
            self.assertEqual(len(seen_chunks), 3)
            self.assertEqual(
                seen_keys,
                {"input_buffer_adc_time", "current_time", "output_buffer_dac_time"},
            )
            st.close()

            # Invalid callback return (bare int instead of 2-tuple) aborts stream & records TypeError:
            def bad_cb(in_data, frame_count, time_info, status_flags):
                return pa.paContinue  # type: ignore[return-value]

            st_bad = p.open(
                format=pa.paFloat32,
                channels=2,
                rate=48_000,
                input=True,
                stream_callback=bad_cb,
                _stream_factory=lambda: cspa._synthetic_mixed_demo(sample_format="f32", active_batches=2),
            )
            deadline = time.perf_counter() + 3.0
            while st_bad.is_active() and time.perf_counter() < deadline:
                time.sleep(0.01)
            self.assertIsInstance(st_bad.last_callback_error, TypeError)
            st_bad.close()

    def test_05_pyaudiowpatch_loopback_helpers_and_silent_get_read_available(self) -> None:
        table = self._seeded_table()
        with pa.PyAudio(_device_table=table) as p:
            self.assertEqual(p.get_device_count(), 2)
            def_in = p.get_default_input_device_info()
            self.assertFalse(def_in["isLoopbackDevice"])

            loops = list(p.get_loopback_device_info_generator())
            self.assertEqual(len(loops), 1)
            self.assertTrue(loops[0]["isLoopbackDevice"])

            wasapi_loop = p.get_default_wasapi_loopback()
            self.assertTrue(wasapi_loop["isLoopbackDevice"])

            # Opening with start=False + input_device_index=wasapi_loop["index"] resolves to DefaultOutput(FOLLOW)!
            st_loop = p.open(
                format=pa.paInt16,
                channels=2,
                rate=16_000,
                input=True,
                input_device_index=wasapi_loop["index"],
                start=False,
            )
            assert st_loop._session.request is not None
            self.assertEqual(st_loop._session.request.targets[0].kind, cspa.TargetKind.DEFAULT_OUTPUT)
            self.assertTrue(st_loop.is_stopped())
            st_loop.close()

            # Verify get_read_available() advances on idle silence without livelock:
            with p.open(
                format=pa.paInt16,
                channels=2,
                rate=48_000,
                input=True,
                idle_grace_ns=5_000_000,
                _stream_factory=lambda: cspa._synthetic_mixed_demo(
                    sample_format="i16",
                    silence_on_idle=True,
                    idle_grace_ns=5_000_000,
                    active_batches=0,
                ),
            ) as st_idle:
                deadline = time.perf_counter() + 0.3
                while st_idle.get_read_available() < 480 and time.perf_counter() < deadline:
                    time.sleep(0.004)
                self.assertGreaterEqual(st_idle.get_read_available(), 480)
                chunk = st_idle.read(480, exception_on_overflow=False)
                self.assertEqual(len(chunk), 480 * 4)

    def test_06_eight_thread_free_threaded_concurrency(self) -> None:
        if sysconfig.get_config_var("Py_GIL_DISABLED") == 1 and hasattr(sys, "_is_gil_enabled"):
            self.assertFalse(sys._is_gil_enabled())

        table = self._seeded_table()
        num_threads = 8
        barrier = threading.Barrier(num_threads)
        errors: list[str] = []
        lock = threading.Lock()

        def worker() -> None:
            try:
                barrier.wait(timeout=10.0)
                with pa.PyAudio(_device_table=table) as p:
                    for _ in range(12):
                        with p.open(
                            format=pa.paFloat32,
                            channels=2,
                            rate=48_000,
                            input=True,
                            _stream_factory=cspa._synthetic_segmented_demo,
                        ) as st:
                            raw = st.read(4)
                            if struct.unpack("<8f", raw) != (0.25, -0.25, 0.5, -0.5, 0.75, -0.75, 1.0, -1.0):
                                raise AssertionError("unexpected samples in concurrent PyAudio read")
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
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(PyAudioAdapterTests)
    runner = unittest.TextTestRunner(stream=sys.stdout, verbosity=2)
    res = runner.run(suite)
    sys.exit(0 if res.wasSuccessful() else 1)
