"""Drop-in ``SoundCard`` (``0.4.x``) compatibility adapter for ``capture_system_or_process_audio``.

Provides ``default_microphone()``, ``default_speaker()``, ``all_microphones(include_loopback=...)``,
``get_microphone(..., include_loopback=...)``, ``Microphone``, and ``Recorder`` (``record(numframes)``
and ``flush()``) returning C-contiguous 2D ``(frames, channels)`` ``float32`` NumPy arrays —
fixing ``SoundCard``'s missing macOS loopback and single-channel Windows WASAPI bugs while adding
``app_microphone()``, ``process_microphone()``, and ``from_target()`` per-process capture.
"""

from __future__ import annotations

import warnings
from collections.abc import Callable, Sequence
from typing import Any

import capture_system_or_process_audio as cspa

from ._core import (
    DEFAULT_IDLE_GRACE_NS,
    DEFAULT_READ_TIMEOUT_MS,
    DEFAULT_SAMPLE_RATE,
    DeferredSession,
    DeviceEntry,
    DeviceIndexTable,
    require_numpy,
    resolve_adapter_format,
    resolve_targets,
)

__all__ = [
    "Microphone",
    "Recorder",
    "SoundcardRuntimeWarning",
    "Speaker",
    "all_microphones",
    "all_speakers",
    "app_microphone",
    "default_microphone",
    "default_speaker",
    "from_target",
    "get_microphone",
    "get_speaker",
    "process_microphone",
]


class SoundcardRuntimeWarning(RuntimeWarning):
    """Warning emitted when an input buffer overflow/discontinuity is observed."""


def _parse_channel_spec(channels: int | Sequence[int] | None) -> tuple[int, int, list[int] | None]:
    """Return ``(capture_channels, output_channels, channel_map_or_None)``."""
    if channels is None:
        return 2, 2, None
    if isinstance(channels, bool):
        raise TypeError("channels must be an int, sequence of ints, or None")
    if isinstance(channels, int):
        if channels == -1:
            return 2, 1, [-1]
        if channels <= 0:
            raise ValueError(f"channels must be >= 1 (or -1 for mono mix), got {channels}")
        return channels, channels, None
    if isinstance(channels, Sequence) and not isinstance(channels, (str, bytes, bytearray)):
        cmap = [int(c) for c in channels]
        if not cmap:
            raise ValueError("channels sequence must not be empty")
        for c in cmap:
            if c < -1:
                raise ValueError(f"Invalid channel index {c} in {cmap!r}")
        max_idx = max(cmap)
        capture_ch = 2 if max_idx <= 1 else (max_idx + 1)
        return capture_ch, len(cmap), cmap
    raise TypeError(f"Unsupported channels specification: {channels!r}")


def _apply_channel_map(np_mod: Any, arr_2d: Any, cmap: list[int] | None) -> Any:
    if cmap is None:
        return np_mod.ascontiguousarray(arr_2d, dtype=np_mod.float32)
    frames = arr_2d.shape[0]
    if frames == 0:
        return np_mod.empty((0, len(cmap)), dtype=np_mod.float32)
    if all(c >= 0 for c in cmap):
        return np_mod.ascontiguousarray(arr_2d[:, cmap], dtype=np_mod.float32)
    out = np_mod.empty((frames, len(cmap)), dtype=np_mod.float32)
    mono_col = arr_2d.mean(axis=1, dtype=np_mod.float32)
    for out_idx, src_idx in enumerate(cmap):
        out[:, out_idx] = mono_col if src_idx == -1 else arr_2d[:, src_idx]
    return out


