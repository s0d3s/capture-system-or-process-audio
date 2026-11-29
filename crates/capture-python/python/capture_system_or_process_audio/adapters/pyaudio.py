"""Drop-in ``PyAudio`` (``0.2.14``) & ``PyAudioWPatch`` (``0.2.12.9``) compatibility adapter.

Supports ``PyAudio``, ``Stream.read(num_frames, exception_on_overflow=...)``,
``stream_callback``, ``get_read_available()``, ``get_sample_size()``,
``get_format_from_width()``, and ``PyAudioWPatch`` loopback helpers
(``get_default_wasapi_loopback()`` & ``get_loopback_device_info_generator()``) —
upgrading legacy microphone and Windows-only WASAPI loopback scripts to
cross-platform system, single-application, process-tree, or mixed capture
with zero third-party dependencies.
"""

from __future__ import annotations

import sys
import threading
import time
from collections.abc import Callable, Iterator, Sequence
from typing import Any

import capture_system_or_process_audio as cspa

from ._core import (
    DEFAULT_IDLE_GRACE_NS,
    DEFAULT_READ_TIMEOUT_MS,
    AdapterFormatSpec,
    DeferredSession,
    DeviceEntry,
    DeviceIndexTable,
    ExactFrameBuffer,
    OverflowTracker,
    convert_s16_bytes_to_i8,
    convert_s16_bytes_to_u8,
    resolve_adapter_format,
    resolve_targets,
)

__all__ = [
    "PyAudio",
    "Stream",
    "get_format_from_width",
    "get_sample_size",
    "paALSA",
    "paAbort",
    "paBadStreamPtr",
    "paCanNotReadFromACallbackStream",
    "paCanNotReadFromAnOutputOnlyStream",
    "paComplete",
    "paContinue",
    "paCoreAudio",
    "paCustomFormat",
    "paFloat32",
    "paFramesPerBufferUnspecified",
    "paInputOverflow",
    "paInputOverflowed",
    "paInputUnderflow",
    "paInt8",
    "paInt16",
    "paInt24",
    "paInt32",
    "paNoError",
    "paOutputOverflow",
    "paOutputUnderflow",
    "paPrimingOutput",
    "paUInt8",
    "paWASAPI",
]

# Sample format constants matching PortAudio / PyAudio:
paFloat32: int = 1
paInt32: int = 2
paInt24: int = 4
paInt16: int = 8
paInt8: int = 16
paUInt8: int = 32
paCustomFormat: int = 65536

# Callback continuation flags:
paContinue: int = 0
paComplete: int = 1
paAbort: int = 2

# Callback status bitmasks:
paInputUnderflow: int = 0x01
paInputOverflow: int = 0x02
paOutputUnderflow: int = 0x04
paOutputOverflow: int = 0x08
paPrimingOutput: int = 0x10

# Stream & error codes:
paNoError: int = 0
paFramesPerBufferUnspecified: int = 0
paInputOverflowed: int = -9981
paCanNotReadFromACallbackStream: int = -9983
paBadStreamPtr: int = -9988
paCanNotReadFromAnOutputOnlyStream: int = -9974

# Host API type IDs:
paCoreAudio: int = 5
paALSA: int = 8
paWASAPI: int = 13

# Sentinel index representing dynamic DefaultOutput(FOLLOW) when returned by
# `get_default_wasapi_loopback()` on headless hosts or cross-platform follow flows:
_DEFAULT_FOLLOW_LOOPBACK_SENTINEL: int = -2

_PA_FORMAT_TO_DTYPE: dict[int, tuple[str, int]] = {
    paFloat32: ("float32", 4),
    paInt32: ("int32", 4),
    paInt24: ("int24", 3),
    paInt16: ("int16", 2),
    paInt8: ("int8", 1),
    paUInt8: ("uint8", 1),
}


def get_sample_size(format: int) -> int:
    """Return byte width per single-channel sample for a PortAudio format constant."""
    fmt = int(format)
    entry = _PA_FORMAT_TO_DTYPE.get(fmt)
    if entry is None:
        raise ValueError(f"Invalid PortAudio format constant: {format!r}")
    return entry[1]


