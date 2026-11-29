from __future__ import annotations

import struct
import subprocess
import sys
import sysconfig
import threading
import time
import unittest

import capture_system_or_process_audio as cspa
from capture_system_or_process_audio.adapters import _core, sounddevice as sd


def _has_numpy() -> bool:
    try:
        import numpy  # noqa: F401

        return True
    except ImportError:
        return False


class _SyntheticMonoStream:
    """Deterministic 1-channel float32 stream double for mono (frames, 1) tests."""

    def __init__(self, samples: list[float]) -> None:
        self._raw = bytearray(struct.pack(f"<{len(samples)}f", *samples))
        self._pos = 0

    def input_handles(self) -> list[object]:
        return []

    def read_into(self, destination, frames: int, timeout_ms: int = 200, cancel=None):
        del timeout_ms, cancel
        avail_frames = (len(self._raw) - self._pos) // 4
        take = min(int(frames), avail_frames)
        mv = memoryview(destination).cast("B")
        nbytes = take * 4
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


class SoundDeviceAdapterTests(unittest.TestCase):
    def setUp(self) -> None:
        sd.default.reset()

    def test_01_callback_flags_bitwise_bool_and_str_semantics(self) -> None:
        f0 = sd.CallbackFlags()
        self.assertFalse(bool(f0))
        self.assertEqual(str(f0), "")
        self.assertEqual(repr(f0), "<sounddevice.CallbackFlags>")

        f1 = sd.CallbackFlags()
        f1.input_overflow = True
        self.assertTrue(bool(f1))
        self.assertTrue(f1.input_overflow)
        self.assertFalse(f1.input_underflow)
        self.assertEqual(str(f1), "input overflow")

        acc = sd.CallbackFlags()
        acc |= f1
        self.assertEqual(acc, f1)
        f2 = sd.CallbackFlags()
        f2.input_underflow = True
        both = acc | f2
        self.assertEqual(str(both), "input underflow, input overflow")

    def test_02_deferred_start_and_fail_fast_inspect_validation(self) -> None:
        # 'int24' must be rejected on InputStream (NumPy has no 3-byte int scalar)
        if _has_numpy():
            with self.assertRaises(ValueError):
                sd.InputStream(samplerate=48_000, channels=2, dtype="int24")

        # Unsupported 3-channel OutputConverter fails immediately at RawInputStream.__init__:
        with self.assertRaises((ValueError, RuntimeError)):
            sd.RawInputStream(samplerate=48_000, channels=3, dtype="int16")

        # Deferred start: stopped == True, active == False until start() or __enter__:
        raw_s = sd.RawInputStream(
            samplerate=48_000,
            channels=2,
            dtype="float32",
            _stream_factory=cspa._synthetic_segmented_demo,
        )
        self.assertTrue(raw_s.stopped)
        self.assertFalse(raw_s.active)
        self.assertFalse(raw_s.closed)
        self.assertEqual(raw_s.samplerate, 48_000.0)
        self.assertEqual(raw_s.samplesize, 4)
        with self.assertRaises(sd.PortAudioError):
            raw_s.read(2)

        with raw_s:
            self.assertTrue(raw_s.active)
            buf, ovf = raw_s.read(3)
            self.assertFalse(ovf)
            self.assertEqual(len(buf), 24)
            self.assertEqual(struct.unpack("<6f", bytes(buf)), (0.25, -0.25, 0.5, -0.5, 0.75, -0.75))
        self.assertTrue(raw_s.closed)
        self.assertFalse(raw_s.active)

    def test_03_raw_input_stream_int24_int8_uint8_and_no_numpy_isolation(self) -> None:
        # Subprocess test blocking numpy completely while exercising RawInputStream('int24'):
        code = (
            "import sys\n"
            "sys.modules['numpy'] = None\n"
            "import capture_system_or_process_audio as cspa\n"
            "from capture_system_or_process_audio.adapters import sounddevice as sd\n"
            "factory = lambda: cspa._synthetic_mixed_demo(sample_format='i24', active_batches=2)\n"
            "with sd.RawInputStream(samplerate=48000, channels=2, dtype='int24', _stream_factory=factory) as s:\n"
            "    assert s.samplesize == 3\n"
            "    data, ovf = s.read(500)\n"
            "    assert not ovf\n"
            "    assert len(data) == 500 * 2 * 3\n"
        )
        proc = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, check=False)
        self.assertEqual(proc.returncode, 0, proc.stderr)

        # Also test int8 and uint8 on RawInputStream:
        s_i8 = sd.RawInputStream(
            samplerate=48_000,
            channels=2,
            dtype="int8",
            _stream_factory=lambda: cspa._synthetic_mixed_demo(sample_format="i16", active_batches=1),
        )
        with s_i8:
            d_i8, ovf = s_i8.read(100)
            self.assertFalse(ovf)
            self.assertEqual(len(d_i8), 200)

        s_u8 = sd.RawInputStream(
            samplerate=48_000,
            channels=2,
            dtype="uint8",
            _stream_factory=lambda: cspa._synthetic_mixed_demo(sample_format="i16", active_batches=1),
        )
        with s_u8:
            d_u8, ovf = s_u8.read(100)
            self.assertFalse(ovf)
            self.assertEqual(len(d_u8), 200)

    @unittest.skipUnless(_has_numpy(), "NumPy required for InputStream ndarray tests")
    def test_04_input_stream_2d_shapes_writable_pull_and_dtypes(self) -> None:
        import numpy as np

        # Stereo float32 pull across segment boundary:
        with sd.InputStream(
            samplerate=48_000,
            channels=2,
            dtype="float32",
            _stream_factory=cspa._synthetic_segmented_demo,
        ) as stream:
            arr, ovf = stream.read(4)
            self.assertFalse(ovf)
            self.assertEqual(arr.shape, (4, 2))
            self.assertEqual(arr.dtype, np.float32)
            self.assertTrue(arr.flags.writeable)
            self.assertTrue(arr.flags.c_contiguous)
            np.testing.assert_allclose(
                arr,
                np.array([[0.25, -0.25], [0.5, -0.5], [0.75, -0.75], [1.0, -1.0]], dtype=np.float32),
            )

        # Test 2ch dtypes int16, int32, int8, uint8:
        for dt, sp_fmt, np_dt in (
            ("int16", "i16", np.int16),
            ("int32", "i32", np.int32),
            ("int8", "i16", np.int8),
            ("uint8", "i16", np.uint8),
        ):
            with sd.InputStream(
                samplerate=48_000,
                channels=2,
                dtype=dt,
                _stream_factory=lambda sf=sp_fmt: cspa._synthetic_mixed_demo(sample_format=sf, active_batches=2),
            ) as st:
                out, ovf = st.read(600)
                self.assertFalse(ovf)
                self.assertEqual(out.shape, (600, 2))
                self.assertEqual(out.dtype, np_dt)
                self.assertTrue(out.flags.writeable)

        # Verify channels=1 produces strict 2D (frames, 1) with exact sample values:
        mono_vals = [float(i) / 240.0 for i in range(300)]
        with sd.InputStream(
            samplerate=16_000,
            channels=1,
            dtype="float32",
            _stream_factory=lambda: _SyntheticMonoStream(mono_vals),
        ) as mono_st:
            empty_mono, _ = mono_st.read(0)
            self.assertEqual(empty_mono.shape, (0, 1))
            got_mono, _ = mono_st.read(240)
            self.assertEqual(got_mono.shape, (240, 1))
            self.assertEqual(got_mono.ndim, 2)
            np.testing.assert_allclose(got_mono[:, 0], np.array(mono_vals[:240], dtype=np.float32))

    @unittest.skipUnless(_has_numpy(), "NumPy required for InputStream callback tests")
    def test_05_callback_modes_zero_copy_blocksize0_fixed_blocksize_and_stop_exceptions(self) -> None:
        # 1. blocksize=0 zero-copy callback + CallbackStop + finished_callback firing once:
        seen_shapes: list[tuple[int, ...]] = []
        seen_times: list[float] = []
        finished = threading.Event()
        finish_count = 0

        def on_done() -> None:
            nonlocal finish_count
            finish_count += 1
            finished.set()

        def cb_zero(indata, frames, time_info, status) -> None:
            seen_shapes.append(indata.shape)
            seen_times.append(time_info.inputBufferAdcTime)
            if len(seen_shapes) >= 2:
                raise sd.CallbackStop

        st0 = sd.InputStream(
            samplerate=48_000,
            channels=2,
            dtype="float32",
            blocksize=0,
            callback=cb_zero,
            finished_callback=on_done,
            _stream_factory=lambda: cspa._synthetic_mixed_demo(sample_format="f32", active_batches=4),
        )
        st0.start()
        self.assertTrue(finished.wait(timeout=3.0))
        st0.close()
        self.assertEqual(seen_shapes, [(480, 2), (480, 2)])
        self.assertAlmostEqual(seen_times[0], 0.0, places=6)
        self.assertAlmostEqual(seen_times[1], 480.0 / 48_000.0, places=6)
        self.assertEqual(finish_count, 1)

        # 2. blocksize=256 exact-frame callback + CallbackAbort:
        fixed_counts: list[int] = []
        aborted = threading.Event()

        def cb_fixed(indata, frames, time_info, status) -> None:
            fixed_counts.append(frames)
            if indata.shape != (256, 2):
                raise AssertionError(f"Expected (256, 2), got {indata.shape}")
            if len(fixed_counts) >= 3:
                raise sd.CallbackAbort

        st_fixed = sd.InputStream(
            samplerate=48_000,
            channels=2,
            dtype="float32",
            blocksize=256,
            callback=cb_fixed,
            finished_callback=aborted.set,
            _stream_factory=lambda: cspa._synthetic_mixed_demo(sample_format="f32", active_batches=3),
        )
        with st_fixed:
            self.assertTrue(aborted.wait(timeout=3.0))
        self.assertEqual(fixed_counts, [256, 256, 256])

    def test_06_silent_loopback_liveness_and_read_available(self) -> None:
        t0 = time.perf_counter()
        with sd.RawInputStream(
            samplerate=48_000,
            channels=2,
            dtype="float32",
            idle_grace_ns=5_000_000,
            _stream_factory=lambda: cspa._synthetic_mixed_demo(
                sample_format="f32",
                silence_on_idle=True,
                idle_grace_ns=5_000_000,
                active_batches=0,
            ),
        ) as st:
            data, ovf = st.read(1024)
            elapsed_ms = (time.perf_counter() - t0) * 1000.0
            self.assertFalse(ovf)
            self.assertEqual(len(data), 1024 * 8)
            self.assertEqual(bytes(data), b"\x00" * (1024 * 8))
            self.assertLess(elapsed_ms, 250.0, f"Silent read took {elapsed_ms:.1f} ms (>= 250 ms)")

            # Poll read_available until >= 480 frames become ready without blocking:
            deadline = time.perf_counter() + 0.25
            while st.read_available < 480 and time.perf_counter() < deadline:
                time.sleep(0.004)
            self.assertGreaterEqual(st.read_available, 480)

    @unittest.skipUnless(_has_numpy(), "NumPy required for rec() tests")
    def test_07_rec_blocking_async_float64_and_channel_mapping(self) -> None:
        import numpy as np

        # Blocking rec() with float64 conversion & reversed 1-based channel mapping [2, 1]:
        arr64 = sd.rec(
            frames=4,
            samplerate=48_000,
            dtype="float64",
            mapping=[2, 1],
            blocking=True,
            _stream_factory=cspa._synthetic_segmented_demo,
        )
        self.assertEqual(arr64.shape, (4, 2))
        self.assertEqual(arr64.dtype, np.float64)
        np.testing.assert_allclose(
            arr64,
            np.array([[-0.25, 0.25], [-0.5, 0.5], [-0.75, 0.75], [-1.0, 1.0]], dtype=np.float64),
        )

        # Non-blocking rec() + wait() + get_status():
        arr_nb = sd.rec(
            frames=600,
            samplerate=48_000,
            channels=2,
            dtype="float32",
            blocking=False,
            _stream_factory=lambda: cspa._synthetic_mixed_demo(sample_format="f32", active_batches=2),
        )
        flags = sd.wait()
        self.assertIsNotNone(flags)
        self.assertFalse(bool(flags))
        self.assertEqual(sd.get_status(), flags)
        self.assertEqual(arr_nb.shape, (600, 2))

    def test_08_query_devices_and_concurrent_free_threaded_streams(self) -> None:
        if sysconfig.get_config_var("Py_GIL_DISABLED") == 1 and hasattr(sys, "_is_gil_enabled"):
            self.assertFalse(sys._is_gil_enabled())

        svc = cspa.DiscoveryService(os=cspa.PlatformOs.WINDOWS)
        svc.seed_demo_inventory()
        table = _core.DeviceIndexTable.from_service(svc)
        devs = sd.query_devices(_table=table)
        self.assertEqual(len(devs), 2)
        in_dev = sd.query_devices(kind="input", _table=table)
        out_dev = sd.query_devices(kind="output", _table=table)
        self.assertFalse(in_dev["is_loopback"])
        self.assertTrue(out_dev["is_loopback"])

        num_threads = 8
        barrier = threading.Barrier(num_threads)
        errors: list[str] = []
        lock = threading.Lock()

        def worker() -> None:
            try:
                barrier.wait(timeout=10.0)
                for _ in range(12):
                    with sd.RawInputStream(
                        samplerate=48_000,
                        channels=2,
                        dtype="float32",
                        _stream_factory=cspa._synthetic_segmented_demo,
                    ) as s:
                        buf, ovf = s.read(4)
                        if ovf or len(buf) != 32:
                            raise AssertionError("concurrent RawInputStream read mismatch")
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
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(SoundDeviceAdapterTests)
    runner = unittest.TextTestRunner(stream=sys.stdout, verbosity=2)
    res = runner.run(suite)
    sys.exit(0 if res.wasSuccessful() else 1)
