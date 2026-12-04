"""Compatibility bridge so tests patching attributes on ``ui.capsule_app`` keep working transparently."""

from __future__ import annotations

import sys
from typing import Any, TypeVar

T = TypeVar("T")


def facade_attr(name: str, default: T) -> Any:
    """Resolve ``name`` from ``ui.capsule_app`` when loaded, falling back to ``default``."""
    mod = sys.modules.get("ui.capsule_app")
    if mod is not None:
        return getattr(mod, name, default)
    return default