def get_format_from_width(width: int, unsigned: bool = True) -> int:
    """Return the PortAudio format constant for a byte width (matching upstream PyAudio).

    Note: ``width == 4`` returns ``paFloat32`` (``1``), matching upstream PyAudio's
    implementation. Pass ``paInt32`` explicitly when 32-bit integer PCM is desired.
    """
    w = int(width)
    if w == 1:
        return paUInt8 if unsigned else paInt8
    if w == 2:
        return paInt16
    if w == 3:
        return paInt24
    if w == 4:
        return paFloat32
    raise ValueError(f"Invalid sample byte width: {width!r}")


def _host_api_type_for_platform() -> int:
    if sys.platform == "win32":
        return paWASAPI
    if sys.platform == "darwin":
        return paCoreAudio
    return paALSA


def _entry_to_pa_dict(entry: DeviceEntry) -> dict[str, Any]:
    return {
        "index": entry.index,
        "structVersion": 2,
        "name": entry.name,
        "hostApi": 0,
        "maxInputChannels": entry.max_input_channels,
        "maxOutputChannels": entry.max_output_channels,
        "defaultLowInputLatency": 0.01,
        "defaultLowOutputLatency": 0.01,
        "defaultHighInputLatency": 0.04,
        "defaultHighOutputLatency": 0.04,
        "defaultSampleRate": entry.default_sample_rate,
        "isLoopbackDevice": entry.is_loopback,
        "deviceId": entry.device_id,
    }


