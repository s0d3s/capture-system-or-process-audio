"""Drop-in ``speech_recognition.AudioSource`` adapter for ``capture_system_or_process_audio``.

Allows ``speech_recognition.Recognizer`` (``listen``, ``record``, ``adjust_for_ambient_noise``,
and ``listen_in_background``) to transcribe system speakers, single applications (``Zoom``,
``Teams``, browsers), OS processes, or mixed ``[Microphone + Application]`` streams directly —
with zero ``PyAudio`` C-extension installation required and zero ``numpy`` dependency.
"""

from __future__ import annotations

import sys
import threading
from collections.abc import Callable, Sequence
from typing import Any

import capture_system_or_process_audio as cspa

from ._core import (
    DEFAULT_IDLE_GRACE_NS,
    DeferredSession,
    DeviceIndexTable,
    ExactFrameBuffer,
    resolve_adapter_format,
    resolve_targets,
)

__all__ = [
    "AudioSource",
    "CspaAudioSource",
    "LoopbackSource",
    "Microphone",
    "make_audio_source",
]


def _lookup_sr_audio_source_base() -> type[Any]:
    sr_mod = sys.modules.get("speech_recognition")
    if sr_mod is not None:
        base = getattr(sr_mod, "AudioSource", None)
        if isinstance(base, type):
            return base
    try:
        import speech_recognition as sr  # type: ignore[import-not-found]

        base = getattr(sr, "AudioSource", None)
        if isinstance(base, type):
            return base
    except ImportError:
        pass
    return object


_INITIAL_SR_BASE: type[Any] = _lookup_sr_audio_source_base()
_DYNAMIC_SUBCLASS_CACHE: dict[tuple[type[Any], type[Any]], type[Any]] = {}
_CACHE_LOCK = threading.Lock()


class _SrStreamWrapper:
    """Minimal ``source.stream`` wrapper exposing ``read(size) -> bytes`` for ``Recognizer``."""

    def __init__(self, buffer: ExactFrameBuffer) -> None:
        self._buffer = buffer

    def read(self, size: int) -> bytes:
        frames = int(size)
        if frames <= 0:
            return b""
        raw, _, _ = self._buffer.read_exact_bytes(frames)
        return raw

    def close(self) -> None:
        self._buffer.mark_closed()


