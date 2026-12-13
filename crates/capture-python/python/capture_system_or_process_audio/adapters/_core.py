"""Shared pure-Python core utilities for drop-in audio ecosystem adapters.

Provides exact-frame reblocking over ``ManagedStream.read_into``, non-blocking
readiness prefetching for ``get_read_available`` / ``read_available`` / ``flush``,
constant-stride ``OutputConverter`` resolution across ``Follow`` device switches,
monotonic overflow tracking, deterministic legacy device-index lookup, and
fail-fast deferred stream session management.
"""

from __future__ import annotations

import struct
import threading
import time
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any

import capture_system_or_process_audio as cspa

if TYPE_CHECKING:
    from types import ModuleType

DEFAULT_SAMPLE_RATE: int = 48_000
DEFAULT_CHANNELS: int = 2
DEFAULT_IDLE_GRACE_NS: int = 30_000_000
DEFAULT_READ_TIMEOUT_MS: int = 200
DEFAULT_MAX_PREFETCH_FRAMES: int = 16_384

_OVERFLOW_FAILURES = (
    cspa.FailureKind.QUEUE_OVERFLOW,
    cspa.FailureKind.POOL_EXHAUSTION,
)


def require_numpy() -> ModuleType:
    """Import and return ``numpy`` lazily, raising an actionable ``ImportError`` if absent."""
    try:
        import numpy as np
    except ImportError as exc:
        raise ImportError(
            "NumPy is required for array-returning audio adapter methods. "
            'Install it via: pip install "capture-system-or-process-audio[numpy]"'
        ) from exc
    return np


@dataclass(frozen=True, slots=True)
class AdapterFormatSpec:
    """Resolved adapter format mapping between caller representation and ``OutputConverter``."""

    rate: int
    channels: int
    caller_dtype: str
    caller_sample_size: int
    cspa_sample_type: cspa.SampleType
    cspa_sample_size: int
    dither: cspa.DitherMode
    clamp_f32: bool
    output_converter: cspa.OutputConverter

    @property
    def caller_bytes_per_frame(self) -> int:
        return self.channels * self.caller_sample_size

    @property
    def cspa_bytes_per_frame(self) -> int:
        return self.channels * self.cspa_sample_size

    @property
    def is_direct_wire_match(self) -> bool:
        return self.caller_dtype in ("float32", "int32", "int24", "int16")


_DTYPE_ALIASES: dict[str, tuple[str, int, cspa.SampleType, int]] = {
    "float32": ("float32", 4, cspa.SampleType.F32, 4),
    "f32": ("float32", 4, cspa.SampleType.F32, 4),
    "<f4": ("float32", 4, cspa.SampleType.F32, 4),
    "=f4": ("float32", 4, cspa.SampleType.F32, 4),
    "float64": ("float64", 8, cspa.SampleType.F32, 4),
    "f64": ("float64", 8, cspa.SampleType.F32, 4),
    "<f8": ("float64", 8, cspa.SampleType.F32, 4),
    "=f8": ("float64", 8, cspa.SampleType.F32, 4),
    "int32": ("int32", 4, cspa.SampleType.I32, 4),
    "i32": ("int32", 4, cspa.SampleType.I32, 4),
    "<i4": ("int32", 4, cspa.SampleType.I32, 4),
    "=i4": ("int32", 4, cspa.SampleType.I32, 4),
    "int24": ("int24", 3, cspa.SampleType.I24, 3),
    "i24": ("int24", 3, cspa.SampleType.I24, 3),
    "int16": ("int16", 2, cspa.SampleType.I16, 2),
    "i16": ("int16", 2, cspa.SampleType.I16, 2),
    "<i2": ("int16", 2, cspa.SampleType.I16, 2),
    "=i2": ("int16", 2, cspa.SampleType.I16, 2),
    "int8": ("int8", 1, cspa.SampleType.I16, 2),
    "i8": ("int8", 1, cspa.SampleType.I16, 2),
    "|i1": ("int8", 1, cspa.SampleType.I16, 2),
    "b": ("int8", 1, cspa.SampleType.I16, 2),
    "uint8": ("uint8", 1, cspa.SampleType.I16, 2),
    "u8": ("uint8", 1, cspa.SampleType.I16, 2),
    "|u1": ("uint8", 1, cspa.SampleType.I16, 2),
    "B": ("uint8", 1, cspa.SampleType.I16, 2),
}


