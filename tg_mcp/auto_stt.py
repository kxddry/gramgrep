"""Opt-in transcription of new incoming voice and round-video messages."""

from __future__ import annotations

import asyncio
from typing import Any

from tg_mcp.models import TgMcpError
from tg_mcp.security import require_tool_enabled
from tg_mcp.tools.context import AppContext
from tg_mcp.tools.media_tools import _fetch_single_target, transcribe_media
from tg_mcp.tools.message_transcripts import telegram_transcript
from tg_mcp.tools.serializers import (
    acquire_client,
    entity_id,
    entity_username,
    extract_media_info,
    extract_topic_id,
    media_source_id,
    resolve_chat_peer,
    temporary_message,
    unwrap_error,
)

_QUEUE_SIZE = 16
_TELEGRAM_TIMEOUT = 120
type _Key = tuple[str, int, int, str]


class AutoTranscriber:
    """One bounded queue per account so a slow transcription or cooldown stays local."""

    def __init__(self, ctx: AppContext):
        self.ctx = ctx
        self.queues: dict[str, asyncio.Queue[_Key]] = {}
        self.tasks: dict[str, asyncio.Task[None]] = {}
        self.pending: set[_Key] = set()
        self.completed = 0
        self.cached = 0
        self.deferred = 0
        self.dropped = 0
        self.failed = 0
        self.last_error: str | None = None

    def _allowed(self, account: str, cid: int, topic: int | None) -> bool:
        cfg = self.ctx.config.transcribe
        return (
            (cfg.auto_provider == "telegram" and (account, None, None) in cfg.auto_chats)
            or (account, cid, None) in cfg.auto_chats
            or (account, cid, topic) in cfg.auto_chats
        )

    def submit(self, account: str, row: dict[str, Any], username: str | None, source: str) -> None:
        cid, mid = row["chat_id"], row["msg_id"]
        key = (account, cid, mid, source)
        task = self.tasks.get(account)
        if (
            task is None
            or task.done()
            or key in self.pending
            or not source
            or row.get("out")
            or row.get("is_deleted")
            or row.get("media_type") not in {"voice", "video_note"}
            or not self._allowed(account, cid, row.get("topic_id"))
        ):
            return
        try:
            self.ctx.policy.check_access(chat_id=cid, username=username, topic_id=row.get("topic_id"))
            self.queues[account].put_nowait(key)
        except (TgMcpError, asyncio.QueueFull):
            self.dropped += 1
            return
        self.pending.add(key)

    def start(self) -> None:
        cfg = self.ctx.config
        if self.tasks or not cfg.transcribe.auto_chats or not cfg.mirror.sync_enabled:
            return
        require_tool_enabled(cfg.security, "media")
        for account in {scope[0] for scope in cfg.transcribe.auto_chats}:
            queue = self.queues[account] = asyncio.Queue(maxsize=_QUEUE_SIZE)
            self.tasks[account] = asyncio.create_task(self._run(queue), name=f"tg-mcp-auto-stt-{account}")

    async def stop(self) -> None:
        for task in self.tasks.values():
            task.cancel()
        await asyncio.gather(*self.tasks.values(), return_exceptions=True)
        self.tasks.clear()
        for queue in self.queues.values():
            while not queue.empty():
                queue.get_nowait()
                queue.task_done()
        self.queues.clear()
        self.pending.clear()

    def status(self) -> dict[str, Any]:
        return dict(
            running=bool(self.tasks) and all(not t.done() for t in self.tasks.values()),
            pending=len(self.pending),
            completed=self.completed,
            cached=self.cached,
            deferred=self.deferred,
            dropped=self.dropped,
            failed=self.failed,
            last_error=self.last_error,
        )

    async def _run(self, queue: asyncio.Queue[_Key]) -> None:
        while True:
            key = await queue.get()
            try:
                await self._process_with_limits(key)
            finally:
                self.pending.discard(key)
                queue.task_done()

    async def _process_with_limits(self, key: _Key) -> None:
        cfg = self.ctx.config
        native = cfg.transcribe.auto_provider == "telegram"
        timeout = _TELEGRAM_TIMEOUT if native else min(cfg.tool_timeout_sec or 55, 120)
        while True:
            try:
                async with asyncio.timeout(timeout):
                    await self._process(*key)
                return
            except Exception as exc:
                err = unwrap_error(exc, account=key[0], category="sync_media", floodgate=self.ctx.floodgate)
                self.last_error = err.code
                if err.code not in {"FLOOD_WAIT", "RATE_LIMITED"} or not err.retry_after_sec:
                    self.failed += 1
                    return
                # Only Telegram limits are deferred. Never replay a provider upload.
                self.deferred += 1
                await asyncio.sleep(err.retry_after_sec)

    async def _cached(self, account: str, cid: int, mid: int, source: str) -> bool:
        cached = await asyncio.to_thread(
            self.ctx.mirror.get_transcript, account, cid, mid, with_segments=False
        )
        if cached and cached["source_id"] == source:
            self.cached += 1
            return True
        return False

    async def _process(self, account: str, cid: int, mid: int, source: str) -> None:
        ctx = self.ctx
        cfg = ctx.config.transcribe
        require_tool_enabled(ctx.config.security, "media")
        if await self._cached(account, cid, mid, source):
            return
        label, client, runtime = await acquire_client(ctx, account)
        if label != account:
            return
        if cfg.auto_provider == "telegram" and not getattr(runtime, "is_premium", False):
            raise TgMcpError("PREMIUM_REQUIRED", "Telegram background transcription requires Premium.")
        await ctx.floodgate.acquire(label, "sync_media", peer_key=str(cid))
        entity = await resolve_chat_peer(ctx, client, label, cid)
        username = entity_username(entity)
        if entity_id(entity) != cid or not ctx.policy.is_chat_allowed(chat_id=cid, username=username):
            return
        _, msg, _, _, _, _ = await _fetch_single_target(
            ctx, client, entity, cid, username, msg_id=mid, story_id=None, profile_photo_index=None
        )
        forum = bool(getattr(entity, "forum", False) or getattr(entity, "is_forum", False))
        topic = extract_topic_id(msg, is_forum=forum)
        info = extract_media_info(msg) or {}
        if (
            getattr(msg, "out", False)
            or getattr(msg, "is_deleted", False)
            or temporary_message(msg)
            or media_source_id(msg) != source
            or info.get("type") not in {"voice", "video_note"}
            or not self._allowed(account, cid, topic)
        ):
            return

        if cfg.auto_provider == "telegram":
            # A concurrent read may have finished during get_messages.
            await asyncio.to_thread(
                ctx.mirror.require_current_recording, label, cid, mid, source_id=source, topic_id=topic
            )
            if await self._cached(account, cid, mid, source):
                return
            async with telegram_transcript(
                ctx, label, client, entity, cid, mid, source, background=True
            ) as future:
                result = await asyncio.shield(future)
                if isinstance(result, TgMcpError):
                    raise result
                ctx.policy.check_access(chat_id=cid, username=username, topic_id=topic)
                await asyncio.to_thread(
                    ctx.mirror.save_auto_transcript,
                    label,
                    cid,
                    mid,
                    "telegram",
                    result,
                    source_id=source,
                    origin="telegram",
                    topic_id=topic,
                )
        elif cfg.auto_provider == "external" and cfg.configured:
            transcript = await transcribe_media(
                ctx, client, label, cid, mid, msg, info, automatic=True, topic_id=topic, username=username
            )
            if transcript.cached:
                self.cached += 1
                return
        else:
            raise TgMcpError("TRANSCRIBE_UNCONFIGURED", "Background transcription is not configured.")
        self.completed += 1
        self.last_error = None
