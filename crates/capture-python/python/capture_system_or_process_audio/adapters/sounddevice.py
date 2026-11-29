"""Drop-in ``python-sounddevice`` compatibility adapter for ``capture_system_or_process_audio``.

Provides ``InputStream`` (2D ``(frames, channels)`` NumPy arrays), ``RawInputStream``
(zero-NumPy 1D byte buffers including packed 24-bit ``'int24'``), ``rec()`` + ``wait()`` /
``stop()``, ``CallbackFlags``, ``CallbackStop``, ``CallbackAbort``, and ``query_devices()``
backed by cross-platform system loopback, single-application, process-tree, or mixed
``[Microphone + Application]`` capture.
"""

from __future__ import annotations

import sys
import threading
import time
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from typing import Any

import capture_system_or_process_audio as cspa

from ._core import (
    DEFAULT_CHANNELS,
    DEFAULT_IDLE_GRACE_NS,
    DEFAULT_READ_TIMEOUT_MS,
    DEFAULT_SAMPLE_RATE,
    AdapterFormatSpec,
    DeferredSession,
    DeviceEntry,
    DeviceIndexTable,
    ExactFrameBuffer,
    OverflowTracker,
    convert_s16_bytes_to_i8,
    convert_s16_bytes_to_u8,
    require_numpy,
    resolve_adapter_format,
    resolve_targets,
)

__all__ = [
    "CallbackAbort",
    "CallbackFlags",
    "CallbackStop",
    "DeviceList",
    "InputStream",
    "PortAudioError",
    "RawInputStream",
    "check_input_settings",
    "default",
    "get_status",
    "get_stream",
    "query_devices",
    "query_hostapis",
    "rec",
    "stop",
    "wait",
]


class PortAudioError(Exception):
    """Exception matching ``sounddevice.PortAudioError``."""


class CallbackStop(Exception):
    """Raise inside a stream callback to complete and stop the stream cleanly."""


class CallbackAbort(Exception):
    """Raise inside a stream callback to abort the stream immediately."""


class CallbackFlags:
    """Bitwise status flags passed to stream callbacks and returned by ``wait()``."""

    _INPUT_UNDERFLOW: int = 0x01
    _INPUT_OVERFLOW: int = 0x02
    _OUTPUT_UNDERFLOW: int = 0x04
    _OUTPUT_OVERFLOW: int = 0x08
    _PRIMING_OUTPUT: int = 0x10

    __slots__ = ("_flags",)

    def __init__(self, flags: int = 0) -> None:
        self._flags = int(flags)

    @property
    def input_underflow(self) -> bool:
        return bool(self._flags & self._INPUT_UNDERFLOW)

    @input_underflow.setter
    def input_underflow(self, value: bool) -> None:
        self._set_bit(self._INPUT_UNDERFLOW, value)

    @property
    def input_overflow(self) -> bool:
        return bool(self._flags & self._INPUT_OVERFLOW)

    @input_overflow.setter
    def input_overflow(self, value: bool) -> None:
        self._set_bit(self._INPUT_OVERFLOW, value)

    @property
    def output_underflow(self) -> bool:
        return bool(self._flags & self._OUTPUT_UNDERFLOW)

    @output_underflow.setter
    def output_underflow(self, value: bool) -> None:
        self._set_bit(self._OUTPUT_UNDERFLOW, value)

    @property
    def output_overflow(self) -> bool:
        return bool(self._flags & self._OUTPUT_OVERFLOW)

    @output_overflow.setter
    def output_overflow(self, value: bool) -> None:
        self._set_bit(self._OUTPUT_OVERFLOW, value)

    @property
    def priming_output(self) -> bool:
        return bool(self._flags & self._PRIMING_OUTPUT)

    @priming_output.setter
    def priming_output(self, value: bool) -> None:
        self._set_bit(self._PRIMING_OUTPUT, value)

    def _set_bit(self, mask: int, enabled: bool) -> None:
        if enabled:
            self._flags |= mask
        else:
            self._flags &= ~mask

    def __bool__(self) -> bool:
        return self._flags != 0

    def __eq__(self, other: object) -> bool:
        if isinstance(other, CallbackFlags):
            return self._flags == other._flags
        return NotImplemented

    def __or__(self, other: CallbackFlags) -> CallbackFlags:
        if not isinstance(other, CallbackFlags):
            return NotImplemented
        return CallbackFlags(self._flags | other._flags)

    def __ior__(self, other: CallbackFlags) -> CallbackFlags:
        if not isinstance(other, CallbackFlags):
            return NotImplemented
        self._flags |= other._flags
        return self

    def __str__(self) -> str:
        parts: list[str] = []
        if self.input_underflow:
            parts.append("input underflow")
        if self.input_overflow:
            parts.append("input overflow")
        if self.output_underflow:
            parts.append("output underflow")
        if self.output_overflow:
            parts.append("output overflow")
        if self.priming_output:
            parts.append("priming output")
        return ", ".join(parts)

    def __repr__(self) -> str:
        desc = str(self)
        return f"<sounddevice.CallbackFlags: {desc}>" if desc else "<sounddevice.CallbackFlags>"