def normalize_dtype_name(dtype: Any, *, allow_int24: bool = True, allow_float64: bool = False) -> str:
    """Normalize a string or NumPy dtype object to canonical adapter dtype string."""
    if dtype is None:
        key = "float32"
    elif isinstance(dtype, str):
        key = dtype.strip()
    elif hasattr(dtype, "name") and isinstance(dtype.name, str):
        key = dtype.name
    elif dtype is float:
        key = "float64" if allow_float64 else "float32"
    else:
        raise TypeError(f"Unsupported dtype specification: {dtype!r}")

    entry = _DTYPE_ALIASES.get(key) or _DTYPE_ALIASES.get(key.lower())
    if entry is None:
        raise ValueError(f"Unsupported sample dtype: {dtype!r}")
    canon = entry[0]
    if canon == "int24" and not allow_int24:
        raise ValueError("dtype 'int24' is only supported in byte-buffer streams (use 'int32' or 'float32')")
    if canon == "float64" and not allow_float64:
        raise ValueError("dtype 'float64' is not supported on this stream type (use 'float32')")
    return canon


def resolve_adapter_format(
    *,
    samplerate: float | int | None = None,
    channels: int | None = None,
    dtype: Any = "float32",
    allow_int24: bool = True,
    allow_float64: bool = False,
    dither_off: bool | None = None,
    clip_off: bool | None = None,
) -> AdapterFormatSpec:
    """Build a constant-stride ``AdapterFormatSpec`` and validated ``OutputConverter``."""
    rate = DEFAULT_SAMPLE_RATE if samplerate is None else int(round(float(samplerate)))
    if rate <= 0:
        raise ValueError(f"samplerate must be positive, got {samplerate!r}")
    ch = DEFAULT_CHANNELS if channels is None else int(channels)
    if ch <= 0:
        raise ValueError(f"channels must be >= 1, got {channels!r}")

    canon = normalize_dtype_name(dtype, allow_int24=allow_int24, allow_float64=allow_float64)
    _, caller_sz, cspa_st, cspa_sz = _DTYPE_ALIASES[canon]
    if cspa_st == cspa.SampleType.F32 or dither_off:
        dither = cspa.DitherMode.NONE
    else:
        dither = cspa.DitherMode.TPDF

    clamp_f32 = False if clip_off is None else (not bool(clip_off))
    converter = cspa.OutputConverter(
        rate=rate,
        channels=ch,
        sample_format=cspa_st,
        byte_order=cspa.ByteOrder.LITTLE,
        dither=dither,
    )
    return AdapterFormatSpec(
        rate=rate,
        channels=ch,
        caller_dtype=canon,
        caller_sample_size=caller_sz,
        cspa_sample_type=cspa_st,
        cspa_sample_size=cspa_sz,
        dither=dither,
        clamp_f32=clamp_f32,
        output_converter=converter,
    )


def convert_s16_bytes_to_i8(raw_s16: bytes | bytearray | memoryview) -> bytes:
    """Convert little-endian signed 16-bit PCM bytes to signed 8-bit PCM bytes (``s16 >> 8``)."""
    mv = memoryview(raw_s16).cast("B")
    if len(mv) % 2 != 0:
        raise ValueError("s16 byte buffer length must be even")
    # In little-endian signed 16-bit two's complement, `sample >> 8` equals the high byte!
    return bytes(mv[1::2])


