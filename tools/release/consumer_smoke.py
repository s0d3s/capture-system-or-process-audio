import os
import shutil
import subprocess

EXPECTED_ADAPTER_FILES = (
    "capture_system_or_process_audio/adapters/__init__.py",
    "capture_system_or_process_audio/adapters/_core.py",
    "capture_system_or_process_audio/adapters/pyaudio.py",
    "capture_system_or_process_audio/adapters/sounddevice.py",
    "capture_system_or_process_audio/adapters/soundcard.py",
    "capture_system_or_process_audio/adapters/speech_recognition.py",
    "capture_system_or_process_audio/adapters/stt.py",
)

PYTHON_WHEEL_SMOKE_CODE = """
import capture_system_or_process_audio as cspa
from capture_system_or_process_audio import adapters
import pathlib, struct, sys, sysconfig, threading

pkg = pathlib.Path(cspa.__file__).resolve().parent
assert (pkg / "py.typed").is_file() and (pkg / "__init__.pyi").is_file() and (pkg / "__main__.py").is_file()
for rel in ("__init__.py", "_core.py", "pyaudio.py", "sounddevice.py", "soundcard.py", "speech_recognition.py", "stt.py"):
    assert (pkg / "adapters" / rel).is_file(), f"Missing adapters/{rel} in installed package"
stub = (pkg / "__init__.pyi").read_text(encoding="utf-8")
assert "Incomplete" not in stub and "typing_extensions" not in stub

for mod_name in ("pyaudio", "sounddevice", "soundcard", "speech_recognition", "stt"):
    assert getattr(adapters, mod_name) is not None
if os.environ.get("CSPA_EXPECT_NO_NUMPY") == "1":
    assert "numpy" not in sys.modules

gil_dis = int(sysconfig.get_config_var("Py_GIL_DISABLED") or 0)
if gil_dis == 1:
    assert sys._is_gil_enabled() is False

ext = getattr(cspa, "capture_system_or_process_audio", cspa)
mgr = ext._synthetic_mixed_demo(sample_format="f32", clamp_f32=True)
out = mgr.read(480, 50, None)
assert out.frames == 480 and out.reason is cspa.PartialReason.COMPLETE
mv = memoryview(out.blocks[0])
assert mv.readonly and mv.shape == (480, 2)
mv.release()
mgr.stop(cspa.StopMode.ABORT)
assert mgr.wait_cleanup()

class _MonoS16Double:
    def __init__(self):
        self._raw = struct.pack("<2048h", *([1234, -1234] * 1024))
        self._pos = 0
    def input_handles(self):
        return []
    def read_into(self, destination, frames, timeout_ms=200, cancel=None):
        take = min(int(frames), (len(self._raw) - self._pos) // 2)
        nbytes = take * 2
        if nbytes > 0:
            memoryview(destination).cast("B")[:nbytes] = self._raw[self._pos : self._pos + nbytes]
            self._pos += nbytes
        class _Out:
            pass
        o = _Out()
        o.frames = take
        o.failure = None
        o.reason = cspa.PartialReason.EOF if take == 0 else cspa.PartialReason.COMPLETE
        return o
    def stop(self, mode=None):
        pass
    def wait_cleanup(self):
        return True

with adapters.pyaudio.PyAudio() as pa:
    with pa.open(
        format=adapters.pyaudio.paInt16,
        channels=2,
        rate=48000,
        input=True,
        frames_per_buffer=256,
        _stream_factory=lambda: ext._synthetic_mixed_demo(sample_format="i16", clamp_f32=False),
    ) as pa_stream:
        assert len(pa_stream.read(256, exception_on_overflow=False)) == 256 * 4

with adapters.sounddevice.RawInputStream(
    samplerate=48000,
    channels=2,
    dtype="int24",
    blocksize=120,
    _stream_factory=lambda: ext._synthetic_mixed_demo(sample_format="i24", clamp_f32=False),
) as raw_stream:
    raw_buf, _ = raw_stream.read(120)
    assert len(bytes(raw_buf)) == 120 * 2 * 3

with adapters.speech_recognition.LoopbackSource(
    sample_rate=16000,
    chunk_size=512,
    _stream_factory=_MonoS16Double,
) as sr_src:
    assert len(sr_src.stream.read(512)) == 1024

pv = adapters.stt.PvRecorder(frame_length=512, _stream_factory=_MonoS16Double)
pv.start()
try:
    vals = pv.read()
    assert len(vals) == 512 and vals[0] == 1234
finally:
    pv.stop()
    pv.delete()

if gil_dis == 1:
    barrier = threading.Barrier(8)
    errs = []
    def worker():
        try:
            barrier.wait(timeout=10.0)
            for _ in range(8):
                m = ext._synthetic_segmented_demo()
                dst = bytearray(16)
                r = m.read_into(dst, 2, 0, None)
                assert r.copy_bytes == 16
                m.stop(cspa.StopMode.ABORT)
                with adapters.sounddevice.RawInputStream(
                    samplerate=48000,
                    channels=2,
                    dtype="int16",
                    _stream_factory=lambda: ext._synthetic_mixed_demo(sample_format="i16", clamp_f32=False),
                ) as rs:
                    b, _ = rs.read(64)
                    assert len(bytes(b)) == 256
        except BaseException as exc:
            errs.append(repr(exc))
    ts = [threading.Thread(target=worker) for _ in range(8)]
    for t in ts: t.start()
    for t in ts: t.join(timeout=15.0)
    assert not errs, errs
"""