@dataclass(frozen=True, slots=True)
class _CallbackTime:
    """CamelCase callback timing attributes matching PortAudio's ``PaStreamCallbackTimeInfo``."""

    inputBufferAdcTime: float
    currentTime: float
    outputBufferDacTime: float = 0.0


class _DefaultSettings:
    """Mutable module-level default settings mirroring ``sounddevice.default``."""

    def __init__(self) -> None:
        self.reset()

    def reset(self) -> None:
        self.samplerate: float | None = None
        self.device: int | str | tuple[int | str | None, int | str | None] | None = None
        self.channels: int | tuple[int | None, int | None] | None = None
        self.dtype: str | tuple[str | None, str | None] | None = None
        self.latency: str | float | tuple[str | float | None, str | float | None] | None = None
        self.blocksize: int = 0
        self.clip_off: bool = False
        self.dither_off: bool = False
        self.never_drop_input: bool = False


default = _DefaultSettings()


def _pick_input_setting(val: Any) -> Any:
    if isinstance(val, tuple) and len(val) == 2:
        return val[0]
    return val


class DeviceList(list[dict[str, Any]]):
    """Printable list of device info dictionaries matching ``sounddevice.DeviceList``."""

    def __str__(self) -> str:
        lines: list[str] = []
        for d in self:
            marker = ">" if d.get("is_default") and not d.get("is_loopback") else " "
            lines.append(
                f"{marker} {d['index']:2d} {d['name']}, {d['hostapi_name']} "
                f"({d['max_input_channels']} in, {d['max_output_channels']} out)"
            )
        return "\n".join(lines)


def _entry_to_sd_dict(entry: DeviceEntry) -> dict[str, Any]:
    backend_name = entry.target.backend.value if entry.target.backend is not None else "native"
    return {
        "name": entry.name,
        "index": entry.index,
        "hostapi": 0,
        "hostapi_name": backend_name,
        "max_input_channels": entry.max_input_channels,
        "max_output_channels": entry.max_output_channels,
        "default_low_input_latency": 0.01,
        "default_low_output_latency": 0.01,
        "default_high_input_latency": 0.04,
        "default_high_output_latency": 0.04,
        "default_samplerate": entry.default_sample_rate,
        "device_id": entry.device_id,
        "is_loopback": entry.is_loopback,
        "is_default": entry.is_default,
    }


def query_hostapis(index: int | None = None) -> tuple[dict[str, Any], ...] | dict[str, Any]:
    """Return host backend descriptors in ``sounddevice.query_hostapis()`` format."""
    table = DeviceIndexTable.from_system()
    dev_indices = [e.index for e in table.entries]
    default_in = next((e.index for e in table.entries if not e.is_loopback and e.is_default), -1)
    default_out = next((e.index for e in table.entries if e.is_loopback and e.is_default), -1)
    info = {
        "name": cspa.Backends().windows[0].value if sys.platform == "win32" else "native",
        "devices": dev_indices,
        "default_input_device": default_in,
        "default_output_device": default_out,
    }
    if index is not None:
        if int(index) != 0:
            raise ValueError(f"Invalid host API index {index}")
        return info
    return (info,)