def convert_s16_bytes_to_u8(raw_s16: bytes | bytearray | memoryview) -> bytes:
    """Convert little-endian signed 16-bit PCM bytes to WAV unsigned 8-bit PCM (midpoint ``128``)."""
    mv = memoryview(raw_s16).cast("B")
    if len(mv) % 2 != 0:
        raise ValueError("s16 byte buffer length must be even")
    n = len(mv) // 2
    out = bytearray(n)
    for idx in range(n):
        # Flip the sign bit of the signed high byte: [-128..127] -> [0..255] with 0 -> 128
        out[idx] = mv[idx * 2 + 1] ^ 0x80
    return bytes(out)


class OverflowTracker:
    """Tracks stream queue/pool overflows and monotonic per-input dropped-frame counters."""

    def __init__(self, stream: cspa.ManagedStream) -> None:
        self._stream = stream
        self._is_software_mix = bool(getattr(stream, "is_software_mix", True))
        self._last_dropped = self._query_dropped_total()

    def _query_dropped_total(self) -> int:
        if not self._is_software_mix:
            return 0
        try:
            return sum(h.dropped_frames for h in self._stream.input_handles())
        except Exception:
            return 0

    def observe_outcome(self, outcome: cspa.ReadOutcome) -> bool:
        overflowed = outcome.failure in _OVERFLOW_FAILURES
        now_dropped = self._query_dropped_total()
        if now_dropped > self._last_dropped:
            overflowed = True
            self._last_dropped = now_dropped
        return overflowed

    def check_dropped_delta(self) -> bool:
        now_dropped = self._query_dropped_total()
        if now_dropped > self._last_dropped:
            self._last_dropped = now_dropped
            return True
        return False


