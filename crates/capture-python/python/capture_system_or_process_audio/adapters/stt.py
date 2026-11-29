"""Speech-to-text, VAD, ``PvRecorder``, & ``PyAV`` stream helpers for ``capture_system_or_process_audio``.

Provides:
- ``WhisperStream`` / ``iter_whisper_chunks`` / ``aiter_whisper_chunks``: strict 1D ``(samples,)``
  ``float32`` sliding or tumbling windows at ``16 kHz`` mono for ``faster-whisper`` & ``openai-whisper``.
- ``VadStream``: exact fixed-frame 1D ``16 kHz`` mono chunks (``512`` frames for Silero VAD,
  ``160``/``320``/``480`` frames for WebRTC VAD).
- ``PvRecorder``: zero-NumPy Picovoice ``pvrecorder`` drop-in returning ``list[int]`` at ``16 kHz`` mono ``int16``.
- ``to_pyav_frame`` / ``reshape_for_pyav``: packed ``(1, frames * channels)`` & planar ``(channels, frames)``
  shaping and ``av.AudioFrame`` construction for ``PyAV`` / ``aiortc``.
"""

from __future__ import annotations

import asyncio
import struct
import sys
from collections.abc import AsyncIterator, Callable, Iterator, Sequence
from fractions import Fraction
from typing import Any

import capture_system_or_process_audio as cspa

from ._core import (
    DEFAULT_IDLE_GRACE_NS,
    DeferredSession,
    DeviceIndexTable,
    require_numpy,
    resolve_adapter_format,
    resolve_targets,
)

__all__ = [
    "PvRecorder",
    "VadStream",
    "WhisperStream",
    "aiter_whisper_chunks",
    "iter_whisper_chunks",
    "reshape_for_pyav",
    "to_pyav_frame",
]


