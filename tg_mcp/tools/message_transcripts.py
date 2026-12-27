"""Attach cached speech and optionally request voice text from Telegram Premium."""

from __future__ import annotations

import asyncio
import time
from collections.abc import AsyncGenerator
from contextlib import AsyncExitStack, asynccontextmanager
from dataclasses import dataclass
from typing import Any

from telethon import events
from telethon.tl import functions, types

from tg_mcp.models import CallTimer, TgMcpError
from tg_mcp.security import sanitize_text
from tg_mcp.tools.context import AppContext
from tg_mcp.tools.serializers import (
    entity_id,
    entity_username,
    media_source_id,
    safe_mirror_call,
    temporary_message,
    unwrap_error,
)

_AUDIO_TYPES = {"voice", "video_note", "audio", "video", "animation"}
_MAX_REQUESTS = 5
_WAIT_SECONDS = 5.0
_RESPONSE_RESERVE_SECONDS = 1.0
_Audio = tuple[dict[str, Any], str | None]


@dataclass
class TranscriptBudget:
    """Share one limit across the chats and accounts in a messages call."""

    timer: CallTimer
    remaining: int = _MAX_REQUESTS
    deadline: float | None = None

    def time_left(self) -> float:
        now = time.monotonic()
        if self.deadline is None:
            self.deadline = now + _WAIT_SECONDS
            if self.timer.timeout_sec and self.timer.timeout_sec > 0:
                self.deadline = min(
                    self.deadline,
                    self.timer.started_monotonic + self.timer.timeout_sec - _RESPONSE_RESERVE_SECONDS,
                )
        return self.deadline - now


async def attach_transcripts(
    ctx: AppContext,
    label: str,
    client: Any,
    entity: Any,
    items: list[dict[str, Any]],
    messages: list[Any],
    budget: TranscriptBudget,
    *,
    premium: bool,
    sync_to_db: bool,
    include_source: bool,
) -> None:
    if not ctx.config.transcribe.include_transcripts:
        return
    cid = entity_id(entity)
    audio = [
        (item, media_source_id(message))
        for item, message in zip(items, messages, strict=True)
        if (item.get("media") or {}).get("type") in _AUDIO_TYPES and not temporary_message(message)
    ]
    if cid is None or not audio:
        return

    def load_cache() -> None:
        for item, source in audio:
            if sync_to_db and source and item["media"]["type"] in {"voice", "video_note"}:
                try:
                    ctx.mirror.require_current_recording(
                        label,
                        cid,
                        item["id"],
                        source_id=source,
                        topic_id=item.get("topic_id"),
                        incoming_only=False,
                    )
                except TgMcpError as exc:
                    item["transcript_error"] = exc.code
                    continue
                except Exception:
                    pass  # The mirror is optional for live reads.
            cached = safe_mirror_call(
                ctx.mirror,
                "get_transcript",
                label,
                cid,
                item["id"],
                prefer_telegram=ctx.config.transcribe.priority == "telegram",
                with_segments=False,
            )
            if isinstance(cached, dict) and cached.get("text") and cached.get("source_id") in (None, source):
                item["transcript"] = str(cached["text"])
                if include_source:
                    item["transcript_source"] = cached["origin"]

    await asyncio.to_thread(load_cache)
    if not (premium and ctx.config.telegram_voice_enabled):
        return
    missing = [
        (item, source)
        for item, source in audio
        if item["media"]["type"] == "voice" and "transcript" not in item and "transcript_error" not in item
    ]
    if not missing:
        return

    targets = missing[: budget.remaining] if budget.time_left() > 0 else []
    budget.remaining -= len(targets)
    for item, _ in missing[len(targets) :]:
        item["transcript_skipped"] = "limit"
    if not targets:
        return
    async with AsyncExitStack() as stack:
        await _request_voice(stack, ctx, label, client, entity, cid, targets, budget)
        for item, source in targets:
            if "transcript" not in item:
                continue
            origin = "telegram"
            try:
                ctx.policy.check_access(
                    chat_id=cid, username=entity_username(entity), topic_id=item.get("topic_id")
                )
                if sync_to_db and source:
                    external = await asyncio.to_thread(
                        ctx.mirror.save_auto_transcript,
                        label,
                        cid,
                        item["id"],
                        "telegram",
                        item["transcript"],
                        source_id=source,
                        topic_id=item.get("topic_id"),
                        origin="telegram",
                        incoming_only=False,
                    )
                    if external and ctx.config.transcribe.priority == "external":
                        item["transcript"] = external
                        origin = "external"
            except TgMcpError as exc:
                item.pop("transcript")
                item["transcript_error"] = exc.code
                continue
            except Exception:
                # A mirror outage shouldn't suppress live Telegram text.
                pass
            if include_source:
                item["transcript_source"] = origin