class ExactFrameBuffer:
    """Thread-safe exact-frame pull & non-blocking readiness buffer over ``ManagedStream``.

    Standard blocking ``read_exact_into`` writes directly into the caller's sliced
    ``memoryview`` with zero intermediate Python PCM copies whenever the prefetch
    ring is empty. Non-blocking ``poll_available()`` and ``flush_available_bytes()``
    execute a ``timeout_ms=0`` poll into a bounded byte buffer so callers polling
    ``get_read_available()`` or ``read_available`` advance ``IdleOutputClock``
    without livelocking on silent loopback endpoints.
    """

    def __init__(
        self,
        stream: cspa.ManagedStream,
        bytes_per_frame: int,
        sample_rate: int,
        *,
        max_prefetch_frames: int = DEFAULT_MAX_PREFETCH_FRAMES,
    ) -> None:
        if bytes_per_frame <= 0:
            raise ValueError(f"bytes_per_frame must be >= 1, got {bytes_per_frame}")
        if sample_rate <= 0:
            raise ValueError(f"sample_rate must be >= 1, got {sample_rate}")
        self._stream = stream
        self._bpf = int(bytes_per_frame)
        self._rate = int(sample_rate)
        self._max_prefetch_bytes = max(1, int(max_prefetch_frames)) * self._bpf
        self._lock = threading.Lock()
        self._cancel = cspa.Cancellation()
        self._overflow = OverflowTracker(stream)
        self._prefetch = bytearray()
        self._prefetch_overflow = False
        self._poll_scratch = bytearray(min(4096 * self._bpf, self._max_prefetch_bytes))
        self._delivered_frames = 0
        self._t0 = time.perf_counter()
        self._closed = False

    @property
    def bytes_per_frame(self) -> int:
        return self._bpf

    @property
    def sample_rate(self) -> int:
        return self._rate

    @property
    def delivered_frames(self) -> int:
        with self._lock:
            return self._delivered_frames

    def stream_time_seconds(self) -> float:
        return time.perf_counter() - self._t0

    def adc_time_seconds(self) -> float:
        with self._lock:
            return self._delivered_frames / self._rate

    def cancel(self) -> None:
        self._cancel.cancel()

    def reset_cancel(self) -> None:
        with self._lock:
            if not self._closed:
                self._cancel = cspa.Cancellation()

    def mark_closed(self) -> None:
        with self._lock:
            self._closed = True
        self._cancel.cancel()

    def _check_fatal_outcome(self, outcome: cspa.ReadOutcome) -> None:
        if outcome.reason is cspa.PartialReason.FAILURE and outcome.failure not in _OVERFLOW_FAILURES:
            raise OSError(-9999, f"Capture stream failure: {outcome.failure}")

    def _poll_nonblocking_locked(self, max_frames: int) -> tuple[int, bool]:
        room_bytes = self._max_prefetch_bytes - len(self._prefetch)
        room_frames = room_bytes // self._bpf
        req_frames = min(max(0, max_frames), room_frames)
        if req_frames <= 0 or self._closed:
            return len(self._prefetch) // self._bpf, self._prefetch_overflow

        need_bytes = req_frames * self._bpf
        if len(self._poll_scratch) < need_bytes:
            self._poll_scratch = bytearray(need_bytes)
        mv = memoryview(self._poll_scratch)[:need_bytes]
        outcome = self._stream.read_into(mv, frames=req_frames, timeout_ms=0, cancel=self._cancel)
        if self._overflow.observe_outcome(outcome):
            self._prefetch_overflow = True
        self._check_fatal_outcome(outcome)
        got_bytes = outcome.frames * self._bpf
        if got_bytes > 0:
            self._prefetch.extend(mv[:got_bytes])
        return len(self._prefetch) // self._bpf, self._prefetch_overflow

    def poll_available(self, max_poll_frames: int = 1024) -> int:
        """Non-blocking readiness query returning frames immediately readable without waiting."""
        with self._lock:
            avail, _ = self._poll_nonblocking_locked(max_poll_frames)
            return avail

    def flush_available_bytes(self, max_poll_frames: int = 4096) -> tuple[bytes, int, bool]:
        """Drain all prefetched + immediately available frames without blocking."""
        with self._lock:
            remaining_budget = max(0, int(max_poll_frames))
            while remaining_budget > 0 and not self._closed:
                before = len(self._prefetch)
                self._poll_nonblocking_locked(remaining_budget)
                added_frames = (len(self._prefetch) - before) // self._bpf
                if added_frames == 0:
                    break
                remaining_budget -= added_frames
            avail_frames = len(self._prefetch) // self._bpf
            take_bytes = avail_frames * self._bpf
            raw = bytes(self._prefetch[:take_bytes])
            del self._prefetch[:take_bytes]
            ovf = self._prefetch_overflow or self._overflow.check_dropped_delta()
            self._prefetch_overflow = False
            self._delivered_frames += avail_frames
            return raw, avail_frames, ovf

    def read_available_chunk_bytes(
        self,
        preferred_frames: int = 480,
        *,
        timeout_ms: int = DEFAULT_READ_TIMEOUT_MS,
    ) -> tuple[bytes, int, bool]:
        """Read ``_prefetch`` plus one native quantum without waiting to fill a multi-packet window."""
        req_frames = max(1, int(preferred_frames))
        with self._lock:
            parts: list[bytes] = []
            total_frames = 0
            overflowed = self._prefetch_overflow
            self._prefetch_overflow = False

            if self._prefetch:
                pf_frames = len(self._prefetch) // self._bpf
                pf_bytes = pf_frames * self._bpf
                if pf_bytes > 0:
                    parts.append(bytes(self._prefetch[:pf_bytes]))
                    del self._prefetch[:pf_bytes]
                    total_frames += pf_frames

            if not self._closed:
                need_bytes = req_frames * self._bpf
                if len(self._poll_scratch) < need_bytes:
                    self._poll_scratch = bytearray(need_bytes)
                mv = memoryview(self._poll_scratch)[:need_bytes]
                while not self._closed:
                    outcome = self._stream.read_into(
                        mv,
                        frames=req_frames,
                        timeout_ms=timeout_ms,
                        cancel=self._cancel,
                    )
                    if self._overflow.observe_outcome(outcome):
                        overflowed = True
                    self._check_fatal_outcome(outcome)
                    if outcome.frames > 0:
                        parts.append(bytes(mv[: outcome.frames * self._bpf]))
                        total_frames += outcome.frames
                        break
                    if outcome.reason in (cspa.PartialReason.EOF, cspa.PartialReason.CANCELLED):
                        break
                    if total_frames > 0 and outcome.reason in (
                        cspa.PartialReason.TIMEOUT,
                        cspa.PartialReason.WOULD_BLOCK,
                    ):
                        break

            self._delivered_frames += total_frames
            return b"".join(parts), total_frames, overflowed

    def read_exact_into(
        self,
        destination: bytearray | memoryview | Any,
        frames: int,
        *,
        timeout_ms: int = DEFAULT_READ_TIMEOUT_MS,
    ) -> tuple[int, bool]:
        """Fill ``frames`` exact frames into writable ``destination`` across boundaries/timeouts.

        Returns ``(frames_read, overflowed)``. Short ``frames_read < frames`` occurs only
        on terminal ``EOF``, ``cancel()``, or ``mark_closed()``.
        """
        req_frames = int(frames)
        if req_frames < 0:
            raise ValueError(f"frames must be >= 0, got {req_frames}")
        if req_frames == 0:
            return 0, False

        mv = memoryview(destination).cast("B")
        target_bytes = req_frames * self._bpf
        if len(mv) < target_bytes:
            raise ValueError(
                f"destination buffer too small: need {target_bytes} bytes for {req_frames} frames, got {len(mv)}"
            )

        filled_frames = 0
        with self._lock:
            overflowed = self._prefetch_overflow
            self._prefetch_overflow = False

            if self._prefetch:
                pf_avail_frames = len(self._prefetch) // self._bpf
                take_frames = min(req_frames, pf_avail_frames)
                if take_frames > 0:
                    take_bytes = take_frames * self._bpf
                    mv[:take_bytes] = self._prefetch[:take_bytes]
                    del self._prefetch[:take_bytes]
                    filled_frames += take_frames

            did_read_stream = False
            while filled_frames < req_frames and not self._closed:
                did_read_stream = True
                offset = filled_frames * self._bpf
                rem_frames = req_frames - filled_frames
                dst_view = mv if (offset == 0 and len(mv) == target_bytes) else mv[offset:target_bytes]
                outcome = self._stream.read_into(
                    dst_view,
                    frames=rem_frames,
                    timeout_ms=timeout_ms,
                    cancel=self._cancel,
                )
                if self._overflow.observe_outcome(outcome):
                    overflowed = True
                self._check_fatal_outcome(outcome)
                filled_frames += outcome.frames

                if outcome.reason is cspa.PartialReason.CANCELLED:
                    break
                if outcome.reason is cspa.PartialReason.EOF and outcome.frames == 0:
                    break

            if not did_read_stream and self._overflow.check_dropped_delta():
                overflowed = True
            self._delivered_frames += filled_frames
            return filled_frames, overflowed

    def read_exact_bytes(
        self,
        frames: int,
        *,
        timeout_ms: int = DEFAULT_READ_TIMEOUT_MS,
    ) -> tuple[bytes, int, bool]:
        """Allocate a ``bytearray`` once, fill up to ``frames`` via ``read_exact_into``, and return ``bytes``."""
        req_frames = int(frames)
        if req_frames < 0:
            raise ValueError(f"frames must be >= 0, got {req_frames}")
        if req_frames == 0:
            return b"", 0, False
        buf = bytearray(req_frames * self._bpf)
        got, ovf = self.read_exact_into(memoryview(buf), req_frames, timeout_ms=timeout_ms)
        if got == req_frames:
            return bytes(buf), got, ovf
        return bytes(buf[: got * self._bpf]), got, ovf