class CspaAudioSource(_INITIAL_SR_BASE):  # type: ignore[misc]
    """``speech_recognition.AudioSource`` implementation backed by ``cspa`` (16-bit mono LE PCM).

    Safe to construct on the main thread and enter inside a background worker thread
    (as done by ``Recognizer.listen_in_background``).
    """

    def __new__(cls, *args: Any, **kwargs: Any) -> Any:
        del args, kwargs
        sr_base = _lookup_sr_audio_source_base()
        if sr_base is not object and not issubclass(cls, sr_base):
            key = (cls, sr_base)
            with _CACHE_LOCK:
                bridged = _DYNAMIC_SUBCLASS_CACHE.get(key)
                if bridged is None:
                    bridged = type(cls.__name__, (cls, sr_base), {})
                    _DYNAMIC_SUBCLASS_CACHE[key] = bridged
            return object.__new__(bridged)
        return object.__new__(cls)

    def __init__(
        self,
        target: cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
        *,
        device_index: int | str | None = None,
        sample_rate: int = 16_000,
        chunk_size: int = 1024,
        default_loopback: bool = False,
        include_loopback: bool = True,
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
        rate = int(sample_rate)
        chunk = int(chunk_size)
        if rate <= 0:
            raise ValueError(f"sample_rate must be positive, got {sample_rate!r}")
        if chunk <= 0:
            raise ValueError(f"chunk_size must be positive, got {chunk_size!r}")

        self.SAMPLE_RATE: int = rate
        self.SAMPLE_WIDTH: int = 2  # 16-bit signed little-endian mono PCM
        self.CHUNK: int = chunk
        self.stream: _SrStreamWrapper | None = None

        spec = resolve_adapter_format(
            samplerate=rate,
            channels=1,
            dtype="int16",
            allow_int24=False,
            allow_float64=False,
        )
        if _stream_factory is not None:
            resolved_targets = [cspa.default_output() if default_loopback else cspa.microphone()]
        else:
            resolved_targets = resolve_targets(
                target=target,
                device=device_index,
                default_loopback=default_loopback,
                include_loopback=include_loopback,
                table=_device_table,
                backends=backends,
            )

        self._targets = tuple(resolved_targets)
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
        self._enter_lock = threading.Lock()

    @property
    def targets(self) -> tuple[cspa.CaptureTarget, ...]:
        return self._targets

    def __enter__(self) -> CspaAudioSource:
        with self._enter_lock:
            if self.stream is not None:
                raise AssertionError("This audio source is already inside a context manager")
            _, buf = self._session.start()
            self.stream = _SrStreamWrapper(buf)
        return self

    def __exit__(self, exc_type: Any, exc_value: Any, traceback_obj: Any) -> bool:
        del exc_type, exc_value, traceback_obj
        with self._enter_lock:
            try:
                if self.stream is not None:
                    self.stream.close()
                self._session.stop(abort=True)
            finally:
                self.stream = None
        return False


AudioSource = CspaAudioSource


class Microphone(CspaAudioSource):
    """Drop-in replacement for ``speech_recognition.Microphone`` without ``PyAudio``."""

    def __init__(
        self,
        device_index: int | str | None = None,
        sample_rate: int = 16_000,
        chunk_size: int = 1024,
        *,
        target: cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
        silence_on_idle: bool = True,
        idle_grace_ns: int = DEFAULT_IDLE_GRACE_NS,
        _stream_factory: Callable[[], cspa.ManagedStream] | None = None,
        _device_table: DeviceIndexTable | None = None,
        **kwargs: Any,
    ) -> None:
        super().__init__(
            target=target,
            device_index=device_index,
            sample_rate=sample_rate,
            chunk_size=chunk_size,
            default_loopback=False,
            include_loopback=True,
            silence_on_idle=silence_on_idle,
            idle_grace_ns=idle_grace_ns,
            _stream_factory=_stream_factory,
            _device_table=_device_table,
            **kwargs,
        )

    @staticmethod
    def list_microphone_names(
        *,
        include_loopback: bool = True,
        _table: DeviceIndexTable | None = None,
    ) -> list[str]:
        table = _table if _table is not None else DeviceIndexTable.from_system()
        return [e.name for e in table.entries if include_loopback or not e.is_loopback]


class LoopbackSource(CspaAudioSource):
    """``speech_recognition.AudioSource`` defaulting to ``cspa.default_output()`` loopback."""

    def __init__(
        self,
        target: cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
        *,
        sample_rate: int = 16_000,
        chunk_size: int = 1024,
        silence_on_idle: bool = True,
        idle_grace_ns: int = DEFAULT_IDLE_GRACE_NS,
        _stream_factory: Callable[[], cspa.ManagedStream] | None = None,
        _device_table: DeviceIndexTable | None = None,
        **kwargs: Any,
    ) -> None:
        super().__init__(
            target=target,
            sample_rate=sample_rate,
            chunk_size=chunk_size,
            default_loopback=True,
            include_loopback=True,
            silence_on_idle=silence_on_idle,
            idle_grace_ns=idle_grace_ns,
            _stream_factory=_stream_factory,
            _device_table=_device_table,
            **kwargs,
        )


def make_audio_source(
    target: cspa.CaptureTarget | Sequence[cspa.CaptureTarget] | None = None,
    *,
    sample_rate: int = 16_000,
    chunk_size: int = 1024,
    silence_on_idle: bool = True,
    idle_grace_ns: int = DEFAULT_IDLE_GRACE_NS,
    _stream_factory: Callable[[], cspa.ManagedStream] | None = None,
    **kwargs: Any,
) -> CspaAudioSource:
    """Create a ``speech_recognition.AudioSource`` (defaulting to ``cspa.default_output()``)."""
    return CspaAudioSource(
        target=target,
        sample_rate=sample_rate,
        chunk_size=chunk_size,
        default_loopback=True,
        silence_on_idle=silence_on_idle,
        idle_grace_ns=idle_grace_ns,
        _stream_factory=_stream_factory,
        **kwargs,
    )
