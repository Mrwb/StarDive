"""Event loop owned by the desktop brain's serve command."""

from __future__ import annotations

import asyncio
import select
import selectors
import sys
from collections.abc import Coroutine
from typing import Any, TypeVar

_T = TypeVar("_T")


if sys.platform == "darwin" and hasattr(selectors, "KqueueSelector"):

    class _ServerKqueue(selectors.KqueueSelector):
        """Keep kqueue for delivery and waits, including the thread-safe wakeup pipe."""

        _can_probe = True

        def select(self, timeout=None):
            # On Darwin even a zero-timeout kevent on an empty queue can
            # deschedule this thread for milliseconds. The queue descriptor
            # itself is readable when events are pending. Probe that one fd,
            # not the possibly much larger set of registered sockets.
            if timeout == 0 and self._can_probe:
                try:
                    if not select.select((self.fileno(),), (), (), 0)[0]:
                        return []
                except (OSError, ValueError):
                    # For example the kqueue fd itself can exceed FD_SETSIZE.
                    # Fall through for this call as well as subsequent calls.
                    self._can_probe = False
            return super().select(timeout)

    def _server_loop() -> asyncio.AbstractEventLoop:
        loop = asyncio.SelectorEventLoop(_ServerKqueue())
        asyncio.set_event_loop(loop)
        return loop

else:
    _server_loop = None


def run_server(coro: Coroutine[Any, Any, _T]) -> _T:
    """Never replace the process policy or an embedding application's running loop."""
    if _server_loop is None:
        return asyncio.run(coro)
    try:
        with asyncio.Runner(loop_factory=_server_loop) as runner:
            return runner.run(coro)
    finally:
        # Runner only clears the current loop itself when it created it
        # without an explicit factory (including on Python 3.11).
        asyncio.set_event_loop(None)