@dataclass(frozen=True, slots=True)
class DeviceEntry:
    """Deterministic indexed representation of a discovered input or loopback output endpoint."""

    index: int
    target: cspa.CaptureTarget
    name: str
    device_id: str
    is_input: bool
    is_output: bool
    is_loopback: bool
    is_default: bool
    default_sample_rate: float = 48_000.0
    max_input_channels: int = 2
    max_output_channels: int = 0


class DeviceIndexTable:
    """Maps legacy numeric indices and name substrings onto ``CaptureTarget`` endpoints.

    Indices ``0 .. len(input_devices) - 1`` represent physical/virtual input microphones;
    indices ``len(input_devices) .. len(input_devices) + len(output_devices) - 1`` represent
    loopback output endpoints (``is_loopback=True``).
    """

    def __init__(self, catalog: cspa.TargetCatalog) -> None:
        entries: list[DeviceEntry] = []
        default_in_id = catalog.default_input_device_id
        default_out_id = catalog.default_output_device_id

        for t in catalog.input_devices:
            dev_id = t.device_id or t.id
            nm = t.name or dev_id
            entries.append(
                DeviceEntry(
                    index=len(entries),
                    target=t,
                    name=nm,
                    device_id=dev_id,
                    is_input=True,
                    is_output=False,
                    is_loopback=False,
                    is_default=(default_in_id is not None and dev_id == default_in_id),
                    max_input_channels=2,
                    max_output_channels=0,
                )
            )

        for t in catalog.output_devices:
            dev_id = t.device_id or t.id
            base_nm = t.name or dev_id
            loop_nm = base_nm if "[Loopback]" in base_nm else f"{base_nm} [Loopback]"
            entries.append(
                DeviceEntry(
                    index=len(entries),
                    target=t,
                    name=loop_nm,
                    device_id=dev_id,
                    is_input=True,
                    is_output=False,
                    is_loopback=True,
                    is_default=(default_out_id is not None and dev_id == default_out_id),
                    max_input_channels=2,
                    max_output_channels=0,
                )
            )

        self._entries = tuple(entries)

    @classmethod
    def from_system(
        cls,
        *,
        backends: cspa.Backends | None = None,
        include_inputs: bool = True,
        include_outputs: bool = True,
    ) -> DeviceIndexTable:
        query = cspa.DiscoveryQuery(
            backends=backends,
            include_applications=False,
            include_processes=False,
            include_output_devices=include_outputs,
            include_inputs=include_inputs,
        )
        catalog = cspa.discover_query(query)
        return cls(catalog)

    @classmethod
    def from_service(
        cls,
        service: cspa.DiscoveryService,
        *,
        backends: cspa.Backends | None = None,
        include_inputs: bool = True,
        include_outputs: bool = True,
    ) -> DeviceIndexTable:
        query = cspa.DiscoveryQuery(
            backends=backends,
            include_applications=False,
            include_processes=False,
            include_output_devices=include_outputs,
            include_inputs=include_inputs,
            os=service.os,
        )
        catalog = service.discover_query(query)
        return cls(catalog)

    @property
    def entries(self) -> tuple[DeviceEntry, ...]:
        return self._entries

    def __len__(self) -> int:
        return len(self._entries)

    def get_by_index(self, index: int, *, include_loopback: bool = True) -> DeviceEntry:
        idx = int(index)
        if idx < 0 or idx >= len(self._entries):
            raise ValueError(f"Invalid audio device index {idx} (valid range: 0..{len(self._entries) - 1})")
        entry = self._entries[idx]
        if entry.is_loopback and not include_loopback:
            raise ValueError(f"Device index {idx} ('{entry.name}') is a loopback endpoint, but include_loopback=False")
        return entry

    def find_by_query(self, query: str, *, include_loopback: bool = True) -> DeviceEntry:
        q = query.strip()
        if not q:
            raise ValueError("Device query string must not be empty")
        q_low = q.lower()
        candidates = [e for e in self._entries if include_loopback or not e.is_loopback]
        # 1. Exact device_id or exact display name match:
        for entry in candidates:
            if entry.device_id == q or entry.name.lower() == q_low:
                return entry
            if entry.is_loopback and entry.name.removesuffix(" [Loopback]").lower() == q_low:
                return entry
        # 2. Case-insensitive substring match:
        for entry in candidates:
            if q_low in entry.name.lower() or q_low in entry.device_id.lower():
                return entry
        raise ValueError(f"No matching audio device found for {query!r} (include_loopback={include_loopback})")

    def default_input_entry(self) -> DeviceEntry | None:
        inputs = [e for e in self._entries if not e.is_loopback]
        for e in inputs:
            if e.is_default:
                return e
        return inputs[0] if inputs else None

    def default_loopback_entry(self) -> DeviceEntry | None:
        loops = [e for e in self._entries if e.is_loopback]
        for e in loops:
            if e.is_default:
                return e
        return loops[0] if loops else None


