"""Retired legacy Windows click/foreground module; foreground identity comes from session wire state."""

from __future__ import annotations


def foreground(point: tuple[int, int] | None = None) -> None:
    del point
    return None
