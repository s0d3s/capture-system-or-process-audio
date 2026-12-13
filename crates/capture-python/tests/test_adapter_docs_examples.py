from __future__ import annotations

import contextlib
import io
import os
import pathlib
import re
import tempfile
import unittest
from unittest import mock

import capture_system_or_process_audio as cspa
from capture_system_or_process_audio.adapters import _core
from capture_system_or_process_audio.adapters import sounddevice as sd

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent.parent.parent


def _has_numpy() -> bool:
    try:
        import numpy  # noqa: F401

        return True
    except ImportError:
        return False


class _UnlimitedSyntheticStream:
    """Deterministic non-blocking synthetic stream emitting silent/low-amplitude PCM frames."""

    def __init__(self, bytes_per_frame: int) -> None:
        self._bpf = max(1, int(bytes_per_frame))
        self._polls_remaining_in_burst = 2

    def input_handles(self) -> list[object]:
        return []

    def read_into(self, destination, frames: int, timeout_ms: int = 200, cancel=None):
        del cancel
        req = max(0, int(frames))
        if timeout_ms == 0:
            if self._polls_remaining_in_burst <= 0:
                take = 0
            else:
                self._polls_remaining_in_burst -= 1
                take = min(req, 160)
        else:
            self._polls_remaining_in_burst = 2
            take = min(req, 480) if req > 0 else 0

        nbytes = take * self._bpf
        if nbytes > 0:
            mv = memoryview(destination).cast("B")
            mv[:nbytes] = b"\x00" * nbytes

        class _Out:
            pass

        out = _Out()
        out.frames = take
        out.failure = None
        out.reason = cspa.PartialReason.TIMEOUT if take == 0 else cspa.PartialReason.COMPLETE
        return out

    def stop(self, mode=None) -> None:
        del mode

    def wait_cleanup(self) -> bool:
        return True


def _synthetic_device_table() -> _core.DeviceIndexTable:
    in_entry = _core.DeviceEntry(
        index=0,
        target=cspa.microphone(),
        name="Synthetic USB Microphone",
        device_id="synth-mic-0",
        is_input=True,
        is_output=False,
        is_loopback=False,
        is_default=True,
        default_sample_rate=48_000.0,
        max_input_channels=2,
        max_output_channels=0,
    )
    loop_entry = _core.DeviceEntry(
        index=1,
        target=cspa.default_output(),
        name="Synthetic Studio Speakers [Loopback]",
        device_id="synth-spk-0",
        is_input=True,
        is_output=False,
        is_loopback=True,
        is_default=True,
        default_sample_rate=48_000.0,
        max_input_channels=2,
        max_output_channels=0,
    )
    tbl = _core.DeviceIndexTable.__new__(_core.DeviceIndexTable)
    tbl._entries = (in_entry, loop_entry)
    return tbl


def _extract_adapter_python_snippets(doc_path: pathlib.Path) -> list[tuple[int, str]]:
    lines = doc_path.read_text(encoding="utf-8").splitlines()
    ignore_re = re.compile(r"(?:cspa-snippet:\s*ignore)", re.IGNORECASE)
    fence_re = re.compile(r"^(`{3,}|~{3,})python\b")

    snippets: list[tuple[int, str]] = []
    idx = 0
    pending_ignore = False
    while idx < len(lines):
        line = lines[idx]
        if ignore_re.search(line):
            pending_ignore = True
            idx += 1
            continue
        m = fence_re.match(line.strip())
        if m:
            marker = m.group(1)
            start_line = idx + 1
            idx += 1
            buf: list[str] = []
            while idx < len(lines) and not lines[idx].strip().startswith(marker):
                buf.append(lines[idx])
                idx += 1
            code = "\n".join(buf) + "\n"
            if not pending_ignore and "adapters." in code:
                snippets.append((start_line, code))
            pending_ignore = False
        elif line.strip():
            pending_ignore = False
        idx += 1
    return snippets


@unittest.skipUnless(_has_numpy(), "NumPy required to execute full adapter documentation examples")
@unittest.skipUnless(
    (REPO_ROOT / "website" / "src" / "content" / "docs" / "adapters").is_dir()
    and (REPO_ROOT / "README.md").is_file(),
    "Full repository docs checkout required",
)
class AdapterDocsExamplesTests(unittest.TestCase):
    def test_execute_all_adapter_snippets_in_docs_and_readmes(self) -> None:
        doc_files = sorted((REPO_ROOT / "website" / "src" / "content" / "docs" / "adapters").glob("*.mdx"))
        doc_files.extend([REPO_ROOT / "README.md", REPO_ROOT / "crates" / "capture-python" / "README.md"])

        orig_deferred_init = _core.DeferredSession.__init__

        def patched_deferred_init(self_sess, targets, format_spec, **kwargs):
            # Preserve real CaptureRequest.inspect() validation before attaching synthetic stream!
            orig_deferred_init(self_sess, targets, format_spec, **kwargs)
            if self_sess._stream_factory is None:
                bpf = format_spec.cspa_bytes_per_frame
                self_sess._stream_factory = lambda bpf=bpf: _UnlimitedSyntheticStream(bpf)

        class _FakeSpeakerSnap:
            id = "synth-spk-0"
            device_id = "synth-spk-0"
            name = "Synthetic Studio Speakers"
            target = cspa.default_output()

        class _FakeMicSnap:
            id = "synth-mic-0"
            device_id = "synth-mic-0"
            name = "Synthetic USB Microphone"
            target = cspa.microphone()

        executed = 0
        fake_zoom_app = cspa.find_app("Zoom", pid=os.getpid(), scope="tree")
        with tempfile.TemporaryDirectory(prefix="cspa-doc-snippets-") as tmp_dir:
            prev_cwd = os.getcwd()
            os.chdir(tmp_dir)
            try:
                for fake_apps in ([], [fake_zoom_app]):
                    with (
                        mock.patch.object(_core.DeferredSession, "__init__", patched_deferred_init),
                        mock.patch.object(
                            _core.DeviceIndexTable,
                            "from_system",
                            classmethod(lambda cls, *, backends=None, **_kw: _synthetic_device_table()),
                        ),
                        mock.patch.object(cspa, "applications", lambda apps=fake_apps, **kw: list(apps)),
                        mock.patch.object(cspa, "output_devices", lambda **kw: [cspa.device("synth-spk-0")]),
                        mock.patch.object(cspa, "input_devices", lambda **kw: [cspa.input_device("synth-mic-0")]),
                        mock.patch.object(cspa, "default_output_device_id", lambda **kw: "synth-spk-0"),
                        mock.patch.object(cspa, "default_input_device_id", lambda **kw: "synth-mic-0"),
                    ):
                        for doc_file in doc_files:
                            rel = doc_file.relative_to(REPO_ROOT).as_posix()
                            snippets = _extract_adapter_python_snippets(doc_file)
                            for line_no, code in snippets:
                                sd.default.reset()
                                ns: dict[str, object] = {"__name__": "__main__"}
                                with self.subTest(file=rel, line=line_no, has_apps=bool(fake_apps)):
                                    with contextlib.redirect_stdout(io.StringIO()):
                                        exec(compile(code, f"{rel}:{line_no}", "exec"), ns, ns)
                                executed += 1
            finally:
                os.chdir(prev_cwd)

        self.assertGreaterEqual(executed, 40)


if __name__ == "__main__":
    unittest.main()