def query_devices(
    device: int | str | None = None,
    kind: str | None = None,
    *,
    include_loopback: bool = True,
    _table: DeviceIndexTable | None = None,
) -> DeviceList | dict[str, Any]:
    """Query available input and loopback endpoints in ``sounddevice`` dictionary format."""
    table = _table if _table is not None else DeviceIndexTable.from_system()
    if kind is not None:
        if kind == "input":
            entry = table.default_input_entry() if device is None else (
                table.get_by_index(device, include_loopback=include_loopback)
                if isinstance(device, int)
                else table.find_by_query(str(device), include_loopback=include_loopback)
            )
            if entry is None:
                raise PortAudioError("No default input device available")
            return _entry_to_sd_dict(entry)
        if kind == "output":
            entry = table.default_loopback_entry() if device is None else (
                table.get_by_index(device, include_loopback=True)
                if isinstance(device, int)
                else table.find_by_query(str(device), include_loopback=True)
            )
            if entry is None:
                raise PortAudioError("No default output device available")
            return _entry_to_sd_dict(entry)
        raise ValueError(f"Unsupported device kind {kind!r}; expected 'input', 'output', or None")

    if device is None:
        return DeviceList(
            _entry_to_sd_dict(e) for e in table.entries if include_loopback or not e.is_loopback
        )
    if isinstance(device, int):
        return _entry_to_sd_dict(table.get_by_index(device, include_loopback=include_loopback))
    if isinstance(device, str):
        return _entry_to_sd_dict(table.find_by_query(device, include_loopback=include_loopback))
    raise TypeError(f"Unsupported device query: {device!r}")


def check_input_settings(
    device: int | str | cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
    channels: int | None = None,
    dtype: Any = None,
    extra_settings: Any = None,
    samplerate: float | None = None,
    *,
    target: cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
) -> None:
    """Validate input stream parameters without opening an OS capture stream."""
    del extra_settings
    eff_device = _pick_input_setting(default.device) if (device is None and target is None) else device
    eff_rate = _pick_input_setting(default.samplerate) if samplerate is None else samplerate
    eff_ch = _pick_input_setting(default.channels) if channels is None else channels
    eff_dtype = _pick_input_setting(default.dtype) if dtype is None else dtype
    targets = resolve_targets(target=target, device=eff_device)
    spec = resolve_adapter_format(
        samplerate=eff_rate,
        channels=eff_ch,
        dtype="float32" if eff_dtype is None else eff_dtype,
        allow_int24=True,
    )
    DeferredSession(targets, spec)


