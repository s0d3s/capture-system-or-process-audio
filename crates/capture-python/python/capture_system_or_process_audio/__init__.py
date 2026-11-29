import importlib as _importlib
from typing import Any as _Any

from . import capture_system_or_process_audio as capture_system_or_process_audio  # type: ignore[attr-defined]
from .capture_system_or_process_audio import *  # type: ignore[import-not-found]

__doc__ = capture_system_or_process_audio.__doc__
if hasattr(capture_system_or_process_audio, "__all__"):
    __all__ = capture_system_or_process_audio.__all__


def __getattr__(name: str) -> _Any:
    if name == "adapters":
        mod = _importlib.import_module(".adapters", __name__)
        globals()["adapters"] = mod
        return mod
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")