def _coerce_target_sequence(value: Any) -> list[cspa.CaptureTarget] | None:
    if isinstance(value, cspa.CaptureTarget):
        return [value]
    if isinstance(value, Sequence) and not isinstance(value, (str, bytes, bytearray)):
        items = list(value)
        if items and all(isinstance(x, cspa.CaptureTarget) for x in items):
            return items
    return None


def resolve_targets(
    *,
    target: cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
    device: int | str | cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
    default_loopback: bool = False,
    include_loopback: bool = True,
    table: DeviceIndexTable | None = None,
    backends: cspa.Backends | None = None,
) -> list[cspa.CaptureTarget]:
    """Resolve ``target=`` or legacy ``device=`` into an explicit ``list[CaptureTarget]``.

    Never silently substitutes system loopback when a process, application, or device
    lookup fails.
    """
    if target is not None and device is not None:
        raise ValueError("Pass either 'target' or 'device', not both")

    if target is not None:
        coerced = _coerce_target_sequence(target)
        if coerced is None:
            raise TypeError(
                f"'target' must be a CaptureTarget or non-empty sequence of CaptureTarget, got {type(target).__name__}"
            )
        return coerced

    if device is None or (isinstance(device, int) and not isinstance(device, bool) and device == -1):
        return [cspa.default_output() if default_loopback else cspa.microphone()]

    coerced_dev = _coerce_target_sequence(device)
    if coerced_dev is not None:
        return coerced_dev

    if isinstance(device, bool):
        raise TypeError("Boolean is not a valid audio device specifier")

    resolved_table = table if table is not None else DeviceIndexTable.from_system(backends=backends)
    if isinstance(device, int):
        return [resolved_table.get_by_index(device, include_loopback=include_loopback).target]
    if isinstance(device, str):
        return [resolved_table.find_by_query(device, include_loopback=include_loopback).target]

    raise TypeError(f"Unsupported device specifier: {device!r}")