class Recorder:
    """Single-entry context-managed stream recorder matching ``soundcard._Recorder``."""

    def __init__(
        self,
        targets: Sequence[cspa.CaptureTarget],
        *,
        samplerate: int = DEFAULT_SAMPLE_RATE,
        channels: int | Sequence[int] | None = None,
        blocksize: int | None = None,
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
    ) -> None:
        require_numpy()
        rate = int(samplerate)
        if rate <= 0:
            raise ValueError(f"samplerate must be positive, got {samplerate!r}")
        if blocksize is not None and int(blocksize) <= 0:
            raise ValueError(f"blocksize must be >= 1 when specified, got {blocksize!r}")

        cap_ch, out_ch, cmap = _parse_channel_spec(channels)
        spec = resolve_adapter_format(
            samplerate=rate,
            channels=cap_ch,
            dtype="float32",
            allow_int24=False,
            allow_float64=False,
        )
        self._session = DeferredSession(
            targets,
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
        self._samplerate = rate
        self._capture_channels = cap_ch
        self._out_channels = out_ch
        self._channel_map = cmap
        self._blocksize = int(blocksize) if blocksize is not None else None
        self._entered = False
        self._active_context = False

    @property
    def samplerate(self) -> int:
        return self._samplerate

    @property
    def channels(self) -> int:
        return self._out_channels

    @property
    def latency(self) -> float:
        blk = self._blocksize if self._blocksize is not None else max(1, self._samplerate // 100)
        return blk / float(self._samplerate)

    def __enter__(self) -> Recorder:
        if self._entered:
            raise RuntimeError("This context manager can only be entered once")
        self._entered = True
        self._session.start()
        self._active_context = True
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> bool:
        self._active_context = False
        self._session.close()
        return False

    def _warn_if_overflow(self, overflowed: bool) -> None:
        if overflowed:
            warnings.warn(
                "data discontinuity in recording",
                SoundcardRuntimeWarning,
                stacklevel=3,
            )

    def record(self, numframes: int | None = None) -> Any:
        """Record ``numframes`` exact frames (``int``) or the next available chunk (``None``).

        Always returns a 2D ``(frames, channels)`` ``float32`` NumPy array.
        """
        if not self._active_context:
            raise RuntimeError("Recorder must be entered via a 'with' statement before calling record()")
        np = require_numpy()
        _, buf = self._session.current_handles()
        cap_ch = self._capture_channels

        if numframes is not None:
            req = int(numframes)
            if req < 0:
                raise ValueError(f"numframes must be >= 0, got {req}")
            if req == 0:
                return np.empty((0, self._out_channels), dtype=np.float32)
            raw_arr = np.empty((req, cap_ch), dtype=np.float32)
            got, ovf = buf.read_exact_into(memoryview(raw_arr).cast("B"), req)
            self._warn_if_overflow(ovf)
            if got < req:
                raw_arr = raw_arr[:got]
            return _apply_channel_map(np, raw_arr, self._channel_map)

        preferred = self._blocksize if self._blocksize is not None else max(1, self._samplerate // 100)
        raw_bytes, got_frames, ovf = buf.read_available_chunk_bytes(
            preferred_frames=preferred,
            timeout_ms=DEFAULT_READ_TIMEOUT_MS,
        )
        self._warn_if_overflow(ovf)
        if got_frames == 0:
            return np.empty((0, self._out_channels), dtype=np.float32)
        arr = np.frombuffer(raw_bytes, dtype=np.float32).reshape(got_frames, cap_ch).copy()
        return _apply_channel_map(np, arr, self._channel_map)

    def flush(self) -> Any:
        """Return any buffered/immediately-readable frames without blocking."""
        if not self._active_context:
            raise RuntimeError("Recorder must be entered via a 'with' statement before calling flush()")
        np = require_numpy()
        _, buf = self._session.current_handles()
        raw_bytes, got_frames, ovf = buf.flush_available_bytes()
        self._warn_if_overflow(ovf)
        if got_frames == 0:
            return np.empty((0, self._out_channels), dtype=np.float32)
        arr = np.frombuffer(raw_bytes, dtype=np.float32).reshape(got_frames, self._capture_channels).copy()
        return _apply_channel_map(np, arr, self._channel_map)


class Speaker:
    """Output speaker descriptor matching ``SoundCard``'s ``_Speaker`` metadata surface."""

    def __init__(self, *, id: str, name: str, channels: int = 2) -> None:
        self._id = str(id)
        self._name = str(name)
        self._channels = int(channels)

    @property
    def id(self) -> str:
        return self._id

    @property
    def name(self) -> str:
        return self._name

    @property
    def channels(self) -> int:
        return self._channels

    def __repr__(self) -> str:
        return f"<Speaker {self._name} ({self._channels} channels)>"


class Microphone:
    """Capture source handle matching ``SoundCard``'s ``_Microphone`` (supporting loopback & apps)."""

    def __init__(
        self,
        targets: Sequence[cspa.CaptureTarget],
        *,
        id: str,
        name: str,
        isloopback: bool = False,
        channels: int = 2,
    ) -> None:
        self._targets = tuple(targets)
        self._id = str(id)
        self._name = str(name)
        self._isloopback = bool(isloopback)
        self._channels = int(channels)

    @property
    def id(self) -> str:
        return self._id

    @property
    def name(self) -> str:
        return self._name

    @property
    def isloopback(self) -> bool:
        return self._isloopback

    @property
    def channels(self) -> int:
        return self._channels

    @property
    def targets(self) -> tuple[cspa.CaptureTarget, ...]:
        return self._targets

    def recorder(
        self,
        samplerate: int = DEFAULT_SAMPLE_RATE,
        channels: int | Sequence[int] | None = None,
        blocksize: int | None = None,
        *,
        silence_on_idle: bool = True,
        idle_grace_ns: int = DEFAULT_IDLE_GRACE_NS,
        _stream_factory: Callable[[], cspa.ManagedStream] | None = None,
        **kwargs: Any,
    ) -> Recorder:
        return Recorder(
            self._targets,
            samplerate=samplerate,
            channels=channels,
            blocksize=blocksize,
            silence_on_idle=silence_on_idle,
            idle_grace_ns=idle_grace_ns,
            _stream_factory=_stream_factory,
            **kwargs,
        )

    def record(
        self,
        numframes: int | None = None,
        samplerate: int = DEFAULT_SAMPLE_RATE,
        channels: int | Sequence[int] | None = None,
        blocksize: int | None = None,
        *,
        silence_on_idle: bool = True,
        idle_grace_ns: int = DEFAULT_IDLE_GRACE_NS,
        _stream_factory: Callable[[], cspa.ManagedStream] | None = None,
        **kwargs: Any,
    ) -> Any:
        with self.recorder(
            samplerate=samplerate,
            channels=channels,
            blocksize=blocksize,
            silence_on_idle=silence_on_idle,
            idle_grace_ns=idle_grace_ns,
            _stream_factory=_stream_factory,
            **kwargs,
        ) as rec:
            return rec.record(numframes=numframes)

    def __repr__(self) -> str:
        kind = "Loopback" if self._isloopback else "Microphone"
        return f"<{kind} {self._name} ({self._channels} channels)>"


def _entry_to_mic(entry: DeviceEntry) -> Microphone:
    target = cspa.default_output() if (entry.is_loopback and entry.is_default) else entry.target
    return Microphone(
        [target],
        id=entry.device_id,
        name=entry.name,
        isloopback=entry.is_loopback,
        channels=entry.max_input_channels,
    )


def _entry_to_speaker(entry: DeviceEntry) -> Speaker:
    clean_name = entry.name.removesuffix(" [Loopback]")
    return Speaker(id=entry.device_id, name=clean_name, channels=2)


def default_microphone(
    *,
    backends: cspa.Backends | None = None,
    _table: DeviceIndexTable | None = None,
) -> Microphone:
    """Return the default system microphone (following OS default input changes)."""
    if _table is not None:
        entry = _table.default_input_entry()
        if entry is not None:
            return Microphone([cspa.microphone()], id=entry.device_id, name=entry.name, isloopback=False)
    return Microphone([cspa.microphone()], id="default_input", name="Default Microphone", isloopback=False)


def default_speaker(
    *,
    backends: cspa.Backends | None = None,
    _table: DeviceIndexTable | None = None,
) -> Speaker:
    """Return the default system output speaker descriptor."""
    table = (
        _table
        if _table is not None
        else DeviceIndexTable.from_system(backends=backends, include_inputs=False)
    )
    entry = table.default_loopback_entry()
    if entry is not None:
        return _entry_to_speaker(entry)
    return Speaker(id="default_output", name="Default Speakers", channels=2)


def all_microphones(
    include_loopback: bool = False,
    *,
    backends: cspa.Backends | None = None,
    _table: DeviceIndexTable | None = None,
) -> list[Microphone]:
    """Return all discovered microphones (and loopback output endpoints if ``include_loopback=True``)."""
    table = (
        _table
        if _table is not None
        else DeviceIndexTable.from_system(
            backends=backends,
            include_inputs=True,
            include_outputs=bool(include_loopback),
        )
    )
    return [_entry_to_mic(e) for e in table.entries if include_loopback or not e.is_loopback]


def all_speakers(
    *,
    backends: cspa.Backends | None = None,
    _table: DeviceIndexTable | None = None,
) -> list[Speaker]:
    """Return all discovered output speaker endpoints."""
    table = (
        _table
        if _table is not None
        else DeviceIndexTable.from_system(backends=backends, include_inputs=False)
    )
    return [_entry_to_speaker(e) for e in table.entries if e.is_loopback]


def get_microphone(
    id: str | int | cspa.CaptureTarget | Sequence[cspa.CaptureTarget],
    include_loopback: bool = False,
    *,
    backends: cspa.Backends | None = None,
    _table: DeviceIndexTable | None = None,
) -> Microphone:
    """Look up a microphone (or loopback output endpoint when ``include_loopback=True``)."""
    if isinstance(id, cspa.CaptureTarget) or (
        isinstance(id, Sequence) and not isinstance(id, (str, bytes, bytearray))
    ):
        return from_target(id)

    if include_loopback and id == "default_output":
        return Microphone(
            [cspa.default_output()],
            id="default_output",
            name="Default Speakers [Loopback]",
            isloopback=True,
        )

    table = (
        _table
        if _table is not None
        else DeviceIndexTable.from_system(
            backends=backends,
            include_inputs=True,
            include_outputs=bool(include_loopback),
        )
    )
    if isinstance(id, int) and not isinstance(id, bool):
        entry = table.get_by_index(id, include_loopback=include_loopback)
    elif isinstance(id, str):
        entry = table.find_by_query(id, include_loopback=include_loopback)
    else:
        raise TypeError(f"Unsupported microphone id: {id!r}")
    return _entry_to_mic(entry)


def get_speaker(
    id: str | int,
    *,
    backends: cspa.Backends | None = None,
    _table: DeviceIndexTable | None = None,
) -> Speaker:
    """Look up an output speaker descriptor by device ID, name substring, or index."""
    table = (
        _table
        if _table is not None
        else DeviceIndexTable.from_system(backends=backends, include_inputs=False)
    )
    if isinstance(id, int) and not isinstance(id, bool):
        loop_entries = [e for e in table.entries if e.is_loopback]
        if id < 0 or id >= len(loop_entries):
            raise ValueError(f"Speaker index {id} out of range")
        return _entry_to_speaker(loop_entries[id])
    if isinstance(id, str):
        entry = table.find_by_query(id, include_loopback=True)
        if not entry.is_loopback:
            raise ValueError(f"Device {id!r} is an input microphone, not a speaker")
        return _entry_to_speaker(entry)
    raise TypeError(f"Unsupported speaker id: {id!r}")


def from_target(
    target: cspa.CaptureTarget | Sequence[cspa.CaptureTarget],
    *,
    name: str | None = None,
) -> Microphone:
    """Wrap one or more ``CaptureTarget``s (such as ``[microphone(), find_app('Zoom')]``) as a ``Microphone``."""
    targets = resolve_targets(target=target)
    first = targets[0]
    is_loop = all(
        t.kind in (cspa.TargetKind.DEFAULT_OUTPUT, cspa.TargetKind.DEVICE, cspa.TargetKind.APPLICATION, cspa.TargetKind.PROCESS)
        for t in targets
    )
    resolved_name = name or (
        first.name if (len(targets) == 1 and first.name) else "+".join(t.id for t in targets)
    )
    return Microphone(targets, id=first.id, name=resolved_name, isloopback=is_loop)


def app_microphone(
    app_name: str,
    *,
    scope: cspa.ProcessScope | str = cspa.ProcessScope.TREE,
    on_root_exit: cspa.RootExitPolicy | str = cspa.RootExitPolicy.STOP,
    wait_timeout_ms: int = 5000,
    backend: cspa.BackendId | str | None = None,
    gain: float = 1.0,
) -> Microphone:
    """Create a ``SoundCard``-compatible ``Microphone`` isolating a running application."""
    t = cspa.find_app(
        app_name,
        scope=scope,
        on_root_exit=on_root_exit,
        wait_timeout_ms=wait_timeout_ms,
        backend=backend,
        gain=gain,
    )
    return Microphone([t], id=t.id, name=t.name or app_name, isloopback=True)


def process_microphone(
    pid: int,
    *,
    scope: cspa.ProcessScope | str = cspa.ProcessScope.TREE,
    on_root_exit: cspa.RootExitPolicy | str = cspa.RootExitPolicy.STOP,
    wait_timeout_ms: int = 5000,
    backend: cspa.BackendId | str | None = None,
    gain: float = 1.0,
    start_time: int | None = None,
) -> Microphone:
    """Create a ``SoundCard``-compatible ``Microphone`` isolating an OS process (or tree)."""
    t = cspa.process(
        pid,
        scope=scope,
        on_root_exit=on_root_exit,
        wait_timeout_ms=wait_timeout_ms,
        backend=backend,
        gain=gain,
        start_time=start_time,
    )
    return Microphone([t], id=t.id, name=t.name or f"pid:{pid}", isloopback=True)
