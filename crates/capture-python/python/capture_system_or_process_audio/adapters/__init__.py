"""Drop-in Python audio ecosystem compatibility adapters for ``capture_system_or_process_audio``.

Layer-4 adapters bridge existing microphone-centric Python audio pipelines onto
cross-platform system loopback, single-application, process-tree, and mixed
``[Microphone + Application]`` capture while preserving explicit capability errors
and zero mandatory third-party dependencies.
"""

from __future__ import annotations

import importlib
from typing import Any

__all__: list[str] = [
    "pyaudio",
    "soundcard",
    "sounddevice",
    "speech_recognition",
    "stt",
]

_LAZY_SUBMODULES = frozenset(
    {
        "pyaudio",
        "sounddevice",
        "soundcard",
        "speech_recognition",
        "stt",
    }
)


def __getattr__(name: str) -> Any:
    if name in _LAZY_SUBMODULES:
        try:
            mod = importlib.import_module(f".{name}", __name__)
        except ModuleNotFoundError as exc:
            if exc.name == f"{__name__}.{name}":
                raise AttributeError(f"module {__name__!r} has no attribute {name!r}") from None
            raise
        globals()[name] = mod
        return mod
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")


def __dir__() -> list[str]:
    return sorted(set(globals()) | set(__all__))