class _BaseInputStream:
    """Shared implementation backing ``InputStream`` and ``RawInputStream``."""

    _IS_RAW: bool = False

    def __init__(
        self,
        samplerate: float | None = None,
        blocksize: int | None = None,
        device: int | str | cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
        channels: int | None = None,
        dtype: Any = None,
        latency: str | float | None = None,
        extra_settings: Any = None,
        callback: Callable[[Any, int, Any, CallbackFlags], None] | None = None,
        finished_callback: Callable[[], None] | None = None,
        clip_off: bool | None = None,
        dither_off: bool | None = None,
        never_drop_input: bool | None = None,
        *,
        target: cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
        silence_on_idle: bool = True,
        idle_grace_ns: int = DEFAULT_IDLE_GRACE_NS,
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
        del extra_settings
        if callback is not None and not callable(callback):
            raise TypeError("callback must be callable or None")
        if finished_callback is not None and not callable(finished_callback):
            raise TypeError("finished_callback must be callable or None")

        eff_rate = _pick_input_setting(default.samplerate) if samplerate is None else samplerate
        eff_ch = _pick_input_setting(default.channels) if channels is None else channels
        eff_dtype = _pick_input_setting(default.dtype) if dtype is None else dtype
        eff_blk = default.blocksize if blocksize is None else int(blocksize)
        if eff_blk < 0:
            raise ValueError(f"blocksize must be >= 0, got {eff_blk}")
        eff_clip_off = default.clip_off if clip_off is None else bool(clip_off)
        eff_dither_off = default.dither_off if dither_off is None else bool(dither_off)
        eff_never_drop = default.never_drop_input if never_drop_input is None else bool(never_drop_input)
        eff_device = _pick_input_setting(default.device) if (device is None and target is None) else device
        eff_latency = _pick_input_setting(default.latency) if latency is None else latency

        if not self._IS_RAW:
            # Verify NumPy availability early at InputStream construction:
            require_numpy()

        self._spec: AdapterFormatSpec = resolve_adapter_format(
            samplerate=DEFAULT_SAMPLE_RATE if eff_rate is None else eff_rate,
            channels=DEFAULT_CHANNELS if eff_ch is None else eff_ch,
            dtype="float32" if eff_dtype is None else eff_dtype,
            allow_int24=self._IS_RAW,
            allow_float64=False,
            dither_off=eff_dither_off,
            clip_off=eff_clip_off,
        )

        if _stream_factory is None:
            resolved_targets = resolve_targets(
                target=target,
                device=eff_device,
                table=_device_table,
                backends=backends,
            )
        else:
            resolved_targets = [cspa.default_output()]

        overflow_mode = cspa.Overflow.FAIL if eff_never_drop else cspa.Overflow.DROP_OLDEST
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
            overflow=overflow_mode,
            cleanup_timeout_ms=cleanup_timeout_ms,
            request_permissions=request_permissions,
            permission_policy=permission_policy,
            stream_factory=_stream_factory,
        )

        self._blocksize = eff_blk
        self._device_arg = eff_device
        self._latency: float = float(eff_latency) if isinstance(eff_latency, (int, float)) else 0.01
        self._callback = callback
        self._finished_callback = finished_callback
        self._cb_lock = threading.Lock()
        self._cb_thread: threading.Thread | None = None
        self._cb_stop_event = threading.Event()
        self._cb_cancel = cspa.Cancellation()
        self._cb_active = False
        self._last_callback_error: BaseException | None = None
        self._t0: float | None = None

    @property
    def last_callback_error(self) -> BaseException | None:
        return self._last_callback_error

    @property
    def samplerate(self) -> float:
        return float(self._spec.rate)

    @property
    def blocksize(self) -> int:
        return self._blocksize

    @property
    def channels(self) -> int:
        return self._spec.channels

    @property
    def dtype(self) -> str:
        return self._spec.caller_dtype

    @property
    def samplesize(self) -> int:
        return self._spec.caller_sample_size

    @property
    def device(self) -> Any:
        return self._device_arg

    @property
    def latency(self) -> float:
        return self._latency

    @property
    def cpu_load(self) -> float:
        return 0.0

    @property
    def time(self) -> float:
        t0 = self._t0
        return 0.0 if t0 is None else (time.perf_counter() - t0)

    @property
    def active(self) -> bool:
        if self._session.closed:
            return False
        if self._callback is not None:
            with self._cb_lock:
                return self._cb_active
        return self._session.active

    @property
    def stopped(self) -> bool:
        return not self.active

    @property
    def closed(self) -> bool:
        return self._session.closed

    @property
    def read_available(self) -> int:
        if self._callback is not None or not self._session.active:
            return 0
        _, buf = self._session.current_handles()
        return buf.poll_available()

    def start(self) -> None:
        if self._session.closed:
            raise PortAudioError("Stream is closed")
        if self.active:
            return
        stream, buf = self._session.start()
        self._t0 = time.perf_counter()

        if self._callback is not None:
            with self._cb_lock:
                self._cb_stop_event.clear()
                self._cb_cancel = cspa.Cancellation()
                self._cb_active = True
                worker = threading.Thread(
                    target=self._run_callback_worker,
                    args=(stream, buf, self._cb_stop_event, self._cb_cancel),
                    name="cspa-sd-callback",
                    daemon=True,
                )
                self._cb_thread = worker
            worker.start()

    def _stop_internal(self, *, abort: bool) -> None:
        was_running_pull = self._callback is None and self._session.active
        worker: threading.Thread | None = None
        with self._cb_lock:
            if self._cb_thread is not None:
                self._cb_stop_event.set()
                self._cb_cancel.cancel()
                worker = self._cb_thread
                self._cb_thread = None
        # Cancel any blocked ExactFrameBuffer wait before joining worker:
        try:
            if self._session.active:
                _, buf = self._session.current_handles()
                buf.cancel()
        except RuntimeError:
            pass

        if worker is not None and worker is not threading.current_thread():
            worker.join(timeout=5.0)

        self._session.stop(abort=abort)
        if was_running_pull and self._finished_callback is not None:
            self._finished_callback()

    def stop(self, ignore_errors: bool = True) -> None:
        del ignore_errors
        self._stop_internal(abort=False)

    def abort(self, ignore_errors: bool = True) -> None:
        del ignore_errors
        self._stop_internal(abort=True)

    def close(self, ignore_errors: bool = True) -> None:
        del ignore_errors
        if not self._session.closed:
            self._stop_internal(abort=True)
            self._session.close()

    def __enter__(self) -> Any:
        self.start()
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> bool:
        self.stop()
        self.close()
        return False

    def _pull_frames(self, frames: int, buf: ExactFrameBuffer) -> tuple[Any, int, bool]:
        raise NotImplementedError

    def _block_to_callback_payload(self, blk: cspa.PcmBlock) -> Any:
        raise NotImplementedError

    def read(self, frames: int) -> tuple[Any, bool]:
        if self._callback is not None:
            raise PortAudioError("Cannot call read() on a callback stream")
        if self._session.closed:
            raise PortAudioError("Stream is closed")
        if not self._session.active:
            raise PortAudioError("Stream is stopped")
        req_frames = int(frames)
        if req_frames < 0:
            raise ValueError(f"frames must be >= 0, got {req_frames}")
        _, buf = self._session.current_handles()
        data, _, ovf = self._pull_frames(req_frames, buf)
        return data, ovf

    def _run_callback_worker(
        self,
        stream: cspa.ManagedStream,
        buf: ExactFrameBuffer,
        stop_event: threading.Event,
        cancel_tok: cspa.Cancellation,
    ) -> None:
        cb = self._callback
        assert cb is not None
        rate = float(self._spec.rate)
        t0 = self._t0 if self._t0 is not None else time.perf_counter()
        ovf_tracker = OverflowTracker(stream)
        cum_frames = 0
        stop_mode: cspa.StopMode | None = None

        try:
            if self._blocksize == 0 and self._spec.is_direct_wire_match:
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
                        flags = CallbackFlags(
                            CallbackFlags._INPUT_OVERFLOW if (had_ovf and first_in_batch) else 0
                        )
                        first_in_batch = False
                        t_info = _CallbackTime(
                            inputBufferAdcTime=cum_frames / rate,
                            currentTime=time.perf_counter() - t0,
                            outputBufferDacTime=0.0,
                        )
                        cum_frames += f_cnt
                        payload = self._block_to_callback_payload(blk)
                        try:
                            cb(payload, f_cnt, t_info, flags)
                        except CallbackStop:
                            stop_event.set()
                            stop_mode = cspa.StopMode.DRAIN
                            break
                        except CallbackAbort:
                            stop_event.set()
                            stop_mode = cspa.StopMode.ABORT
                            break
                        except Exception as exc:
                            self._last_callback_error = exc
                            stop_event.set()
                            stop_mode = cspa.StopMode.ABORT
                            break

                    if outcome.reason is cspa.PartialReason.EOF and outcome.frames == 0:
                        break
            else:
                chunk_frames = self._blocksize if self._blocksize > 0 else 480
                while not stop_event.is_set():
                    payload, got, had_ovf = self._pull_frames(chunk_frames, buf)
                    if got == 0:
                        break
                    flags = CallbackFlags(CallbackFlags._INPUT_OVERFLOW if had_ovf else 0)
                    t_info = _CallbackTime(
                        inputBufferAdcTime=cum_frames / rate,
                        currentTime=time.perf_counter() - t0,
                        outputBufferDacTime=0.0,
                    )
                    cum_frames += got
                    try:
                        cb(payload, got, t_info, flags)
                    except CallbackStop:
                        stop_event.set()
                        stop_mode = cspa.StopMode.DRAIN
                        break
                    except CallbackAbort:
                        stop_event.set()
                        stop_mode = cspa.StopMode.ABORT
                        break
                    except Exception as exc:
                        self._last_callback_error = exc
                        stop_event.set()
                        stop_mode = cspa.StopMode.ABORT
                        break
                    if got < chunk_frames:
                        break
        finally:
            if stop_mode is not None:
                try:
                    stream.stop(stop_mode)
                except Exception:
                    pass
            with self._cb_lock:
                self._cb_active = False
            if self._finished_callback is not None:
                try:
                    self._finished_callback()
                except Exception as exc:
                    if self._last_callback_error is None:
                        self._last_callback_error = exc


