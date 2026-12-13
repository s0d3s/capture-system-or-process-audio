from __future__ import annotations

import sys
import sysconfig
import threading
import time
import unittest
import warnings

import capture_system_or_process_audio as cspa
from capture_system_or_process_audio.adapters import _core, soundcard as sc


def _has_numpy() -> bool:
    try:
        import numpy  # noqa: F401

        return True
    except ImportError:
        return False


@unittest.skipUnless(_has_numpy(), "NumPy required for SoundCard adapter tests")
class SoundCardAdapterTests(unittest.TestCase):
    def _seeded_table(self) -> _core.DeviceIndexTable:
        svc = cspa.DiscoveryService(os=cspa.PlatformOs.MACOS)
        svc.seed_demo_inventory()
        return _core.DeviceIndexTable.from_service(svc)

    def test_01_discovery_and_cross_os_include_loopback_idiom(self) -> None:
        table = self._seeded_table()
        mics_only = sc.all_microphones(include_loopback=False, _table=table)
        self.assertEqual(len(mics_only), 1)
        self.assertFalse(mics_only[0].isloopback)

        mics_all = sc.all_microphones(include_loopback=True, _table=table)
        self.assertEqual(len(mics_all), 2)
        self.assertTrue(any(m.isloopback for m in mics_all))

        spk = sc.default_speaker(_table=table)
        self.assertEqual(spk.name, "Default Speakers")

        # Classic SoundCard loopback lookup works even on macOS inventory:
        loop_mic = sc.get_microphone(id=str(spk.name), include_loopback=True, _table=table)
        self.assertTrue(loop_mic.isloopback)
        self.assertEqual(loop_mic.targets[0].kind, cspa.TargetKind.DEFAULT_OUTPUT)

        with self.assertRaises(ValueError):
            sc.get_microphone(id=str(spk.name), include_loopback=False, _table=table)

        mix_mic = sc.from_target([cspa.microphone(), cspa.default_output()], name="Mic+Speaker")
        self.assertEqual(mix_mic.name, "Mic+Speaker")
        self.assertEqual(len(mix_mic.targets), 2)

    def test_02_recorder_fixed_numframes_none_and_flush_lossless_stitching(self) -> None:
        import numpy as np

        def _make_source() -> cspa.ManagedStream:
            mgr = cspa._synthetic_mixed_demo(
                sample_format="f32",
                clamp_f32=False,
                silence_on_idle=False,
                active_batches=4,  # 4 * 480 = 1920 stereo frames
            )
            mgr.stop(cspa.StopMode.DRAIN)
            return mgr

        # Reference full 1920 frames:
        mic = sc.from_target(cspa.default_output())
        ref = mic.record(numframes=1920, samplerate=48_000, channels=2, _stream_factory=_make_source)
        self.assertEqual(ref.shape, (1920, 2))
        self.assertEqual(ref.dtype, np.float32)

        # Mixed pull: record(300) -> record(None) -> flush() -> drain remainder!
        parts = []
        with mic.recorder(samplerate=48_000, channels=2, _stream_factory=_make_source) as rec:
            c1 = rec.record(numframes=300)
            self.assertEqual(c1.shape, (300, 2))
            parts.append(c1)

            c2 = rec.record(numframes=None)
            self.assertGreater(c2.shape[0], 0)
            self.assertEqual(c2.shape[1], 2)
            parts.append(c2)

            flushed = rec.flush()
            self.assertEqual(flushed.shape[1], 2)
            if flushed.shape[0] > 0:
                parts.append(flushed)

            while sum(p.shape[0] for p in parts) < 1920:
                nxt = rec.record(numframes=None)
                if nxt.shape[0] == 0:
                    break
                parts.append(nxt)

        combined = np.concatenate(parts, axis=0)
        self.assertEqual(combined.shape, (1920, 2))
        np.testing.assert_allclose(combined, ref)

    def test_03_channel_map_slicing_mono_mix_and_single_entry_guard(self) -> None:
        import numpy as np

        mic = sc.from_target(cspa.default_output())

        # Reversed stereo channels=[1, 0]:
        rec_mgr = mic.recorder(
            samplerate=48_000,
            channels=[1, 0],
            _stream_factory=cspa._synthetic_segmented_demo,
        )
        with rec_mgr as rec:
            swapped = rec.record(numframes=4)
            self.assertEqual(swapped.shape, (4, 2))
            self.assertTrue(swapped.flags.c_contiguous)
            np.testing.assert_allclose(
                swapped,
                np.array([[-0.25, 0.25], [-0.5, 0.5], [-0.75, 0.75], [-1.0, 1.0]], dtype=np.float32),
            )

        # Re-entering same Recorder must raise RuntimeError:
        with self.assertRaises(RuntimeError):
            with rec_mgr:
                pass

        # Single-column selection channels=[0] -> 2D (frames, 1):
        with mic.recorder(
            samplerate=48_000,
            channels=[0],
            _stream_factory=cspa._synthetic_segmented_demo,
        ) as rec_col0:
            col0 = rec_col0.record(numframes=4)
            self.assertEqual(col0.shape, (4, 1))
            np.testing.assert_allclose(col0[:, 0], np.array([0.25, 0.5, 0.75, 1.0], dtype=np.float32))

        # Mono-mix convention channels=[-1] averages L & R (0.25 + -0.25)/2 == 0.0:
        with mic.recorder(
            samplerate=48_000,
            channels=[-1],
            _stream_factory=cspa._synthetic_segmented_demo,
        ) as rec_mix:
            mixed = rec_mix.record(numframes=4)
            self.assertEqual(mixed.shape, (4, 1))
            np.testing.assert_allclose(mixed, np.zeros((4, 1), dtype=np.float32), atol=1e-7)

    def test_04_silent_loopback_liveness_and_overflow_runtime_warning(self) -> None:
        mic = sc.from_target(cspa.default_output())
        t0 = time.perf_counter()
        with mic.recorder(
            samplerate=48_000,
            channels=2,
            idle_grace_ns=5_000_000,
            _stream_factory=lambda: cspa._synthetic_mixed_demo(
                sample_format="f32",
                silence_on_idle=True,
                idle_grace_ns=5_000_000,
                active_batches=0,
            ),
        ) as rec:
            zeros = rec.record(numframes=960)
            elapsed_ms = (time.perf_counter() - t0) * 1000.0
            self.assertEqual(zeros.shape, (960, 2))
            self.assertEqual(float(abs(zeros).max()), 0.0)
            self.assertLess(elapsed_ms, 250.0)

        # Overflow emits SoundcardRuntimeWarning:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            with mic.recorder(
                samplerate=48_000,
                channels=2,
                _stream_factory=lambda: cspa._synthetic_failure_demo(cspa.FailureKind.QUEUE_OVERFLOW),
            ) as rec_ovf:
                _, buf = rec_ovf._session.current_handles()
                threading.Timer(0.02, buf.cancel).start()
                _ = rec_ovf.record(numframes=32)
            self.assertTrue(any(issubclass(w.category, sc.SoundcardRuntimeWarning) for w in caught))

    def test_05_eight_thread_free_threaded_concurrency(self) -> None:
        if sysconfig.get_config_var("Py_GIL_DISABLED") == 1 and hasattr(sys, "_is_gil_enabled"):
            self.assertFalse(sys._is_gil_enabled())

        mic = sc.from_target(cspa.default_output())
        num_threads = 8
        barrier = threading.Barrier(num_threads)
        errors: list[str] = []
        lock = threading.Lock()

        def worker() -> None:
            try:
                barrier.wait(timeout=10.0)
                for _ in range(12):
                    arr = mic.record(
                        numframes=4,
                        samplerate=48_000,
                        channels=2,
                        _stream_factory=cspa._synthetic_segmented_demo,
                    )
                    if arr.shape != (4, 2):
                        raise AssertionError(f"bad shape {arr.shape}")
            except BaseException as exc:
                with lock:
                    errors.append(repr(exc))

        threads = [threading.Thread(target=worker) for _ in range(num_threads)]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=20.0)
        self.assertEqual(errors, [])

    def test_06_endpoint_only_speaker_and_mic_queries_preserve_error_contracts(self) -> None:
        from unittest import mock

        svc = cspa.DiscoveryService()
        svc.seed_demo_inventory()
        captured: list[cspa.DiscoveryQuery] = []

        def fake_discover_query(query: cspa.DiscoveryQuery) -> cspa.TargetCatalog:
            captured.append(query)
            return svc.discover_query(query)

        with mock.patch.object(cspa, "discover_query", side_effect=fake_discover_query):
            spk = sc.default_speaker()
            self.assertEqual(spk.name, "Default Speakers")
            self.assertFalse(captured[-1].include_applications)
            self.assertFalse(captured[-1].include_processes)
            self.assertFalse(captured[-1].include_inputs)
            self.assertTrue(captured[-1].include_output_devices)

            spks = sc.all_speakers()
            self.assertEqual(len(spks), 1)
            self.assertFalse(captured[-1].include_inputs)

            mics_phys = sc.all_microphones(include_loopback=False)
            self.assertEqual(len(mics_phys), 1)
            self.assertTrue(captured[-1].include_inputs)
            self.assertFalse(captured[-1].include_output_devices)

            # Passing an input microphone name to get_speaker() still raises ValueError:
            with self.assertRaises(ValueError):
                sc.get_speaker("Default Microphone")


if __name__ == "__main__":
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(SoundCardAdapterTests)
    runner = unittest.TextTestRunner(stream=sys.stdout, verbosity=2)
    res = runner.run(suite)
    sys.exit(0 if res.wasSuccessful() else 1)