def verify_wheel_archive_entries(namelist, wheel_name):
    normalized = [n.replace("\\\\", "/") for n in namelist]
    assert any(n.endswith("README.md") for n in normalized), f"Missing README.md in {wheel_name}"
    assert any(
        n.endswith("THIRD_PARTY_NOTICES.md") for n in normalized
    ), f"Missing THIRD_PARTY_NOTICES.md in {wheel_name}"
    assert any(
        n.endswith("capture_system_or_process_audio/py.typed") for n in normalized
    ), f"Missing py.typed in {wheel_name}"
    for expected in EXPECTED_ADAPTER_FILES:
        assert expected in normalized, f"Missing {expected} in {wheel_name}"
    for entry in normalized:
        assert "__pycache__" not in entry and not entry.endswith(".pyc"), (
            f"Unexpected bytecode cache entry {entry} in {wheel_name}"
        )


def cmake_configure_args(consumer_src, cmake_build, cspa_dir, platform, cmake_arch=""):
    args = [
        "cmake",
        "-S",
        str(consumer_src),
        "-B",
        str(cmake_build),
        f"-DCspa_DIR={cspa_dir.as_posix()}",
    ]
    if platform == "windows" and cmake_arch:
        args.extend(["-A", cmake_arch])
    else:
        args.append("-DCMAKE_BUILD_TYPE=Release")
        if platform == "macos" and cmake_arch:
            args.append(f"-DCMAKE_OSX_ARCHITECTURES={cmake_arch}")
    return args


def run_packaged_consumers(platform, build_dir, package_dir):
    environment = os.environ.copy()
    if platform == "windows":
        bin_dir = build_dir / "Release"
        shutil.copy2(package_dir / "bin" / "cspa_ffi.dll", bin_dir / "cspa_ffi.dll")
        names = ("c11_clean_consumer.exe", "cpp17_clean_consumer.exe")
    else:
        bin_dir = build_dir
        names = ("c11_clean_consumer", "cpp17_clean_consumer")
        variable = "DYLD_LIBRARY_PATH" if platform == "macos" else "LD_LIBRARY_PATH"
        library_dir = str(package_dir / "lib")
        environment[variable] = os.pathsep.join(filter(None, (library_dir, environment.get(variable))))
    for name in names:
        subprocess.run([str(bin_dir / name), "--headless"], env=environment, check=True)