class InputStream(_BaseInputStream):
    """Drop-in ``sounddevice.InputStream`` delivering 2D ``(frames, channels)`` NumPy arrays."""

    _IS_RAW = False

    def _pull_frames(self, frames: int, buf: ExactFrameBuffer) -> tuple[Any, int, bool]:
        np = require_numpy()
        ch = self._spec.channels
        dt = self._spec.caller_dtype
        if frames == 0:
            return np.empty((0, ch), dtype=dt), 0, False

        if dt in ("float32", "int32", "int16"):
            out = np.empty((frames, ch), dtype=dt)
            got, ovf = buf.read_exact_into(memoryview(out).cast("B"), frames)
            if got < frames:
                out = np.ascontiguousarray(out[:got])
            return out, got, ovf

        # 'int8' / 'uint8': pull I16 directly into scratch array and shift in NumPy:
        s16 = np.empty((frames, ch), dtype=np.int16)
        got, ovf = buf.read_exact_into(memoryview(s16).cast("B"), frames)
        if got < frames:
            s16 = s16[:got]
        if dt == "int8":
            return np.ascontiguousarray((s16 >> 8).astype(np.int8)), got, ovf
        return np.ascontiguousarray(((s16 >> 8) + 128).astype(np.uint8)), got, ovf

    def _block_to_callback_payload(self, blk: cspa.PcmBlock) -> Any:
        return blk.to_numpy(copy=False)