class Stream:
    """Drop-in ``pyaudio.Stream`` / ``pyaudiowpatch.Stream`` capture handle."""

    def __init__(
        self,
        pa_manager: PyAudio,
        *,
        format: int,
        channels: int,
        rate: int,
        input: bool = False,
        output: bool = False,
        input_device_index: int | None = None,
        output_device_index: int | None = None,
        frames_per_buffer: int = paFramesPerBufferUnspecified,
        start: bool = True,
        input_host_api_specific_stream_info: Any = None,
        output_host_api_specific_stream_info: Any = None,
        stream_callback: Callable[[bytes | None, int, dict[str, float], int], tuple[bytes | None, int]]
        | None = None,
        target: cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
        silence_on_idle: bool = True,
        idle_grace_ns: int = DEFAULT_IDLE_GRACE_NS,
        close_on_overflow_exception: bool = False,
        combine_mode: cspa.CombineMode | str = cspa.CombineMode.AUTO,
        tree_strategy: cspa.ProcessTreeRange | cspa.ProcessTreeStrategy | str | None = None,
        backends: cspa.Backends | None = None,
        on_input_failure: cspa.OnInputFailure | str = cspa.OnInputFailure.DEGRADE,
        allow_reroute: bool = False,
        cleanup_timeout_ms: int = 2000,
        request_permissions: bool | None = None,
        permission_policy: cspa.PermissionPolicy | str | None = None,
        _stream_factory: Callable[[], cspa.ManagedStream] | None = None,
        _device_table: DeviceIndexTable | None = None,
    ) -> None:
        del output_device_index, input_host_api_specific_stream_info, output_host_api_specific_stream_info
        if output and not input:
            raise OSError(paCanNotReadFromAnOutputOnlyStream, "Output-only playback streams are not supported")
        if not input:
            raise ValueError("Must specify input=True to open a capture stream")
        if stream_callback is not None and not callable(stream_callback):
            raise TypeError("stream_callback must be callable or None")

        fmt_code = int(format)
        fmt_entry = _PA_FORMAT_TO_DTYPE.get(fmt_code)
        if fmt_entry is None:
            raise ValueError(f"Unsupported PortAudio format constant: {format!r}")
        dtype_name, _ = fmt_entry
        fpb = int(frames_per_buffer)
        if fpb < 0:
            raise ValueError(f"frames_per_buffer must be >= 0, got {fpb}")

        self._pa_manager = pa_manager
        self._format = fmt_code
        self._channels = int(channels)
        self._rate = int(rate)
        self._frames_per_buffer = fpb
        self._is_input = True
        self._is_output = bool(output)
        self._stream_callback = stream_callback
        self._close_on_overflow_exception = bool(close_on_overflow_exception)

        self._spec: AdapterFormatSpec = resolve_adapter_format(
            samplerate=self._rate,
            channels=self._channels,
            dtype=dtype_name,
            allow_int24=True,
            allow_float64=False,
        )

        if _stream_factory is not None:
            resolved_targets = [cspa.default_output()]
        elif target is not None:
            if input_device_index is not None:
                raise ValueError("Pass either 'target' or 'input_device_index', not both")
            resolved_targets = resolve_targets(target=target, backends=backends)
        elif input_device_index == _DEFAULT_FOLLOW_LOOPBACK_SENTINEL:
            resolved_targets = [cspa.default_output()]
        else:
            table = _device_table if _device_table is not None else pa_manager._get_table()
            if input_device_index is not None:
                entry = table.get_by_index(int(input_device_index), include_loopback=True)
                # Preserve automatic default-output Follow behavior when opening the default loopback entry:
                if entry.is_loopback and entry.is_default:
                    resolved_targets = [cspa.default_output()]
                else:
                    resolved_targets = [entry.target]
            else:
                resolved_targets = [cspa.microphone()]

        self._session = DeferredSession(
            resolved_targets,
            self._spec,
            silence_on_idle=silence_on_idle,
            idle_grace_ns=idle_grace_ns,
            combine_mode=combine_mode,
            tree_strategy=tree_strategy,
            backends=backends,
            on_input_failure=on_input_failure,
            allow_reroute=allow_reroute,
            cleanup_timeout_ms=cleanup_timeout_ms,
            request_permissions=request_permissions,
            permission_policy=permission_policy,
            stream_factory=_stream_factory,
        )

        self._cb_lock = threading.Lock()
        self._cb_thread: threading.Thread | None = None
        self._cb_stop_event = threading.Event()
        self._cb_cancel = cspa.Cancellation()
        self._cb_active = False
        self._last_callback_error: BaseException | None = None
        self._t0: float | None = None

        if start:
            self.start_stream()

    @property
    def last_callback_error(self) -> BaseException | None:
        return self._last_callback_error

    def start_stream(self) -> None:
        if self._session.closed:
            raise OSError(paBadStreamPtr, "Stream closed")
        if self.is_active():
            return
        stream, buf = self._session.start()
        self._t0 = time.perf_counter()

        if self._stream_callback is not None:
            with self._cb_lock:
                self._cb_stop_event.clear()
                self._cb_cancel = cspa.Cancellation()
                self._cb_active = True
                worker = threading.Thread(
                    target=self._run_callback_worker,
                    args=(stream, buf, self._cb_stop_event, self._cb_cancel),
                    name="cspa-pa-callback",
                    daemon=True,
                )
                self._cb_thread = worker
            worker.start()

    def stop_stream(self) -> None:
        if self._session.closed:
            raise OSError(paBadStreamPtr, "Stream closed")
        self._stop_worker_and_session(abort=False)

    def _stop_worker_and_session(self, *, abort: bool) -> None:
        worker: threading.Thread | None = None
        with self._cb_lock:
            if self._cb_thread is not None:
                self._cb_stop_event.set()
                self._cb_cancel.cancel()
                worker = self._cb_thread
                self._cb_thread = None
        try:
            if self._session.active:
                _, buf = self._session.current_handles()
                buf.cancel()
        except RuntimeError:
            pass
        if worker is not None and worker is not threading.current_thread():
            worker.join(timeout=5.0)
        self._session.stop(abort=abort)

    def close(self) -> None:
        if not self._session.closed:
            self._stop_worker_and_session(abort=True)
            self._session.close()
        self._pa_manager._unregister_stream(self)

    def is_active(self) -> bool:
        if self._session.closed:
            raise OSError(paBadStreamPtr, "Stream closed")
        if self._stream_callback is not None:
            with self._cb_lock:
                return self._cb_active
        return self._session.active

    def is_stopped(self) -> bool:
        if self._session.closed:
            raise OSError(paBadStreamPtr, "Stream closed")
        return not self.is_active()

    def get_time(self) -> float:
        if self._session.closed:
            raise OSError(paBadStreamPtr, "Stream closed")
        t0 = self._t0
        return 0.0 if t0 is None else (time.perf_counter() - t0)

    def get_input_latency(self) -> float:
        if self._session.closed:
            raise OSError(paBadStreamPtr, "Stream closed")
        return 0.01

    def get_output_latency(self) -> float:
        if self._session.closed:
            raise OSError(paBadStreamPtr, "Stream closed")
        return 0.0

    def get_cpu_load(self) -> float:
        if self._session.closed:
            raise OSError(paBadStreamPtr, "Stream closed")
        return 0.0

    def get_read_available(self) -> int:
        if self._session.closed:
            raise OSError(paBadStreamPtr, "Stream closed")
        if self._stream_callback is not None:
            raise OSError(paCanNotReadFromACallbackStream, "Cannot query read_available on callback stream")
        if not self._session.active:
            return 0
        _, buf = self._session.current_handles()
        return buf.poll_available()

    def _pull_bytes(self, num_frames: int, buf: ExactFrameBuffer) -> tuple[bytes, int, bool]:
        if num_frames == 0:
            return b"", 0, False
        raw, got, ovf = buf.read_exact_bytes(num_frames)
        dt = self._spec.caller_dtype
        if dt == "int8":
            return convert_s16_bytes_to_i8(raw), got, ovf
        if dt == "uint8":
            return convert_s16_bytes_to_u8(raw), got, ovf
        return raw, got, ovf

    def read(self, num_frames: int, exception_on_overflow: bool = True) -> bytes:
        if self._session.closed:
            raise OSError(paBadStreamPtr, "Stream closed")
        if not self._is_input:
            raise OSError(paCanNotReadFromAnOutputOnlyStream, "Not an input stream")
        if self._stream_callback is not None:
            raise OSError(paCanNotReadFromACallbackStream, "Cannot read from a callback stream")
        if not self._session.active:
            raise OSError(paBadStreamPtr, "Stream is stopped")

        req_frames = int(num_frames)
        if req_frames < 0:
            raise ValueError(f"Invalid number of frames: {req_frames}")
        if req_frames == 0:
            return b""

        _, buf = self._session.current_handles()
        payload, _, ovf = self._pull_bytes(req_frames, buf)
        if ovf and exception_on_overflow:
            if self._close_on_overflow_exception:
                self.close()
            raise OSError(paInputOverflowed, "Input overflowed")
        return payload

    @staticmethod
    def _parse_callback_return(ret: Any) -> int:
        if not isinstance(ret, tuple) or len(ret) != 2:
            raise TypeError(
                f"PyAudio stream_callback must return a 2-tuple (out_data, flag), got {ret!r}"
            )
        out_data, flag = ret
        if out_data is not None and not isinstance(out_data, (bytes, bytearray, memoryview)):
            raise TypeError(
                f"stream_callback out_data must be bytes or None, got {type(out_data).__name__}"
            )
        if isinstance(flag, bool) or not isinstance(flag, int):
            raise TypeError(f"stream_callback flag must be an int, got {type(flag).__name__}")
        if flag not in (paContinue, paComplete, paAbort):
            raise ValueError(f"Invalid PyAudio callback flag: {flag}")
        return flag

    def _run_callback_worker(
        self,
        stream: cspa.ManagedStream,
        buf: ExactFrameBuffer,
        stop_event: threading.Event,
        cancel_tok: cspa.Cancellation,
    ) -> None:
        cb = self._stream_callback
        assert cb is not None
        rate = float(self._rate)
        t0 = self._t0 if self._t0 is not None else time.perf_counter()
        ovf_tracker = OverflowTracker(stream)
        cum_frames = 0
        stop_mode: cspa.StopMode | None = None

        try:
            if self._frames_per_buffer == paFramesPerBufferUnspecified and self._spec.is_direct_wire_match:
                while not stop_event.is_set():
                    outcome = stream.read(480, timeout_ms=DEFAULT_READ_TIMEOUT_MS, cancel=cancel_tok)
                    had_ovf = ovf_tracker.observe_outcome(outcome)
                    if outcome.reason is cspa.PartialReason.FAILURE and outcome.failure not in (
                        cspa.FailureKind.QUEUE_OVERFLOW,
                        cspa.FailureKind.POOL_EXHAUSTION,
                    ):
                        break
                    if outcome.frames == 0:
                        if outcome.reason in (cspa.PartialReason.EOF, cspa.PartialReason.CANCELLED):
                            break
                        continue

                    first_in_batch = True
                    for blk in outcome.blocks:
                        if stop_event.is_set():
                            break
                        f_cnt = blk.frames
                        if f_cnt == 0:
                            continue
                        status_flags = paInputOverflow if (had_ovf and first_in_batch) else paNoError
                        first_in_batch = False
                        time_info = {
                            "input_buffer_adc_time": cum_frames / rate,
                            "current_time": time.perf_counter() - t0,
                            "output_buffer_dac_time": 0.0,
                        }
                        cum_frames += f_cnt
                        in_bytes = bytes(memoryview(blk))
                        try:
                            flag = self._parse_callback_return(cb(in_bytes, f_cnt, time_info, status_flags))
                        except BaseException as exc:
                            self._last_callback_error = exc
                            stop_event.set()
                            stop_mode = cspa.StopMode.ABORT
                            break

                        if flag == paComplete:
                            stop_event.set()
                            stop_mode = cspa.StopMode.DRAIN
                            break
                        if flag == paAbort:
                            stop_event.set()
                            stop_mode = cspa.StopMode.ABORT
                            break
            else:
                chunk_frames = self._frames_per_buffer if self._frames_per_buffer > 0 else 480
                while not stop_event.is_set():
                    in_bytes, got, had_ovf = self._pull_bytes(chunk_frames, buf)
                    if got == 0:
                        break
                    status_flags = paInputOverflow if had_ovf else paNoError
                    time_info = {
                        "input_buffer_adc_time": cum_frames / rate,
                        "current_time": time.perf_counter() - t0,
                        "output_buffer_dac_time": 0.0,
                    }
                    cum_frames += got
                    try:
                        flag = self._parse_callback_return(cb(in_bytes, got, time_info, status_flags))
                    except BaseException as exc:
                        self._last_callback_error = exc
                        stop_event.set()
                        stop_mode = cspa.StopMode.ABORT
                        break

                    if flag == paComplete:
                        stop_event.set()
                        stop_mode = cspa.StopMode.DRAIN
                        break
                    if flag == paAbort or got < chunk_frames:
                        stop_event.set()
                        stop_mode = cspa.StopMode.ABORT if flag == paAbort else cspa.StopMode.DRAIN
                        break
        finally:
            if stop_mode is not None:
                try:
                    stream.stop(stop_mode)
                except Exception:
                    pass
            with self._cb_lock:
                self._cb_active = False

    def __enter__(self) -> Stream:
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> bool:
        try:
            if not self._session.closed and self.is_active():
                self.stop_stream()
        finally:
            self.close()
        return False


