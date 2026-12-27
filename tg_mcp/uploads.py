"""Short-lived continuations for slower-than-RPC Telegram file transfers.

Only staging runs between calls. Sending a message always needs a live, freshly
authorized call. Tickets are scoped to one request and consumed before dispatch.
"""

from __future__ import annotations

import asyncio
import hashlib
import os
import secrets
from collections.abc import Callable, Coroutine
from contextlib import ExitStack
from dataclasses import dataclass
from typing import Any, BinaryIO

from tg_mcp.models import CallTimer, TgMcpError

_MAX_UPLOADS = 8
_IDLE_SECONDS = 5 * 60
_WAIT_SECONDS = 40


def file_identity(fp: BinaryIO) -> tuple[Any, ...]:
    st = os.fstat(fp.fileno())
    return fp.name, st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns


@dataclass
class Progress:
    file: int = 1
    uploaded: int = 0
    size: int = 0

    def update(self, sent: int, total: int) -> None:
        self.uploaded, self.size = sent, total


@dataclass
class _Transfer:
    scope: bytes
    task: asyncio.Task[Any]
    progress: Progress
    expiry: asyncio.TimerHandle | None = None


class Uploads:
    def __init__(self) -> None:
        self._active: dict[str, _Transfer] = {}

    def _drop(self, token: str) -> None:
        entry = self._active.pop(token, None)
        if entry:
            if entry.expiry:
                entry.expiry.cancel()
            entry.task.cancel()

    async def close(self) -> None:
        tasks = [entry.task for entry in self._active.values()]
        for token in list(self._active):
            self._drop(token)
        await asyncio.gather(*tasks, return_exceptions=True)

    async def prepare(
        self,
        token: str | None,
        scope: tuple[Any, ...],
        stack: ExitStack,
        timer: CallTimer,
        stage: Callable[[Progress], Coroutine[Any, Any, Any]],
    ) -> Any:
        key = hashlib.sha256(repr(scope).encode()).digest()
        if token is not None:
            entry = self._active.get(token)
            if not entry or entry.scope != key or not entry.expiry:
                raise TgMcpError(
                    "INVALID_UPLOAD",
                    "Upload expired, in use, already consumed or arguments changed. "
                    "Check message history before starting another send.",
                )
            entry.expiry.cancel()
            entry.expiry = None
        else:
            if any(item.scope == key for item in self._active.values()):
                raise TgMcpError(
                    "UPLOAD_IN_PROGRESS", "This transfer is active. Continue with the original upload_id."
                )
            if len(self._active) >= _MAX_UPLOADS:
                raise TgMcpError("UPLOAD_BUSY", "Finish an active upload before starting another.")
            token = secrets.token_urlsafe(18)
            progress = Progress()
            task = asyncio.create_task(stage(progress))
            handles = stack.pop_all()

            def cleanup(done: asyncio.Task[Any]) -> None:
                handles.close()
                if not done.cancelled():
                    done.exception()  # An abandoned upload can fail before its ticket expires.

            task.add_done_callback(cleanup)
            entry = self._active[token] = _Transfer(key, task, progress)

        try:
            # Keep time for the final RPC and the response, even on clients with a 60s limit.
            wait = _WAIT_SECONDS
            if timer.timeout_sec:
                remaining = max(0, timer.timeout_sec - timer.elapsed_ms / 1000)
                wait = min(wait, remaining * 0.75)
            done, _ = await asyncio.wait({entry.task}, timeout=wait)
            if done:
                return entry.task.result()
            entry.expiry = asyncio.get_running_loop().call_later(_IDLE_SECONDS, self._drop, token)
            return {
                "sent": False,
                "status": "uploading",
                "upload_id": token,
                "file_index": entry.progress.file,
                "uploaded_bytes": entry.progress.uploaded,
                "file_bytes": entry.progress.size,
                "expires_in_sec": _IDLE_SECONDS,
                "next": "Repeat send with the same arguments and this upload_id. Nothing has been sent yet.",
            }
        finally:
            if not entry.expiry:
                self._drop(token)