class WhisperStream:
    """1D ``(samples,)`` ``float32`` window stream (``16 kHz`` mono default) for Whisper / STT.

    Supports both synchronous (``with WhisperStream(...) as ws: for chunk in ws:``) and
    ``asyncio`` (``async with WhisperStream(...) as ws: async for chunk in ws:``) consumption,
    including overlapping sliding windows via ``step_seconds < window_seconds``.
    """

    def __init__(
        self,
        target: cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
        *,
        window_seconds: float = 5.0,
        step_seconds: float | None = None,
        sample_rate: int = 16_000,
        device: int | str | None = None,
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
        np = require_numpy()
        rate = int(sample_rate)
        if rate <= 0:
            raise ValueError(f"sample_rate must be positive, got {sample_rate!r}")
        if float(window_seconds) <= 0.0:
            raise ValueError(f"window_seconds must be > 0, got {window_seconds!r}")
        win_frames = max(1, int(round(float(window_seconds) * rate)))

        if step_seconds is None:
            stp_frames = win_frames
        else:
            if float(step_seconds) <= 0.0:
                raise ValueError(f"step_seconds must be > 0, got {step_seconds!r}")
            stp_frames = max(1, int(round(float(step_seconds) * rate)))
            if stp_frames > win_frames:
                raise ValueError(
                    f"step_seconds ({step_seconds}) must not exceed window_seconds ({window_seconds})"
                )

        spec = resolve_adapter_format(
            samplerate=rate,
            channels=1,
            dtype="float32",
            allow_int24=False,
            allow_float64=False,
        )
        if _stream_factory is not None:
            resolved_targets = [cspa.default_output()]
        else:
            resolved_targets = resolve_targets(
                target=target,
                device=device,
                default_loopback=True,
                include_loopback=True,
                table=_device_table,
                backends=backends,
            )

        self._session = DeferredSession(
            resolved_targets,
            spec,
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
        self._sample_rate = rate
        self._window_frames = win_frames
        self._step_frames = stp_frames
        self._ring = np.empty(win_frames, dtype=np.float32)
        self._primed = False
        self._eof = False

    @property
    def sample_rate(self) -> int:
        return self._sample_rate

    @property
    def window_frames(self) -> int:
        return self._window_frames

    @property
    def step_frames(self) -> int:
        return self._step_frames

    def start(self) -> None:
        self._primed = False
        self._eof = False
        self._session.start()

    def stop(self) -> None:
        self._session.stop(abort=True)

    def close(self) -> None:
        self._session.close()

    def read_window(self) -> Any | None:
        """Read the next 1D ``(samples,)`` ``float32`` window, or ``None`` at ``EOF``."""
        if self._eof:
            return None
        _, buf = self._session.current_handles()

        if not self._primed or self._step_frames == self._window_frames:
            got, _ = buf.read_exact_into(memoryview(self._ring).cast("B"), self._window_frames)
            if got == 0:
                self._eof = True
                return None
            self._primed = True
            if got < self._window_frames:
                self._eof = True
                return self._ring[:got].copy()
            return self._ring.copy()

        keep = self._window_frames - self._step_frames
        self._ring[:keep] = self._ring[self._step_frames :]
        tail_view = memoryview(self._ring[keep:]).cast("B")
        got, _ = buf.read_exact_into(tail_view, self._step_frames)
        if got == 0:
            self._eof = True
            return None
        if got < self._step_frames:
            self._eof = True
            return self._ring[: keep + got].copy()
        return self._ring.copy()

    async def read_window_async(self) -> Any | None:
        return await asyncio.to_thread(self.read_window)

    def __enter__(self) -> WhisperStream:
        self.start()
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> bool:
        self.close()
        return False

    async def __aenter__(self) -> WhisperStream:
        await asyncio.to_thread(self.start)
        return self

    async def __aexit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> bool:
        await asyncio.to_thread(self.close)
        return False

    def __iter__(self) -> WhisperStream:
        return self

    def __next__(self) -> Any:
        win = self.read_window()
        if win is None:
            raise StopIteration
        return win

    def __aiter__(self) -> WhisperStream:
        return self

    async def __anext__(self) -> Any:
        win = await self.read_window_async()
        if win is None:
            raise StopAsyncIteration
        return win


def iter_whisper_chunks(
    target: cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
    *,
    window_seconds: float = 5.0,
    step_seconds: float | None = None,
    sample_rate: int = 16_000,
    silence_on_idle: bool = True,
    _stream_factory: Callable[[], cspa.ManagedStream] | None = None,
    **kwargs: Any,
) -> Iterator[Any]:
    """Yield 1D ``float32`` windows suitable for ``WhisperModel.transcribe(chunk)``."""
    with WhisperStream(
        target=target,
        window_seconds=window_seconds,
        step_seconds=step_seconds,
        sample_rate=sample_rate,
        silence_on_idle=silence_on_idle,
        _stream_factory=_stream_factory,
        **kwargs,
    ) as ws:
        yield from ws


async def aiter_whisper_chunks(
    target: cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
    *,
    window_seconds: float = 5.0,
    step_seconds: float | None = None,
    sample_rate: int = 16_000,
    silence_on_idle: bool = True,
    _stream_factory: Callable[[], cspa.ManagedStream] | None = None,
    **kwargs: Any,
) -> AsyncIterator[Any]:
    """Asynchronously yield 1D ``float32`` windows for ``asyncio`` STT pipelines."""
    async with WhisperStream(
        target=target,
        window_seconds=window_seconds,
        step_seconds=step_seconds,
        sample_rate=sample_rate,
        silence_on_idle=silence_on_idle,
        _stream_factory=_stream_factory,
        **kwargs,
    ) as ws:
        async for chunk in ws:
            yield chunk


class VadStream:
    """Fixed-frame 1D ``16 kHz`` mono stream for Silero VAD (``512``) & WebRTC VAD (``160``/``320``/``480``)."""

    def __init__(
        self,
        target: cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
        *,
        frame_length: int = 512,
        sample_rate: int = 16_000,
        dtype: str = "float32",
        device: int | str | None = None,
        silence_on_idle: bool = True,
        idle_grace_ns: int = DEFAULT_IDLE_GRACE_NS,
        _stream_factory: Callable[[], cspa.ManagedStream] | None = None,
        _device_table: DeviceIndexTable | None = None,
        **kwargs: Any,
    ) -> None:
        require_numpy()
        flen = int(frame_length)
        rate = int(sample_rate)
        if flen <= 0:
            raise ValueError(f"frame_length must be >= 1, got {frame_length!r}")
        if dtype not in ("float32", "int16"):
            raise ValueError(f"VadStream dtype must be 'float32' or 'int16', got {dtype!r}")

        spec = resolve_adapter_format(
            samplerate=rate,
            channels=1,
            dtype=dtype,
            allow_int24=False,
            allow_float64=False,
        )
        resolved_targets = (
            [cspa.microphone()]
            if _stream_factory is not None
            else resolve_targets(
                target=target,
                device=device,
                default_loopback=False,
                include_loopback=True,
                table=_device_table,
            )
        )
        self._session = DeferredSession(
            resolved_targets,
            spec,
            silence_on_idle=silence_on_idle,
            idle_grace_ns=idle_grace_ns,
            stream_factory=_stream_factory,
            **kwargs,
        )
        self._frame_length = flen
        self._sample_rate = rate
        self._dtype = dtype
        self._eof = False

    @property
    def frame_length(self) -> int:
        return self._frame_length

    @property
    def sample_rate(self) -> int:
        return self._sample_rate

    def start(self) -> None:
        self._eof = False
        self._session.start()

    def stop(self) -> None:
        self._session.stop(abort=True)

    def close(self) -> None:
        self._session.close()

    def read_frame(self) -> Any | None:
        """Read one exact 1D ``(frame_length,)`` frame, returning ``None`` once ``EOF`` is reached."""
        if self._eof:
            return None
        np = require_numpy()
        _, buf = self._session.current_handles()
        out = np.empty(self._frame_length, dtype=self._dtype)
        got, _ = buf.read_exact_into(memoryview(out).cast("B"), self._frame_length)
        if got < self._frame_length:
            self._eof = True
            return None
        return out

    async def read_frame_async(self) -> Any | None:
        return await asyncio.to_thread(self.read_frame)

    def __enter__(self) -> VadStream:
        self.start()
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> bool:
        self.close()
        return False

    def __iter__(self) -> VadStream:
        return self

    def __next__(self) -> Any:
        frame = self.read_frame()
        if frame is None:
            raise StopIteration
        return frame


class PvRecorder:
    """Drop-in Picovoice ``pvrecorder.PvRecorder`` adapter (zero ``numpy`` dependency).

    Captures ``16 kHz`` mono ``16-bit`` signed PCM and returns ``list[int]`` of length ``frame_length``.
    """

    def __init__(
        self,
        frame_length: int = 512,
        device_index: int = -1,
        buffered_frames_count: int = 50,
        *,
        target: cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
        silence_on_idle: bool = True,
        idle_grace_ns: int = DEFAULT_IDLE_GRACE_NS,
        _stream_factory: Callable[[], cspa.ManagedStream] | None = None,
        _device_table: DeviceIndexTable | None = None,
        **kwargs: Any,
    ) -> None:
        del buffered_frames_count
        flen = int(frame_length)
        if flen <= 0:
            raise ValueError(f"frame_length must be > 0, got {frame_length!r}")
        dev_idx = int(device_index)

        spec = resolve_adapter_format(
            samplerate=16_000,
            channels=1,
            dtype="int16",
            allow_int24=False,
            allow_float64=False,
        )

        selected_name = "Default Microphone"
        if _stream_factory is not None:
            resolved_targets = [cspa.microphone()]
        elif target is not None:
            resolved_targets = resolve_targets(target=target)
            selected_name = resolved_targets[0].name or resolved_targets[0].id
        elif dev_idx == -1:
            resolved_targets = [cspa.microphone()]
            if _device_table is not None:
                def_in = _device_table.default_input_entry()
                if def_in is not None:
                    selected_name = def_in.name
        else:
            table = _device_table if _device_table is not None else DeviceIndexTable.from_system()
            entry = table.get_by_index(dev_idx, include_loopback=True)
            resolved_targets = [entry.target]
            selected_name = entry.name

        self._session = DeferredSession(
            resolved_targets,
            spec,
            silence_on_idle=silence_on_idle,
            idle_grace_ns=idle_grace_ns,
            stream_factory=_stream_factory,
            **kwargs,
        )
        self._frame_length = flen
        self._selected_device = selected_name
        self._unpack_fmt = f"<{flen}h"

    @property
    def sample_rate(self) -> int:
        return 16_000

    @property
    def frame_length(self) -> int:
        return self._frame_length

    @property
    def is_recording(self) -> bool:
        return self._session.active

    @property
    def selected_device(self) -> str:
        return self._selected_device

    @property
    def version(self) -> str:
        return cspa.__version__

    def start(self) -> None:
        self._session.start()

    def stop(self) -> None:
        self._session.stop(abort=True)

    def delete(self) -> None:
        self._session.close()

    def read(self) -> list[int]:
        if not self._session.active:
            raise RuntimeError("PvRecorder is not recording; call start() before read()")
        _, buf = self._session.current_handles()
        raw, got, _ = buf.read_exact_bytes(self._frame_length)
        if got == self._frame_length:
            return list(struct.unpack(self._unpack_fmt, raw))
        if got == 0:
            return []
        return list(struct.unpack(f"<{got}h", raw))

    def __enter__(self) -> PvRecorder:
        self.start()
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> bool:
        self.delete()
        return False

    @staticmethod
    def get_available_devices(
        *,
        include_loopback: bool = True,
        _table: DeviceIndexTable | None = None,
    ) -> list[str]:
        table = _table if _table is not None else DeviceIndexTable.from_system()
        return [e.name for e in table.entries if include_loopback or not e.is_loopback]


_NP_DTYPE_TO_PYAV_FMT: dict[str, tuple[str, str]] = {
    "float32": ("flt", "fltp"),
    "int16": ("s16", "s16p"),
    "int32": ("s32", "s32p"),
}


def reshape_for_pyav(
    pcm: cspa.PcmBlock | Any,
    *,
    layout: str | None = None,
    planar: bool = False,
) -> tuple[Any, str, str]:
    """Reshape a ``PcmBlock`` or 1D/2D ``ndarray`` to PyAV's exact ``AudioFrame.from_ndarray`` layout.

    Returns ``(shaped_ndarray, pyav_format_str, layout_str)``:
    - ``planar=False`` (packed ``'flt'`` / ``'s16'`` / ``'s32'``): shape ``(1, frames * channels)``.
    - ``planar=True`` (planar ``'fltp'`` / ``'s16p'`` / ``'s32p'``): C-contiguous ``(channels, frames)``.
    """
    np = require_numpy()
    if isinstance(pcm, cspa.PcmBlock):
        unpack = pcm.sample_format is cspa.SampleType.I24
        arr = pcm.to_numpy(copy=False, unpack_i24=unpack)
    else:
        arr = np.asarray(pcm)

    if arr.ndim == 1:
        arr_2d = arr.reshape(-1, 1)
    elif arr.ndim == 2:
        arr_2d = arr
    else:
        raise ValueError(f"Expected 1D or 2D PCM array, got shape {arr.shape}")

    dt_name = str(arr_2d.dtype)
    fmt_pair = _NP_DTYPE_TO_PYAV_FMT.get(dt_name)
    if fmt_pair is None:
        raise ValueError(f"Unsupported dtype {dt_name!r} for PyAV AudioFrame (expected float32, int16, or int32)")

    frames, channels = int(arr_2d.shape[0]), int(arr_2d.shape[1])
    if layout is not None:
        resolved_layout = layout
    elif channels == 1:
        resolved_layout = "mono"
    elif channels == 2:
        resolved_layout = "stereo"
    else:
        resolved_layout = f"{channels}c"

    if planar:
        shaped = np.ascontiguousarray(arr_2d.T)
        return shaped, fmt_pair[1], resolved_layout
    shaped = np.ascontiguousarray(arr_2d).reshape(1, frames * channels)
    return shaped, fmt_pair[0], resolved_layout


def to_pyav_frame(
    pcm: cspa.PcmBlock | Any,
    *,
    sample_rate: int = 48_000,
    layout: str | None = None,
    pts: int | None = None,
    planar: bool = False,
) -> Any:
    """Convert a ``PcmBlock`` or ``ndarray`` into an ``av.AudioFrame`` (for ``PyAV`` / ``aiortc``)."""
    av_mod = sys.modules.get("av")
    if av_mod is None:
        try:
            import av as av_mod  # type: ignore[import-not-found,no-redef]
        except ImportError as exc:
            raise ImportError(
                "PyAV ('av') is required for to_pyav_frame(). Install it via: pip install av"
            ) from exc

    rate = int(sample_rate)
    if rate <= 0:
        raise ValueError(f"sample_rate must be positive, got {sample_rate!r}")
    shaped, fmt_str, resolved_layout = reshape_for_pyav(pcm, layout=layout, planar=planar)
    frame = av_mod.AudioFrame.from_ndarray(shaped, format=fmt_str, layout=resolved_layout)
    frame.sample_rate = rate
    frame.pts = pts
    frame.time_base = Fraction(1, rate)
    return frame
