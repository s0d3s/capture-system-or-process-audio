from __future__ import annotations

import struct
import subprocess
import sys
import threading
import time
import unittest

import capture_system_or_process_audio as cspa
from capture_system_or_process_audio.adapters import _core


class AdapterCoreTests(unittest.TestCase):
    def test_01_root_lazy_adapters_package_and_unshipped_attribute_errors(self) -> None:
        self.assertIs(cspa.adapters._core, _core)
        expected_mods = ["pyaudio", "soundcard", "sounddevice", "speech_recognition", "stt"]
        self.assertEqual(cspa.adapters.__all__, expected_mods)
        for mod_name in expected_mods:
            self.assertIsNotNone(getattr(cspa.adapters, mod_name))
        with self.assertRaises(AttributeError):
            _ = cspa.adapters.nonexistent_submodule
        with self.assertRaises(AttributeError):
            _ = cspa.nonexistent_root_symbol

    def test_02_exact_frame_buffer_across_segment_boundary_and_eof(self) -> None:
        # _synthetic_segmented_demo emits:
        #   seg 1: 2 stereo f32 frames [0.25, -0.25, 0.5, -0.5]
        #   BoundaryKind.CONFIGURATION_CHANGED (0 frames)
        #   seg 2: 2 stereo f32 frames [0.75, -0.75, 1.0, -1.0]
        #   EOF
        mgr = cspa._synthetic_segmented_demo()
        buf = _core.ExactFrameBuffer(mgr, bytes_per_frame=8, sample_rate=48_000)

        # Request 3 frames in one call -> crosses seg 1 (2f) + boundary (0f) + 1f of seg 2!
        raw_3, got_3, ovf_3 = buf.read_exact_bytes(3, timeout_ms=50)
        self.assertEqual(got_3, 3)
        self.assertFalse(ovf_3)
        self.assertEqual(len(raw_3), 24)
        vals_3 = struct.unpack("<6f", raw_3)
        self.assertEqual(vals_3, (0.25, -0.25, 0.5, -0.5, 0.75, -0.75))

        # Request 3 more frames -> gets remaining 1 frame before EOF!
        raw_tail, got_tail, ovf_tail = buf.read_exact_bytes(3, timeout_ms=50)
        self.assertEqual(got_tail, 1)
        self.assertFalse(ovf_tail)
        vals_tail = struct.unpack("<2f", raw_tail)
        self.assertEqual(vals_tail, (1.0, -1.0))

        # Subsequent read at EOF returns 0 frames cleanly:
        raw_eof, got_eof, _ = buf.read_exact_bytes(4, timeout_ms=50)
        self.assertEqual(got_eof, 0)
        self.assertEqual(raw_eof, b"")
        self.assertEqual(buf.delivered_frames, 4)
        self.assertAlmostEqual(buf.adc_time_seconds(), 4.0 / 48_000.0, places=9)
        mgr.stop(cspa.StopMode.ABORT)

    def test_03_exact_frame_buffer_prime_sizes_over_multi_batch_480_quanta(self) -> None:
        # 6 active batches x 480 frames = 2,880 stereo f32 frames.
        # Reference capture via direct single-batch reads:
        ref_mgr = cspa._synthetic_mixed_demo(
            sample_format="f32",
            clamp_f32=False,
            silence_on_idle=False,
            active_batches=6,
        )
        ref_mgr.stop(cspa.StopMode.DRAIN)
        ref_chunks: list[bytes] = []
        while True:
            out = ref_mgr.read(480, 50, None)
            for blk in out.blocks:
                ref_chunks.append(bytes(memoryview(blk)))
            if out.reason is cspa.PartialReason.EOF and out.frames == 0:
                break
        ref_bytes = b"".join(ref_chunks)
        self.assertEqual(len(ref_bytes), 2880 * 8)

        # Pull via odd prime sizes (73, 333, 1024, 511, 2000) through ExactFrameBuffer:
        test_mgr = cspa._synthetic_mixed_demo(
            sample_format="f32",
            clamp_f32=False,
            silence_on_idle=False,
            active_batches=6,
        )
        test_mgr.stop(cspa.StopMode.DRAIN)
        ebuf = _core.ExactFrameBuffer(test_mgr, bytes_per_frame=8, sample_rate=48_000)

        assembled = bytearray()
        for req_n in (73, 333, 1024, 511, 2000):
            chunk = bytearray(req_n * 8)
            got, ovf = ebuf.read_exact_into(memoryview(chunk), req_n, timeout_ms=50)
            self.assertFalse(ovf)
            assembled.extend(chunk[: got * 8])
            if req_n != 2000:
                self.assertEqual(got, req_n)

        self.assertEqual(bytes(assembled), ref_bytes)

    def test_04_nonblocking_poll_available_and_flush_progress_on_idle_silence(self) -> None:
        mgr = cspa._synthetic_mixed_demo(
            sample_format="f32",
            silence_on_idle=True,
            idle_grace_ns=5_000_000,
            active_batches=0,
        )
        try:
            ebuf = _core.ExactFrameBuffer(mgr, bytes_per_frame=8, sample_rate=48_000)
            deadline = time.perf_counter() + 0.5
            avail = 0
            while time.perf_counter() < deadline:
                t_call = time.perf_counter()
                avail = ebuf.poll_available(960)
                elapsed_ms = (time.perf_counter() - t_call) * 1000.0
                self.assertLess(elapsed_ms, 50.0, "poll_available() must never block")
                if avail >= 480:
                    break
                time.sleep(0.004)
            self.assertGreaterEqual(avail, 480, "poll_available() failed to advance IdleOutputClock")

            # Drain half via read_exact_bytes, then flush remaining non-blockingly:
            raw_half, got_half, ovf_half = ebuf.read_exact_bytes(240, timeout_ms=50)
            self.assertEqual(got_half, 240)
            self.assertFalse(ovf_half)
            self.assertEqual(raw_half, b"\x00" * (240 * 8))

            flushed_raw, flushed_frames, flushed_ovf = ebuf.flush_available_bytes()
            self.assertGreaterEqual(flushed_frames, 240)
            self.assertFalse(flushed_ovf)
            self.assertEqual(flushed_raw, b"\x00" * (flushed_frames * 8))
        finally:
            mgr.stop(cspa.StopMode.ABORT)

    def test_05_overflow_tracker_vs_fatal_backend_failure(self) -> None:
        for ovf_kind in (cspa.FailureKind.QUEUE_OVERFLOW, cspa.FailureKind.POOL_EXHAUSTION):
            mgr = cspa._synthetic_failure_demo(ovf_kind)
            ebuf = _core.ExactFrameBuffer(mgr, bytes_per_frame=8, sample_rate=48_000)
            # Overflow failure without fatal exception sets overflowed=True; cancel exits loop cleanly
            threading.Timer(0.02, ebuf.cancel).start()
            _, got, ovf = ebuf.read_exact_bytes(16, timeout_ms=10)
            self.assertEqual(got, 0)
            self.assertTrue(ovf)

        mgr_fatal = cspa._synthetic_failure_demo(cspa.FailureKind.BACKEND)
        ebuf_fatal = _core.ExactFrameBuffer(mgr_fatal, bytes_per_frame=8, sample_rate=48_000)
        with self.assertRaises(OSError) as ctx:
            ebuf_fatal.read_exact_bytes(16, timeout_ms=10)
        self.assertEqual(ctx.exception.errno, -9999)

    def test_06_adapter_format_spec_and_s16_to_8bit_conversions(self) -> None:
        spec_f32 = _core.resolve_adapter_format(samplerate=16_000, channels=1, dtype="float32")
        self.assertEqual(spec_f32.cspa_sample_type, cspa.SampleType.F32)
        self.assertEqual(spec_f32.dither, cspa.DitherMode.NONE)
        self.assertEqual(spec_f32.caller_bytes_per_frame, 4)

        spec_i24 = _core.resolve_adapter_format(samplerate=48_000, channels=2, dtype="int24", allow_int24=True)
        self.assertEqual(spec_i24.cspa_sample_type, cspa.SampleType.I24)
        self.assertEqual(spec_i24.dither, cspa.DitherMode.TPDF)
        self.assertEqual(spec_i24.caller_bytes_per_frame, 6)

        with self.assertRaises(ValueError):
            _core.resolve_adapter_format(dtype="int24", allow_int24=False)
        with self.assertRaises(ValueError):
            _core.resolve_adapter_format(dtype="float64", allow_float64=False)

        spec_f64 = _core.resolve_adapter_format(dtype="float64", allow_float64=True)
        self.assertEqual(spec_f64.cspa_sample_type, cspa.SampleType.F32)
        self.assertEqual(spec_f64.caller_bytes_per_frame, 16)
        self.assertFalse(spec_f64.is_direct_wire_match)

        # Verify exact signed & unsigned 8-bit conversion from s16 LE:
        s16_samples = struct.pack("<5h", -32768, -256, 0, 256, 32767)
        i8_bytes = _core.convert_s16_bytes_to_i8(s16_samples)
        u8_bytes = _core.convert_s16_bytes_to_u8(s16_samples)
        self.assertEqual(struct.unpack("<5b", i8_bytes), (-128, -1, 0, 1, 127))
        self.assertEqual(list(u8_bytes), [0, 127, 128, 129, 255])

    def test_07_device_index_table_and_target_resolution(self) -> None:
        svc = cspa.DiscoveryService(os=cspa.PlatformOs.WINDOWS)
        svc.seed_demo_inventory()
        table = _core.DeviceIndexTable.from_service(svc)
        # Seeded inventory has 1 physical mic ("Default Microphone") + 1 output ("Default Speakers")
        # (.monitor sink is strictly excluded by DiscoveryService)
        self.assertEqual(len(table), 2)
        in_entry = table.get_by_index(0, include_loopback=False)
        self.assertFalse(in_entry.is_loopback)
        self.assertEqual(in_entry.name, "Default Microphone")

        with self.assertRaises(ValueError):
            table.get_by_index(1, include_loopback=False)
        loop_entry = table.get_by_index(1, include_loopback=True)
        self.assertTrue(loop_entry.is_loopback)
        self.assertIn("[Loopback]", loop_entry.name)

        found_mic = _core.resolve_targets(device="microphone", include_loopback=False, table=table)
        self.assertEqual(found_mic[0].kind, cspa.TargetKind.INPUT_DEVICE)
        found_spk = _core.resolve_targets(device="speakers", include_loopback=True, table=table)
        self.assertEqual(found_spk[0].kind, cspa.TargetKind.DEVICE)

        # Default None resolution:
        def_mic = _core.resolve_targets()
        self.assertEqual(def_mic[0].kind, cspa.TargetKind.DEFAULT_INPUT)
        def_out = _core.resolve_targets(default_loopback=True)
        self.assertEqual(def_out[0].kind, cspa.TargetKind.DEFAULT_OUTPUT)

        # Explicit CaptureTarget passthrough & invalid-input rejections:
        explicit = [cspa.microphone(), cspa.default_output()]
        self.assertEqual(len(_core.resolve_targets(target=explicit)), 2)
        with self.assertRaises(ValueError):
            _core.resolve_targets(target=cspa.microphone(), device=0, table=table)
        with self.assertRaises(TypeError):
            _core.resolve_targets(target=12345)  # type: ignore[arg-type]

    def test_08_deferred_session_fail_fast_inspect_and_restart_cycles(self) -> None:
        # Unsupported channel count (e.g. 3 channels) fails immediately at DeferredSession.__init__
        bad_conv = cspa.OutputConverter(rate=48_000, channels=3, sample_format="f32")
        bad_spec = _core.AdapterFormatSpec(
            rate=48_000,
            channels=3,
            caller_dtype="float32",
            caller_sample_size=4,
            cspa_sample_type=cspa.SampleType.F32,
            cspa_sample_size=4,
            dither=cspa.DitherMode.NONE,
            clamp_f32=False,
            output_converter=bad_conv,
        )
        with self.assertRaises((ValueError, RuntimeError)):
            _core.DeferredSession([cspa.default_output()], bad_spec)

        # Valid synthetic start -> stop -> start -> close cycle:
        spec = _core.resolve_adapter_format(samplerate=48_000, channels=2, dtype="float32")
        sess = _core.DeferredSession(
            [cspa.default_output()],
            spec,
            stream_factory=cspa._synthetic_segmented_demo,
        )
        self.assertFalse(sess.active)
        self.assertTrue(sess.stopped)
        with self.assertRaises(RuntimeError):
            sess.current_handles()

        _, buf1 = sess.start()
        self.assertTrue(sess.active)
        _, got1, _ = buf1.read_exact_bytes(3, timeout_ms=50)
        self.assertEqual(got1, 3)
        sess.stop(abort=True)
        self.assertFalse(sess.active)
        self.assertFalse(sess.closed)

        # Re-starting opens a fresh stream via stream_factory:
        _, buf2 = sess.start()
        self.assertTrue(sess.active)
        _, got2, _ = buf2.read_exact_bytes(4, timeout_ms=50)
        self.assertEqual(got2, 4)
        sess.close()
        self.assertTrue(sess.closed)
        with self.assertRaises(RuntimeError):
            sess.start()

    def test_09_stdlib_only_import_works_when_numpy_blocked(self) -> None:
        code = (
            "import sys\n"
            "sys.modules['numpy'] = None\n"
            "import capture_system_or_process_audio as cspa\n"
            "from capture_system_or_process_audio.adapters import _core\n"
            "spec = _core.resolve_adapter_format(samplerate=16000, channels=1, dtype='int16')\n"
            "assert spec.caller_bytes_per_frame == 2\n"
            "try:\n"
            "    _core.require_numpy()\n"
            "    raise SystemExit('expected ImportError')\n"
            "except ImportError as exc:\n"
            "    assert 'capture-system-or-process-audio[numpy]' in str(exc)\n"
        )
        proc = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, check=False)
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_10_eight_thread_barrier_concurrency_and_free_threading_check(self) -> None:
        import sysconfig

        if sysconfig.get_config_var("Py_GIL_DISABLED") == 1 and hasattr(sys, "_is_gil_enabled"):
            self.assertFalse(sys._is_gil_enabled())

        num_threads = 8
        barrier = threading.Barrier(num_threads)
        errors: list[tuple[int, str]] = []
        err_lock = threading.Lock()

        def worker(tid: int) -> None:
            try:
                barrier.wait(timeout=10.0)
                for _ in range(20):
                    _ = cspa.adapters._core
                    mgr = cspa._synthetic_segmented_demo()
                    ebuf = _core.ExactFrameBuffer(mgr, bytes_per_frame=8, sample_rate=48_000)
                    raw, got, ovf = ebuf.read_exact_bytes(4, timeout_ms=50)
                    mgr.stop(cspa.StopMode.ABORT)
                    if got != 4 or ovf or len(raw) != 32:
                        raise AssertionError(f"unexpected result got={got} ovf={ovf} len={len(raw)}")
            except BaseException as exc:
                with err_lock:
                    errors.append((tid, repr(exc)))

        threads = [threading.Thread(target=worker, args=(i,)) for i in range(num_threads)]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=20.0)
            self.assertFalse(t.is_alive())
        self.assertEqual(errors, [])

    def test_11_single_call_exact_960f_read_into_and_endpoint_only_discovery_query(self) -> None:
        # 1. Verify multi-quantum 480f -> 960f exact block fills in 1 native read_into call,
        # and PassThrough streams (is_software_mix=False) invoke input_handles() 0 times:
        inner_mgr = cspa._synthetic_mixed_demo(
            sample_format="f32",
            clamp_f32=False,
            silence_on_idle=False,
            active_batches=4,  # 4 * 480 = 1920 frames
        )
        inner_mgr.stop(cspa.StopMode.DRAIN)

        class _CountingPassThroughProxy:
            is_software_mix = False

            def __init__(self, delegate: cspa.ManagedStream) -> None:
                self._d = delegate
                self.read_into_calls = 0
                self.input_handles_calls = 0

            def input_handles(self):
                self.input_handles_calls += 1
                return self._d.input_handles()

            def read_into(self, destination, frames: int, timeout_ms: int = 200, cancel=None):
                self.read_into_calls += 1
                return self._d.read_into(destination, frames=frames, timeout_ms=timeout_ms, cancel=cancel)

        proxy = _CountingPassThroughProxy(inner_mgr)
        ebuf = _core.ExactFrameBuffer(proxy, bytes_per_frame=8, sample_rate=48_000)  # type: ignore[arg-type]
        dst = bytearray(960 * 8)
        got1, ovf1 = ebuf.read_exact_into(memoryview(dst), 960, timeout_ms=50)
        got2, ovf2 = ebuf.read_exact_into(memoryview(dst), 960, timeout_ms=50)
        self.assertEqual((got1, ovf1), (960, False))
        self.assertEqual((got2, ovf2), (960, False))
        self.assertEqual(proxy.read_into_calls, 2, "each 960f exact read must complete in 1 native read_into call")
        self.assertEqual(proxy.input_handles_calls, 0, "PassThrough must not synthesize input_handles() per read")

        # 2. Verify DeviceIndexTable.from_service issues endpoint-only DiscoveryQuery:
        svc = cspa.DiscoveryService(os=cspa.PlatformOs.LINUX)
        svc.seed_demo_inventory()
        recorded_queries: list[cspa.DiscoveryQuery] = []

        class _SpyService:
            os = svc.os

            def discover_query(self, query: cspa.DiscoveryQuery) -> cspa.TargetCatalog:
                recorded_queries.append(query)
                return svc.discover_query(query)

        tbl_spk_only = _core.DeviceIndexTable.from_service(
            _SpyService(),  # type: ignore[arg-type]
            include_inputs=False,
            include_outputs=True,
        )
        self.assertEqual(len(recorded_queries), 1)
        q = recorded_queries[0]
        self.assertFalse(q.include_applications)
        self.assertFalse(q.include_processes)
        self.assertTrue(q.include_output_devices)
        self.assertFalse(q.include_inputs)
        self.assertEqual(len(tbl_spk_only.entries), 1)
        self.assertTrue(tbl_spk_only.entries[0].is_loopback)


if __name__ == "__main__":
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(AdapterCoreTests)
    runner = unittest.TextTestRunner(stream=sys.stdout, verbosity=2)
    res = runner.run(suite)
    sys.exit(0 if res.wasSuccessful() else 1)
