"""Modular mixins and compatibility helpers powering ``ui.capsule_app.AntigravityCapsuleApp``."""

from __future__ import annotations

from ui.capsule._compat import facade_attr
from ui.capsule.actions import CapsuleActionsMixin
from ui.capsule.builder import CapsuleBuilderMixin
from ui.capsule.rendering import CapsuleRenderingMixin
from ui.capsule.tooltips import CapsuleTooltipsMixin

__all__ = [
    "CapsuleActionsMixin",
    "CapsuleBuilderMixin",
    "CapsuleRenderingMixin",
    "CapsuleTooltipsMixin",
    "facade_attr",
]
