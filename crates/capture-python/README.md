<div align="center">

  <img src="https://raw.githubusercontent.com/s0d3s/capture-system-or-process-audio/main/assets/repo_banner.svg" alt="capture-system-or-process-audio — Cross-platform system speaker loopback, single application/process, and microphone PCM audio capture library for Python" width="100%">

  <h1 align="center">capture-system-or-process-audio</h1>

  <p>
    <b>Capture system speakers, isolate any single app/process, or mix microphones into one live PCM stream across Windows, Linux &amp; macOS.</b><br>
    <sub>Native WASAPI · PipeWire · PulseAudio · Core Audio Process Taps · ScreenCaptureKit — zero virtual audio cables, zero silent fallbacks.</sub>
  </p>

  <p>
    <i>Created by <a href="https://github.com/s0d3s">@s0d3s</a> — author of <a href="https://github.com/s0d3s/PyAudioWPatch"><b>PyAudioWPatch</b></a> (140k+ monthly PyPI downloads), rebuilt from scratch in safe Rust + PyO3.</i>
  </p>

  <p>
    <a href="https://s0d3s.github.io/capture-system-or-process-audio/sdks/python/"><img src="https://img.shields.io/badge/docs-Python%20Handbook%20%26%20API-22d3ee?logo=readthedocs&logoColor=white" alt="Python SDK Handbook and API Reference"></a>
    <a href="https://pypi.org/project/capture-system-or-process-audio/"><img src="https://img.shields.io/pypi/v/capture-system-or-process-audio?label=PyPI&color=3776AB&logo=pypi&logoColor=white" alt="PyPI Version"></a>
    <a href="https://pypi.org/project/capture-system-or-process-audio/"><img src="https://img.shields.io/badge/Python-3.11–3.15%20%7C%203.14t–3.15t-3776AB?logo=python&logoColor=ffdd54" alt="Supported Python Versions: 3.11 through 3.15 and Free-Threaded 3.14t/3.15t"></a>
    <a href="https://github.com/s0d3s/capture-system-or-process-audio#platform--backend-matrix"><img src="https://img.shields.io/badge/OS-Windows%20%7C%20Linux%20%7C%20macOS-00bcd4" alt="Supported Platforms: Windows 10/11, Linux, macOS"></a>
    <a href="https://github.com/s0d3s/capture-system-or-process-audio/blob/main/LICENSE-MIT"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-2ecc71" alt="License: MIT OR Apache-2.0"></a>
  </p>

</div>

---

## What Can You Capture?