class RawInputStream(_BaseInputStream):
    """Drop-in ``sounddevice.RawInputStream`` delivering 1D byte buffers (zero NumPy dependency)."""

    _IS_RAW = True

    def _pull_frames(self, frames: int, buf: ExactFrameBuffer) -> tuple[memoryview, int, bool]:
        if frames == 0:
            return memoryview(bytearray(0)), 0, False
        dt = self._spec.caller_dtype
        if dt in ("float32", "int32", "int24", "int16"):
            raw = bytearray(frames * self._spec.caller_bytes_per_frame)
            got, ovf = buf.read_exact_into(memoryview(raw), frames)
            return memoryview(raw)[: got * self._spec.caller_bytes_per_frame], got, ovf

        raw_s16, got, ovf = buf.read_exact_bytes(frames)
        conv = convert_s16_bytes_to_i8(raw_s16) if dt == "int8" else convert_s16_bytes_to_u8(raw_s16)
        return memoryview(bytearray(conv)), got, ovf

    def _block_to_callback_payload(self, blk: cspa.PcmBlock) -> memoryview:
        return memoryview(blk).cast("B")


@dataclass
class _RecTask:
    stream: InputStream
    done: threading.Event
    flags: CallbackFlags
    error: BaseException | None = None
    thread: threading.Thread | None = None


_REC_LOCK = threading.Lock()
_LAST_REC: _RecTask | None = None


