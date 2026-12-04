"""Backward-compatibility facade lookup so tests patching ``core.log_monitor.*`` keep working seamlessly."""

from __future__ import annotations

import sys
from typing import Any, TypeVar

T = TypeVar("T")


def facade_attr(name: str, default: T) -> Any:
    """Resolve ``name`` from ``core.log_monitor`` if already imported (preserving unittest.mock.patch hooks)."""
    mod = sys.modules.get("core.log_monitor")
    if mod is not None and hasattr(mod, name):
        return getattr(mod, name)
    return default