- 🔊 **System / Speaker Loopback (`default_output`, `device`):** Capture audio playing on speakers or headphones across Windows (`WASAPI`), Linux (`PipeWire` & `PulseAudio`), and macOS (`Core Audio Process Taps` & `ScreenCaptureKit`) — automatically following OS default-device switches (`follow`) without installing `VB-Cable` or `BlackHole`.
- 🎯 **Single Application or Process Tree (`find_app`, `process`):** Isolate audio from *just* `Zoom`, `Microsoft Teams`, `Google Meet` (browser), `Spotify`, `Firefox`, or a game (including helper child processes where supported) without recording unrelated desktop notifications.
- 🎙️ **Microphones & Audio Inputs (`microphone`, `input_device`):** Capture default or specific microphones with automatic sink-monitor exclusion and live device-switch tracking.
- 🎛️ **Drift-Compensated Multi-Source Mixing + Format Conversion:** Pass `[cspa.microphone(), cspa.find_app("Zoom")]` to receive **one synchronized PCM stream** converted on the fly (`16 kHz` mono `f32`/`i16` for `faster-whisper` & STT, `24 kHz` `i16` for Realtime Voice AI, or `48 kHz` stereo `f32` for `WebRTC` & studio recording) with **zero steady-state heap allocations** on `read_into`.
- 🔌 **1-Line Drop-In Ecosystem `Adapters` (`cspa.adapters.*`):** Already using **`PyAudioWPatch` / `PyAudio`**, **`sounddevice`**, **`SoundCard`**, **`SpeechRecognition`**, **`faster-whisper`**, or **`PvRecorder`**? Swap a single `import` line to upgrade existing consumer loops to cross-OS loopback, single-app isolation, `[Mic + App]` mixing, and silent-speaker deadlock protection (`silence_on_idle=True`) — **zero PortAudio C dependencies** ([Adapter Guides](https://s0d3s.github.io/capture-system-or-process-audio/adapters/overview/)).

---

## Installation

Prebuilt binary wheels (`cp311-abi3`, `cp314-cp314t`, and PEP 803 `cp315-abi3.abi3t`) ship for **Windows (`x64`, `ARM64`)**, **Linux (`x86_64`, `aarch64` `manylinux_2_28`)**, and **macOS (`Apple Silicon arm64`, `Intel x86_64`)** — **no Rust or C compiler required**.

```bash
pip install capture-system-or-process-audio
# Optional: zero-copy NumPy ndarray views via block.to_numpy()
pip install "capture-system-or-process-audio[numpy]"
# Inspect active OS backends, permissions, and live CaptureTarget tables:
python -m capture_system_or_process_audio
```

- **GIL & Free-Threaded Python Ready:** Certified across CPython `3.11`–`3.15` plus Free-Threaded `3.14t` & `3.15t` (`-Xgil=0`, `Py_MOD_GIL_NOT_USED` — keeps `sys._is_gil_enabled() == False` without fallback warnings).
- **100% Typed (`py.typed` + `.pyi`) & Runnable (`python -m`):** Full IDE autocomplete and `mypy`/`pyright` type checking (`33` stdlib `enum.Enum` classes accepting `<Enum> | str`) plus a built-in zero-dependency diagnostic CLI (`python -m capture_system_or_process_audio`).
- **5 Built-In Drop-In `Adapters` (`capture_system_or_process_audio.adapters.*`):** Zero-rewrite compatibility modules for `pyaudio` / `PyAudioWPatch`, `sounddevice`, `soundcard`, `speech_recognition`, and `stt` (`WhisperStream`, `VadStream`, `PvRecorder`, `PyAV`) ship inside the wheel with `0` extra mandatory dependencies.

---

## Quick Start Recipes

### 1. Capture System Speaker Output (Loopback)

```python
import capture_system_or_process_audio as cspa

# Follows OS default speaker/headphone switches automatically (or pass default_device_mode="pin"):
with cspa.capture(cspa.default_output()) as stream:
    for outcome in stream:
        for block in outcome.blocks:
            pcm_bytes = memoryview(block)  # Zero-copy read-only PEP 3118 buffer
            print(f"{block.frames} frames @ {block.rate} Hz, {block.channels} ch ({block.sample_format.value}), {len(pcm_bytes)} B")
        break
```

### 2. List, Filter & Capture `CaptureTarget`s Deterministically

`cspa.find_app("Name")` is a quick single-match shortcut, but it raises an error when multiple instances run (for example, multiple browser profiles or Python/Java workers) or when display names vary across platforms. Enumerating `cspa.discover()` lets you inspect every available `CaptureTarget` (`applications`, `processes`, `output_devices`, `input_devices`), filter deterministically on `active_audio`, `pid`, `executable_path`, `app_id`, or `device_id`, refine with `.with_gain(...)` / `.with_backend(...)`, and pass the exact target(s) to `cspa.capture(...)`:

```python
import os
import capture_system_or_process_audio as cspa

catalog = cspa.discover(active_only=False)

for t in catalog.targets:
    print(f"{t.kind.value:12} name={t.name!r} pid={t.pid} active={t.active_audio} id={t.logical_id}")

# Select active audio-producing applications (excluding our own PID), or fall back to default speakers:
my_pid = os.getpid()
playing_apps = [
    app.with_gain(0.9)
    for app in catalog.applications
    if app.active_audio is True and app.pid != my_pid
]
selected = playing_apps[:2] or [cspa.default_output()]

with cspa.capture(selected, silence_on_idle=True) as stream:
    outcome = stream.read(frames=960, timeout_ms=250)
    print(f"Captured {outcome.frames} frames across {len(stream.targets)} target(s)")
```

### 3. Single-Match App Shortcut (`find_app`) or Explicit PID (`process`)

When you already know a unique application name or exact OS PID:

```python
import capture_system_or_process_audio as cspa

# Roll up child audio helpers automatically (e.g. browser/Electron/game audio workers):
spotify = cspa.find_app("Spotify")  # Or cspa.process(1234, scope="tree")

with cspa.capture(spotify) as stream:
    outcome = stream.read(frames=960, timeout_ms=250)
    for block in outcome.blocks:
        raw_bytes = block.to_bytes()
        print("Captured isolated app bytes:", len(raw_bytes))
```

### 4. Mix Microphone + Meeting App at `16 kHz` Mono for Whisper / STT

```python
import capture_system_or_process_audio as cspa

converter = cspa.OutputConverter(
    rate=16000,
    channels=1,
    sample_format=cspa.SampleType.F32,  # or "f32"
)

with cspa.capture(
    [cspa.microphone(), cspa.find_app("Zoom")],
    output_converter=converter,
    silence_on_idle=True,  # Keep emitting silent frames when speakers are quiet
) as stream:
    outcome = stream.read(frames=1600, timeout_ms=200)  # 100 ms @ 16 kHz
    for block in outcome.blocks:
        samples = block.to_numpy()  # 2D C-contiguous ndarray: shape (frames, 1), dtype float32
```

### 5. `asyncio`, Zero-Allocation `read_into`, & Live Target Hot-Swap

```python
import asyncio
import capture_system_or_process_audio as cspa

async def main() -> None:
    # Non-blocking async iteration / read_async:
    async with cspa.capture(cspa.default_output(), silence_on_idle=True) as stream:
        outcome = await stream.read_async(frames=480, timeout_ms=200)
        print("Async frames:", outcome.frames)

        # Hot-swap capture targets mid-session without losing the stream handle:
        stream.update_targets([cspa.default_output(), cspa.microphone()])

    # Zero-allocation steady-state read_into (safe on -Xgil=0 via Python critical sections):
    conv = cspa.OutputConverter(rate=48000, channels=2, sample_format=cspa.SampleType.I16)  # or "i16"
    with cspa.capture(cspa.default_output(), output_converter=conv, silence_on_idle=True) as sync_stream:
        buf = bytearray(480 * 2 * 2)
        res = sync_stream.read_into(buf, frames=480, timeout_ms=200)
        print("Copied bytes:", res.copy_bytes)

asyncio.run(main())
```

---

## Migrating From `PyAudioWPatch` & Ecosystem Drop-In `Adapters`

[`PyAudioWPatch`](https://github.com/s0d3s/PyAudioWPatch) (created by `@s0d3s`, **140,000+ monthly PyPI downloads** across **340+ open-source repositories**) brought Windows WASAPI loopback to `PyAudio`, but PortAudio's C architecture made the most-requested user features — single-app isolation, macOS/Linux capture, `[Mic + Speaker]` drift sync, silent-speaker hang protection, and `-Xgil=0` free-threading — impossible to implement there. **`capture-system-or-process-audio` is the result of nearly a year of ground-up safe-Rust development and polish** built specifically to solve them:

| Common Task | `PyAudioWPatch` (Windows Only) | `capture_system_or_process_audio` (Win · Linux · macOS) |
| --- | --- | --- |
| Default speaker loopback | `p.get_default_wasapi_loopback()` | `cspa.default_output()` *(auto-follows device changes!)* |
| Record one specific app | Not supported | `cspa.find_app("Zoom")` or `cspa.process(pid)` |
| Prevent hang during speaker silence | Blocks forever on `stream.read()` | Pass `silence_on_idle=True` to `cspa.capture(...)` |
| Resample to `16 kHz` mono `i16`/`f32` | Manual external resampler | `output_converter=cspa.OutputConverter(rate=16000, channels=1, sample_format=cspa.SampleType.I16)` *(or `"i16"`)* |
| Zero-copy NumPy array | `np.frombuffer(data, dtype=...)` | `block.to_numpy(copy=False)` -> `(frames, channels)` |

### Zero-Rewrite Drop-In Ecosystem `Adapters` (`capture_system_or_process_audio.adapters.*`)

Need to upgrade an existing `PyAudioWPatch`, `pyaudio`, `sounddevice`, `SoundCard`, `SpeechRecognition`, `faster-whisper`, or `PvRecorder` codebase without rewriting its consumer loop? All 5 pure-Python drop-in adapter modules ship inside this wheel with **`silence_on_idle=True`** deadlock protection by default and **zero PortAudio C dependencies**:

```python
import capture_system_or_process_audio as cspa
import capture_system_or_process_audio.adapters.pyaudio as pyaudio
import capture_system_or_process_audio.adapters.sounddevice as sd
from capture_system_or_process_audio.adapters.stt import WhisperStream

# 1. PyAudioWPatch / PyAudio drop-in (works across Windows, Linux & macOS!):
with pyaudio.PyAudio() as p:
    loopback = p.get_default_wasapi_loopback()
    with p.open(
        format=pyaudio.paInt16,
        channels=int(loopback["maxInputChannels"]) or 2,
        rate=int(loopback["defaultSampleRate"]),
        input=True,
        input_device_index=loopback["index"],
        frames_per_buffer=1024,
    ) as pa_stream:
        pcm_bytes = pa_stream.read(1024, exception_on_overflow=False)

# 2. sounddevice 2D (frames, channels) drop-in with single-app or [Mic + Speakers] target=:
with sd.InputStream(samplerate=16000, channels=1, dtype="float32", target=cspa.default_output()) as sd_stream:
    arr_2d, overflowed = sd_stream.read(1600)

# 3. 16 kHz 1D float32 sliding windows for faster-whisper (sync or `async for`):
with WhisperStream(target=cspa.default_output(), window_seconds=0.2, step_seconds=0.1) as ws:
    whisper_1d = ws.read_window()
```

| Submodule | Drop-In Surface | Documentation |
| --- | --- | --- |
| `adapters.pyaudio` | `PyAudio`, `Stream.read`, `stream_callback`, `get_default_wasapi_loopback()`, `pa*` constants | [PyAudio & PyAudioWPatch Guide](https://s0d3s.github.io/capture-system-or-process-audio/adapters/pyaudio-and-pyaudiowpatch/) |
| `adapters.sounddevice` | `InputStream`, `RawInputStream` (`int24`, zero NumPy), `rec()`, `wait()`, `CallbackFlags`, `query_devices()` | [sounddevice Guide](https://s0d3s.github.io/capture-system-or-process-audio/adapters/sounddevice/) |
| `adapters.soundcard` | `default_microphone()`, `get_microphone(..., include_loopback=True)` (macOS included!), `app_microphone()`, `Recorder` | [SoundCard Guide](https://s0d3s.github.io/capture-system-or-process-audio/adapters/soundcard/) |
| `adapters.speech_recognition` | `Microphone`, `LoopbackSource`, `make_audio_source()` (`sr.AudioSource`, zero `PyAudio` needed) | [SpeechRecognition Guide](https://s0d3s.github.io/capture-system-or-process-audio/adapters/speech-recognition/) |
| `adapters.stt` | `WhisperStream`, `iter_whisper_chunks()`, `aiter_whisper_chunks()`, `VadStream`, `PvRecorder`, `to_pyav_frame()` | [Whisper, VAD & PvRecorder Guide](https://s0d3s.github.io/capture-system-or-process-audio/adapters/whisper-and-live-stt/) |

Full signatures for all 69 adapter exports: [Python Drop-In Adapters API Reference](https://s0d3s.github.io/capture-system-or-process-audio/reference/python/adapters/).

---

## OS Recording Permissions & Discovery

Inspect or request OS recording consent (`Microphone`, `SystemAudio`, `ScreenRecording`) cleanly across Windows, macOS, and Linux:

```python
import capture_system_or_process_audio as cspa

# Side-effect-free preflight (never triggers modal OS popups on CI or background workers):
report = cspa.check_permissions(cspa.default_output())
print("System audio state:", report.system_audio.state.value, "granted:", report.system_audio.is_granted)

# Enumerate active audio-producing applications, output endpoints, and microphones:
catalog = cspa.discover(active_only=False)
for app in catalog.applications:
    print(f"App: {app.name} (pid={app.pid}, backends={[b.value for b in app.available_backends]})")

# Preview the exact backend & mixer plan without opening hardware streams:
plan = cspa.request([cspa.microphone(), cspa.default_output()]).inspect()
print("Resolution:", plan.combine_resolution.value, "software_mix:", plan.uses_software_mixer)
```

- Streams use `PermissionPolicy.AUTO_REQUEST` by default on interactive runs; pass `request_permissions=False` (`PermissionPolicy.CHECK_ONLY`) to opt out of OS prompts and raise standard Python `PermissionError` (`OSError`) when denied.

---

## Platform Support Matrix

Capabilities differ across operating systems. Unsupported scopes or OS versions raise explicit errors rather than silently falling back to full-system capture:

| Platform | Backends (`Backends`) | Supported Scopes & Capabilities | Explicit Rejections / Notes |
| --- | --- | --- | --- |
| **Windows 10 / 11** (`x86_64`, `ARM64`) | `[BackendId.WASAPI]` | `default_output` & `microphone` (`follow`/`pin`), `device(id)` & `input_device(id)` (`>= 19041`); `process`/`application` `scope="tree"` (`>= 20348`) and `cspa_mixer`. | `scope="exact"` and uncalibrated `timing="precise"` reject explicitly. |
| **Linux** (`x86_64`, `aarch64`) | `[BackendId.PIPEWIRE, BackendId.PULSEAUDIO]` (runtime `dlopen` of `libpipewire-0.3.so.0 >= 0.3.65` & `libpulse.so.0 >= 15.0`, `0` compile-time `NEEDED` links) | PipeWire & PulseAudio output endpoints, microphones (`.monitor` sinks excluded), PipeWire `native_graph_mix` fan-in, PulseAudio per-stream `cspa_mixer`, and cross-backend `[pipewire + pulseaudio]` `cspa_mixer`. | `native_kernel_capture` for `process`/`application` and uncalibrated `timing="precise"` reject explicitly. |
| **macOS** (`Apple Silicon arm64`, `Intel x86_64`) | `[BackendId.COREAUDIO, BackendId.SCREENCAPTUREKIT]` | Core Audio Process Taps (`macOS 14.2+`), Core Audio HAL microphone input (`macOS 13.0+`), ScreenCaptureKit `application` (`scope="exact"`, `macOS 13.0+`), and cross-backend `[screencapturekit + coreaudio]` `cspa_mixer`. | SCK `scope="tree"` and uncalibrated `timing="precise"` reject explicitly. |

---

## Links & License

- **Official Documentation, Python Handbook & `.pyi` API Reference:** <https://s0d3s.github.io/capture-system-or-process-audio/>
- **Source, Rust / C / C++ SDKs & Live TUI Demo:** <https://github.com/s0d3s/capture-system-or-process-audio>
- **Prebuilt Binaries & Releases:** <https://github.com/s0d3s/capture-system-or-process-audio/releases>
- **License:** Dual-licensed under [MIT](https://github.com/s0d3s/capture-system-or-process-audio/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/s0d3s/capture-system-or-process-audio/blob/main/LICENSE-APACHE), at your option.