def rec(
    frames: int | None = None,
    samplerate: float | None = None,
    channels: int | None = None,
    dtype: Any = None,
    out: Any = None,
    mapping: Sequence[int] | None = None,
    blocking: bool = False,
    *,
    target: cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
    device: int | str | cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
    silence_on_idle: bool = True,
    _stream_factory: Callable[[], cspa.ManagedStream] | None = None,
    **kwargs: Any,
) -> Any:
    """Record a fixed number of frames into a 2D ``(frames, channels)`` NumPy array."""
    global _LAST_REC
    np = require_numpy()

    if out is None:
        if frames is None:
            raise TypeError("'frames' must be specified when 'out' is None")
        total_frames = int(frames)
        eff_dtype_raw = _pick_input_setting(default.dtype) if dtype is None else dtype
        out_spec = resolve_adapter_format(
            samplerate=DEFAULT_SAMPLE_RATE if samplerate is None else samplerate,
            channels=(len(mapping) if mapping is not None else (DEFAULT_CHANNELS if channels is None else channels)),
            dtype="float32" if eff_dtype_raw is None else eff_dtype_raw,
            allow_int24=False,
            allow_float64=True,
        )
        out_arr = np.empty((total_frames, out_spec.channels), dtype=out_spec.caller_dtype)
    else:
        out_arr = out
        if out_arr.ndim != 2:
            raise ValueError(f"'out' must be a 2D (frames, channels) array, got shape {out_arr.shape}")
        total_frames = out_arr.shape[0] if frames is None else int(frames)

    if total_frames < 0:
        raise ValueError(f"frames must be >= 0, got {total_frames}")

    out_channels = int(out_arr.shape[1])
    if mapping is not None:
        map_zero = [int(m) - 1 for m in mapping]
        if len(map_zero) != out_channels or any(m < 0 for m in map_zero):
            raise ValueError(f"Invalid 1-based channel mapping {mapping!r} for {out_channels} output channel(s)")
        capture_channels = max(2, max(map_zero) + 1)
    else:
        map_zero = None
        capture_channels = out_channels

    out_dtype_name = str(out_arr.dtype)
    stream_dtype = "float32" if out_dtype_name == "float64" else out_dtype_name

    # Stop any previous active background rec() session first:
    stop()

    stream = InputStream(
        samplerate=samplerate,
        channels=capture_channels,
        dtype=stream_dtype,
        device=device,
        target=target,
        silence_on_idle=silence_on_idle,
        _stream_factory=_stream_factory,
        **kwargs,
    )
    task = _RecTask(stream=stream, done=threading.Event(), flags=CallbackFlags(0))
    with _REC_LOCK:
        _LAST_REC = task

    def _fill() -> None:
        try:
            stream.start()
            try:
                if total_frames == 0:
                    return
                if (
                    map_zero is None
                    and out_dtype_name in ("float32", "int32", "int16")
                    and out_arr.flags.c_contiguous
                    and out_arr.flags.writeable
                ):
                    _, buf = stream._session.current_handles()
                    got, ovf = buf.read_exact_into(
                        memoryview(out_arr[:total_frames]).cast("B"),
                        total_frames,
                    )
                    if got < total_frames:
                        out_arr[got:total_frames] = 0
                    if ovf:
                        task.flags.input_overflow = True
                else:
                    pulled, ovf = stream.read(total_frames)
                    if ovf:
                        task.flags.input_overflow = True
                    if map_zero is not None:
                        pulled = pulled[:, map_zero]
                    got = pulled.shape[0]
                    out_arr[:got] = pulled.astype(out_arr.dtype, copy=False)
                    if got < total_frames:
                        out_arr[got:total_frames] = 0
            finally:
                stream.stop()
                stream.close()
        except BaseException as exc:
            task.error = exc
        finally:
            task.done.set()

    if blocking:
        _fill()
        if task.error is not None:
            raise task.error
        return out_arr

    worker = threading.Thread(target=_fill, name="cspa-sd-rec", daemon=True)
    task.thread = worker
    worker.start()
    return out_arr


def wait(ignore_errors: bool = True) -> CallbackFlags | None:
    """Wait for the most recent non-blocking ``rec()`` operation to complete."""
    with _REC_LOCK:
        task = _LAST_REC
    if task is None:
        return None
    task.done.wait()
    if task.thread is not None and task.thread is not threading.current_thread():
        task.thread.join(timeout=5.0)
    if task.error is not None and not ignore_errors:
        raise task.error
    return task.flags


def stop(ignore_errors: bool = True) -> None:
    """Stop any in-progress ``rec()`` background stream."""
    del ignore_errors
    with _REC_LOCK:
        task = _LAST_REC
    if task is not None and not task.done.is_set():
        task.stream.abort()
        task.stream.close()
        if task.thread is not None and task.thread is not threading.current_thread():
            task.thread.join(timeout=5.0)


def get_status() -> CallbackFlags:
    """Return ``CallbackFlags`` from the most recent ``rec()`` call."""
    with _REC_LOCK:
        task = _LAST_REC
    if task is None:
        raise PortAudioError("No rec() stream has been started")
    return task.flags


def get_stream() -> InputStream:
    """Return the ``InputStream`` instance from the most recent ``rec()`` call."""
    with _REC_LOCK:
        task = _LAST_REC
    if task is None:
        raise PortAudioError("No rec() stream has been started")
    return task.stream