class TelegramTranscript:
    """One native RPC and final update, shared by overlapping reads and background sync."""

    def __init__(self, client: Any, cid: int, mid: int):
        self.client = client
        self.cid = cid
        self.mid = mid
        self.users = 0
        self.rpc: asyncio.Task[None] | None = None
        self.result: asyncio.Future[str | TgMcpError] = asyncio.get_running_loop().create_future()
        self.transcription_id: int | None = None
        self.early: dict[int, str] = {}

    def finish(self, text: str) -> None:
        clean = sanitize_text(text).strip()
        self.result.set_result(clean or TgMcpError("EMPTY_TRANSCRIPT", "Telegram returned no speech."))

    async def on_update(self, update: types.UpdateTranscribedAudio) -> None:
        if (
            self.result.done()
            or update.pending
            or update.msg_id != self.mid
            or entity_id(update.peer) != self.cid
        ):
            return
        if self.transcription_id is None:
            self.early[update.transcription_id] = update.text
        elif update.transcription_id == self.transcription_id:
            self.finish(update.text)

    async def start(self, ctx: AppContext, label: str, entity: Any, background: bool) -> None:
        # Register before the RPC. Telegram can send the final update before its pending response.
        try:
            self.client.add_event_handler(self.on_update, events.Raw(types=types.UpdateTranscribedAudio))
            # The worker already reserved a sync_media slot before revalidating the message.
            if not background:
                await ctx.floodgate.acquire(label, "media", peer_key=str(self.cid))
            reply = await self.client(functions.messages.TranscribeAudioRequest(peer=entity, msg_id=self.mid))
            self.transcription_id = reply.transcription_id
            if not reply.pending:
                self.finish(reply.text)
            elif reply.transcription_id in self.early:
                self.finish(self.early[reply.transcription_id])
        except Exception as exc:
            self.result.set_result(
                unwrap_error(
                    exc,
                    account=label,
                    category="sync_media" if background else "media",
                    floodgate=ctx.floodgate,
                )
            )
        finally:
            self.early.clear()


@asynccontextmanager
async def telegram_transcript(
    ctx: AppContext,
    label: str,
    client: Any,
    entity: Any,
    cid: int,
    mid: int,
    source: str | None,
    *,
    background: bool = False,
) -> AsyncGenerator[asyncio.Future[str | TgMcpError]]:
    key = label, cid, mid, source
    request: TelegramTranscript | None = ctx.telegram_transcripts.get(key)
    if request is None:
        request = ctx.telegram_transcripts[key] = TelegramTranscript(client, cid, mid)
    request.users += 1
    try:
        if request.rpc is None:
            request.rpc = asyncio.create_task(request.start(ctx, label, entity, background))
        # One reader's deadline must not cancel an RPC still needed by the worker.
        await asyncio.shield(request.rpc)
        yield request.result
    finally:
        request.users -= 1
        if not request.users:
            del ctx.telegram_transcripts[key]
            if request.rpc is not None and not request.rpc.done():
                request.rpc.cancel()
                await asyncio.gather(request.rpc, return_exceptions=True)
            request.client.remove_event_handler(request.on_update)


async def _request_voice(
    stack: AsyncExitStack,
    ctx: AppContext,
    label: str,
    client: Any,
    entity: Any,
    cid: int,
    targets: list[_Audio],
    budget: TranscriptBudget,
) -> None:
    requests: dict[int, asyncio.Future[str | TgMcpError]] = {}
    try:
        async with asyncio.timeout(budget.time_left()):
            for item, source in targets:
                mid = item["id"]
                future = await stack.enter_async_context(
                    telegram_transcript(ctx, label, client, entity, cid, mid, source)
                )
                requests[mid] = future
                if future.done() and isinstance(error := future.result(), TgMcpError):
                    if error.code in {"FLOOD_WAIT", "RATE_LIMITED", "PREMIUM_REQUIRED"}:
                        break
            await asyncio.wait(requests.values())
    except TimeoutError:
        pass
    for item, _ in targets:
        future = requests.get(item["id"])
        if future is None:
            item["transcript_skipped"] = "limit"
        elif not future.done():
            item["transcript_pending"] = True
        elif isinstance(result := future.result(), TgMcpError):
            item["transcript_error"] = result.code
        else:
            item["transcript"] = result