class DeferredSession:
    """Lifecycle helper supporting fail-fast ``inspect()`` at ``__init__`` and deferred ``start()``.

    Allows ``start() -> stop() -> start() -> close()`` cycles while ensuring
    resources are cleaned up deterministically on ``close()`` or context exit.
    """

    def __init__(
        self,
        targets: Sequence[cspa.CaptureTarget],
        format_spec: AdapterFormatSpec,
        *,
        silence_on_idle: bool = True,
        idle_grace_ns: int = DEFAULT_IDLE_GRACE_NS,
        combine_mode: cspa.CombineMode | str = cspa.CombineMode.AUTO,
        tree_strategy: cspa.ProcessTreeRange | cspa.ProcessTreeStrategy | str | None = None,
        backends: cspa.Backends | None = None,
        on_input_failure: cspa.OnInputFailure | str = cspa.OnInputFailure.DEGRADE,
        allow_reroute: bool = False,
        overflow: cspa.Overflow | str = cspa.Overflow.DROP_OLDEST,
        cleanup_timeout_ms: int = 2000,
        request_permissions: bool | None = None,
        permission_policy: cspa.PermissionPolicy | str | None = None,
        stream_factory: Callable[[], cspa.ManagedStream] | None = None,
    ) -> None:
        self._format_spec = format_spec
        self._overflow = overflow
        self._cleanup_timeout_ms = int(cleanup_timeout_ms)
        self._stream_factory = stream_factory
        self._lock = threading.Lock()
        self._managed: cspa.ManagedStream | None = None
        self._buffer: ExactFrameBuffer | None = None
        self._closed = False

        mixer_cfg = cspa.MixerConfig(
            clamp_f32=format_spec.clamp_f32,
            silence_on_idle=bool(silence_on_idle),
            idle_grace_ns=int(idle_grace_ns),
            on_input_failure=on_input_failure,
        )
        budgets = cspa.AggregateManagerBudgets(cleanup_timeout_ms=self._cleanup_timeout_ms)

        if stream_factory is None:
            self._request: cspa.CaptureRequest | None = cspa.request(
                list(targets),
                combine_mode=combine_mode,
                tree_strategy=tree_strategy,
                backends=backends,
                output_converter=format_spec.output_converter,
                on_format_change=cspa.OnFormatChange.ADAPT,
                on_input_failure=on_input_failure,
                silence_on_idle=bool(silence_on_idle),
                mixer_config=mixer_cfg,
                allow_reroute=allow_reroute,
                budgets=budgets,
                permission_policy=permission_policy,
                request_permissions=request_permissions,
            )
            # Fail fast on invalid target scopes, reversed strategy ranges, or unsupported channels:
            self._plan: cspa.CapturePlanReport | None = self._request.inspect()
        else:
            self._request = None
            self._plan = None

    @property
    def format_spec(self) -> AdapterFormatSpec:
        return self._format_spec

    @property
    def request(self) -> cspa.CaptureRequest | None:
        return self._request

    @property
    def plan(self) -> cspa.CapturePlanReport | None:
        return self._plan

    @property
    def active(self) -> bool:
        with self._lock:
            return self._managed is not None and not self._closed

    @property
    def stopped(self) -> bool:
        with self._lock:
            return self._managed is None or self._closed

    @property
    def closed(self) -> bool:
        with self._lock:
            return self._closed

    def current_handles(self) -> tuple[cspa.ManagedStream, ExactFrameBuffer]:
        with self._lock:
            if self._closed:
                raise RuntimeError("Stream is closed")
            if self._managed is None or self._buffer is None:
                raise RuntimeError("Stream is not started")
            return self._managed, self._buffer

    def start(self) -> tuple[cspa.ManagedStream, ExactFrameBuffer]:
        with self._lock:
            if self._closed:
                raise RuntimeError("Cannot start a closed stream")
            if self._managed is not None and self._buffer is not None:
                return self._managed, self._buffer
            if self._stream_factory is not None:
                stream = self._stream_factory()
            else:
                assert self._request is not None
                stream = self._request.open(overflow=self._overflow)
            buf = ExactFrameBuffer(
                stream,
                bytes_per_frame=self._format_spec.cspa_bytes_per_frame,
                sample_rate=self._format_spec.rate,
            )
            self._managed = stream
            self._buffer = buf
            return stream, buf

    def stop(self, *, abort: bool = True) -> None:
        with self._lock:
            stream = self._managed
            buf = self._buffer
            self._managed = None
            self._buffer = None
        if buf is not None:
            buf.mark_closed()
        if stream is not None:
            mode = cspa.StopMode.ABORT if abort else cspa.StopMode.DRAIN
            stream.stop(mode)
            stream.wait_cleanup()

    def close(self) -> None:
        with self._lock:
            self._closed = True
            stream = self._managed
            buf = self._buffer
            self._managed = None
            self._buffer = None
        if buf is not None:
            buf.mark_closed()
        if stream is not None:
            stream.stop(cspa.StopMode.ABORT)
            stream.wait_cleanup()