class PyAudio:
    """Drop-in ``pyaudio.PyAudio`` & ``pyaudiowpatch.PyAudio`` manager."""

    Stream = Stream

    def __init__(
        self,
        *,
        backends: cspa.Backends | None = None,
        _device_table: DeviceIndexTable | None = None,
    ) -> None:
        self._backends = backends
        self._injected_table = _device_table
        self._cached_table: DeviceIndexTable | None = _device_table
        self._lock = threading.Lock()
        self._streams: set[Stream] = set()
        self._terminated = False

    def _get_table(self, *, refresh: bool = False) -> DeviceIndexTable:
        if self._injected_table is not None:
            return self._injected_table
        with self._lock:
            if self._cached_table is None or refresh:
                self._cached_table = DeviceIndexTable.from_system(backends=self._backends)
            return self._cached_table

    def _unregister_stream(self, stream: Stream) -> None:
        with self._lock:
            self._streams.discard(stream)

    def get_sample_size(self, format: int) -> int:
        return get_sample_size(format)

    def get_format_from_width(self, width: int, unsigned: bool = True) -> int:
        return get_format_from_width(width, unsigned=unsigned)

    def open(self, *args: Any, **kwargs: Any) -> Stream:
        if self._terminated:
            raise RuntimeError("PyAudio instance has been terminated")
        stream = Stream(self, *args, **kwargs)
        with self._lock:
            self._streams.add(stream)
        return stream

    def close(self, stream: Stream) -> None:
        stream.close()

    def terminate(self) -> None:
        with self._lock:
            self._terminated = True
            open_streams = list(self._streams)
            self._streams.clear()
        for st in open_streams:
            st.close()

    def __enter__(self) -> PyAudio:
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> bool:
        self.terminate()
        return False

    def get_host_api_count(self) -> int:
        return 1

    def get_default_host_api_info(self) -> dict[str, Any]:
        return self.get_host_api_info_by_index(0)

    def get_host_api_info_by_index(self, host_api_index: int) -> dict[str, Any]:
        if int(host_api_index) != 0:
            raise OSError(-9979, f"Invalid host API index {host_api_index}")
        table = self._get_table()
        def_in = table.default_input_entry()
        def_out = table.default_loopback_entry()
        return {
            "index": 0,
            "structVersion": 1,
            "type": _host_api_type_for_platform(),
            "name": "CSPA Native Audio",
            "deviceCount": len(table),
            "defaultInputDevice": def_in.index if def_in is not None else -1,
            "defaultOutputDevice": def_out.index if def_out is not None else -1,
        }

    def get_host_api_info_by_type(self, host_api_type: int) -> dict[str, Any]:
        del host_api_type
        return self.get_host_api_info_by_index(0)

    def get_device_count(self) -> int:
        return len(self._get_table())

    def get_device_info_by_index(self, device_index: int) -> dict[str, Any]:
        entry = self._get_table().get_by_index(int(device_index), include_loopback=True)
        return _entry_to_pa_dict(entry)

    def get_default_input_device_info(self) -> dict[str, Any]:
        entry = self._get_table().default_input_entry()
        if entry is None:
            raise OSError(-9996, "No default input device available")
        return _entry_to_pa_dict(entry)

    def get_default_output_device_info(self) -> dict[str, Any]:
        entry = self._get_table().default_loopback_entry()
        if entry is None:
            raise OSError(-9996, "No default output device available")
        info = _entry_to_pa_dict(entry)
        info["name"] = info["name"].removesuffix(" [Loopback]")
        info["isLoopbackDevice"] = False
        info["maxInputChannels"] = 0
        info["maxOutputChannels"] = 2
        return info

    def get_loopback_device_info_generator(self) -> Iterator[dict[str, Any]]:
        """Yield loopback output endpoints (``PyAudioWPatch`` compatibility across Win/Linux/macOS)."""
        for entry in self._get_table().entries:
            if entry.is_loopback:
                yield _entry_to_pa_dict(entry)

    def get_default_wasapi_loopback(self) -> dict[str, Any]:
        """Return default system loopback info (works cross-OS across Windows, Linux, and macOS).

        Passing ``input_device_index=loopback["index"]`` to ``open(...)`` automatically
        captures ``cspa.default_output()`` (following OS default speaker switches).
        """
        entry = self._get_table().default_loopback_entry()
        if entry is not None:
            return _entry_to_pa_dict(entry)
        return {
            "index": _DEFAULT_FOLLOW_LOOPBACK_SENTINEL,
            "structVersion": 2,
            "name": "Default Output [Loopback]",
            "hostApi": 0,
            "maxInputChannels": 2,
            "maxOutputChannels": 0,
            "defaultLowInputLatency": 0.01,
            "defaultLowOutputLatency": 0.01,
            "defaultHighInputLatency": 0.04,
            "defaultHighOutputLatency": 0.04,
            "defaultSampleRate": 48_000.0,
            "isLoopbackDevice": True,
            "deviceId": "default_output",
        }
