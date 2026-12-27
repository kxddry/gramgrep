"""New-message event -> Telegram Premium -> mirror -> MCP reads and FTS."""

import asyncio
from dataclasses import replace
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock

import httpx
import pytest
from telethon import errors, events
from telethon.tl import functions
from telethon.tl import types as t

from tests.test_audit_fixes_media_write import _make_doc_msg
from tests.test_auto_stt import ENV
from tests.test_syncer import FakeRuntime
from tests.test_tools import FakePool, FakeTelegramClient, call_json
from tg_mcp import auto_stt
from tg_mcp.config import load_config
from tg_mcp.security import ChatAccessPolicy
from tg_mcp.server import build_server
from tg_mcp.tools import message_transcripts


class PremiumClient(FakeTelegramClient):
    def __init__(self, account):
        super().__init__()
        self.handlers = []
        self.requested = asyncio.Event()
        self.transcribe = AsyncMock(
            return_value=t.messages.TranscribedAudio(42, f"  mirror\u202e {account} ")
        )
        self.entities[101] = t.User(101)
        self.entities[102] = SimpleNamespace(id=102, title="Forum", forum=True)

    def add_event_handler(self, cb, builder):
        assert isinstance(builder, events.Raw)
        self.handlers.append(cb)

    def remove_event_handler(self, cb):
        self.handlers.remove(cb)

    async def __call__(self, request):
        if isinstance(request, functions.messages.TranscribeAudioRequest):
            self.requested.set()
            return await self.transcribe(request)
        return await super().__call__(request)


def recording(*, video=False, topic=None):
    attr = (
        t.DocumentAttributeVideo(6, 384, 384, round_message=True)
        if video
        else t.DocumentAttributeAudio(5, voice=True)
    )
    msg = _make_doc_msg(
        7,
        102 if topic else 101,
        mime_type="video/mp4" if video else "audio/ogg",
        size=5,
        extra_attrs=[attr],
        topic_id=topic,
    )
    msg.out = False
    msg.media.document.id = 2345
    return msg


@pytest.fixture
async def premium(tmp_path, monkeypatch):
    cfg = load_config(
        environ=dict(
            ENV,
            TELEGRAM_SESSION_NAME_TEAM="team",
            TELEGRAM_SESSION_NAME_OTHER="other",
            TG_DATA_DIR=str(tmp_path),
            TG_MIRROR_AUTO_STT_PROVIDER="telegram",
            TG_MIRROR_AUTO_STT="main:*,team:*",
        )
    )
    server, ctx = build_server(replace(cfg, webhooks=None))
    runtimes = {ac.label: FakeRuntime(ac, PremiumClient(ac.label)) for ac in cfg.accounts}
    client = runtimes["main"].client
    ctx.pool = FakePool(client)

    async def acquire(account):
        rt = runtimes[account or "main"]
        return rt.config.label, rt.client, rt

    ctx.pool.ensure_connected = acquire
    # A configured key must not affect any success, skip, cancellation or error path.
    http = Mock(side_effect=AssertionError("external HTTP"))
    provider = AsyncMock(side_effect=AssertionError("external STT"))
    monkeypatch.setattr(httpx, "AsyncClient", http)
    monkeypatch.setattr(auto_stt, "transcribe_media", provider)
    await ctx.syncer.start()
    worker = ctx.syncer.auto_stt

    async def emit(msg, *, account="main", kind="new", wait=True):
        rt = runtimes[account]
        rt.client.messages_by_chat[msg.chat_id] = [msg]
        event = SimpleNamespace(message=msg, chat=rt.client.entities[msg.chat_id], chat_id=msg.chat_id)
        await ctx.syncer._handle_message_event(rt, event, kind=kind)
        if wait and account in worker.queues:
            await asyncio.wait_for(worker.queues[account].join(), 2)

    try:
        yield server, ctx, client, runtimes, worker, emit
    finally:
        await ctx.syncer.stop()
        ctx.mirror.close()
        http.assert_not_called()
        provider.assert_not_called()
        assert not ctx.telegram_transcripts
        for rt in runtimes.values():
            assert not rt.client.handlers
            assert not any(name == "download_media" for name, _ in rt.client.calls)


@pytest.mark.parametrize("video", [False, True])
async def test_live_to_read_and_fts_without_on_read(premium, video):
    server, ctx, client, runtimes, worker, emit = premium
    msg = recording(video=video)
    assert ctx.config.transcribe.configured and not ctx.config.telegram_voice_enabled
    ctx.mirror.save_transcript("main", 101, 7, "old", "obsolete", source_id="document:8")
    await emit(msg, account="other")
    await emit(msg, account="team")
    await emit(msg)
    await emit(msg)
    assert worker.completed == 2 and worker.cached == 1
    assert client.transcribe.await_count == 1
    assert not runtimes["other"].client.calls and not runtimes["other"].client.transcribe.called
    assert ctx.mirror.get_transcript("other", 101, 7) is None
    for label in ("main", "team"):
        args = {"account": label, "chat": 101, "ids": [7], "include": ["transcript_source"]}
        item = (await call_json(server, "messages", args))["data"]["messages"][0]
        assert item["transcript"] == f"mirror {label}" and item["transcript_source"] == "telegram"
        assert item["media"]["type"] == ("video_note" if video else "voice")
        result = await call_json(
            server, "media", {"action": "transcribe", "account": label, "chat": 101, "msg_id": 7}
        )
        assert result["data"]["cached"] and result["data"]["transcript"] == item["transcript"]
    hits = await call_json(
        server,
        "sql",
        {
            "sql": """
        SELECT t.account, t.chat_id, t.msg_id, t.origin, t.source_id
        FROM transcripts_fts f JOIN transcripts t ON f.rowid=t.rowid
        JOIN messages m USING(account, chat_id, msg_id)
        WHERE transcripts_fts MATCH ? AND m.is_deleted=0
        ORDER BY t.account""",
            "params": ["mirror"],
        },
    )
    assert hits["data"]["rows"] == [
        [label, 101, 7, "telegram", "document:2345"] for label in ("main", "team")
    ]
    assert client.transcribe.await_count == 1
    assert not ctx.audit.path.exists()


@pytest.mark.parametrize(
    "case",
    [
        "out",
        "edit",
        "ephemeral",
        "auto_delete",
        "music",
        "plain_video",
        "free",
        "denied",
        "changed",
        "ttl_on_fetch",
        "wrong_peer",
    ],
)
async def test_no_request_for_ineligible_recordings(premium, case, monkeypatch):
    _, ctx, client, runtimes, worker, emit = premium
    msg = recording(video=case == "plain_video", topic=7)
    if case == "out":
        msg.out = True
    if case == "ephemeral":
        msg.media.ttl_seconds = 2**31 - 1
    if case == "auto_delete":
        msg.ttl_period = 3600
    if case == "music":
        msg.media.document.attributes[0].voice = False
    if case == "plain_video":
        msg.media.document.attributes[0].round_message = False
    if case == "free":
        runtimes["main"].is_premium = False
    if case == "denied":
        ctx.policy = ChatAccessPolicy(["102:8"])
    if case in {"changed", "ttl_on_fetch", "wrong_peer"}:
        live = recording(topic=7)
        if case == "changed":
            live.media.document.id += 1
        elif case == "ttl_on_fetch":
            live.media.ttl_seconds = 10
        else:
            live.peer_id = t.PeerUser(103)
        monkeypatch.setattr(client, "get_messages", AsyncMock(return_value=live))
    await emit(msg, kind="edit" if case == "edit" else "new")
    assert not client.transcribe.called and not worker.completed
    assert ctx.mirror.get_transcript("main", 102, 7) is None
    if case == "free":
        assert worker.last_error == "PREMIUM_REQUIRED"


@pytest.mark.parametrize("reason", ["empty", "rpc", "expired", "pending"])
async def test_failures_have_no_fallback_or_partial_cache(premium, monkeypatch, reason):
    _, ctx, client, _, worker, emit = premium
    if reason == "rpc":
        client.transcribe.side_effect = errors.MessageIdInvalidError(request=None)
    elif reason == "expired":
        client.transcribe.side_effect = errors.PremiumAccountRequiredError(request=None)
    elif reason == "empty":
        client.transcribe.return_value = t.messages.TranscribedAudio(42, " ")
    else:
        monkeypatch.setattr(auto_stt, "_TELEGRAM_TIMEOUT", 0.1)
        client.transcribe.return_value = t.messages.TranscribedAudio(42, "partial", pending=True)
    await emit(recording(video=True))
    assert worker.failed == 1 and not worker.completed and not client.handlers
    assert (
        worker.last_error
        == {
            "empty": "EMPTY_TRANSCRIPT",
            "rpc": "TELEGRAM_RPC_ERROR",
            "expired": "PREMIUM_REQUIRED",
            "pending": "TIMEOUT",
        }[reason]
    )
    assert not ctx.mirror.get_transcript("main", 101, 7)


async def test_pending_shared_with_on_read_and_scoped_to_account(premium, monkeypatch):
    server, ctx, client, _, worker, emit = premium
    ctx.config = replace(ctx.config, transcribe=replace(ctx.config.transcribe, telegram_on_read=True))
    monkeypatch.setattr(message_transcripts, "_WAIT_SECONDS", 0.05)
    client.transcribe.return_value = t.messages.TranscribedAudio(42, "partial", pending=True)
    msg = recording()
    await emit(msg, wait=False)
    await asyncio.wait_for(client.requested.wait(), 2)
    await emit(msg, wait=False)
    await emit(msg, account="team")
    read = await call_json(server, "messages", {"chat": 101, "ids": [7]})
    assert read["data"]["messages"][0]["transcript_pending"] and "partial" not in str(read)
    assert client.transcribe.await_count == 1 and len(client.handlers) == 1
    assert ctx.mirror.get_transcript("main", 101, 7) is None
    for peer, mid, tid, partial in [
        (101, 7, 43, False),
        (102, 7, 42, False),
        (101, 6, 42, False),
        (101, 7, 42, True),
    ]:
        await client.handlers[0](
            t.UpdateTranscribedAudio(t.PeerUser(peer), mid, tid, "wrong", pending=partial)
        )
    await client.handlers[0](t.UpdateTranscribedAudio(t.PeerUser(101), 7, 42, "final"))
    await asyncio.wait_for(worker.queues["main"].join(), 2)
    assert not client.handlers
    assert ctx.mirror.get_transcript("main", 101, 7)["text"] == "final"
    assert ctx.mirror.get_transcript("team", 101, 7)["text"] == "mirror team"


@pytest.mark.parametrize("change", ["delete", "replace", "move", "policy", "denied_topic"])
async def test_late_update_cannot_restore_changed_message(premium, change):
    _, ctx, client, runtimes, worker, emit = premium
    client.transcribe.return_value = t.messages.TranscribedAudio(42, "partial", pending=True)
    msg = recording(topic=7)
    if change == "denied_topic":
        ctx.policy = ctx.syncer._policy = ChatAccessPolicy(["102:7"])
    await emit(msg, wait=False)
    await asyncio.wait_for(client.requested.wait(), 2)
    if change == "delete":
        await ctx.syncer._handle_delete_event(runtimes["main"], SimpleNamespace(chat_id=102, deleted_ids=[7]))
    elif change == "policy":
        ctx.policy = ChatAccessPolicy(["102:8"])
    else:
        edited = recording(topic=8 if change in {"move", "denied_topic"} else 7)
        if change == "replace":
            edited.media.document.id += 1
        await emit(edited, kind="edit", wait=False)
    await client.handlers[0](t.UpdateTranscribedAudio(t.PeerUser(102), 7, 42, "obsolete"))
    await asyncio.wait_for(worker.queues["main"].join(), 2)
    assert not ctx.mirror.get_transcript("main", 102, 7)
    assert worker.failed == 1 and not worker.completed


async def test_flood_wait_defers_only_affected_account(premium):
    _, ctx, client, _, worker, emit = premium
    client.transcribe.side_effect = [
        errors.FloodWaitError(request=None, capture=1),
        t.messages.TranscribedAudio(42, "done"),
    ]
    await emit(recording(), wait=False)
    await asyncio.wait_for(client.requested.wait(), 2)
    assert ctx.floodgate.snapshot("main", "media").remaining == 0
    await emit(recording(), account="team")
    assert worker.deferred == 1
    assert worker.completed == 1 and client.transcribe.await_count == 1
    await asyncio.wait_for(worker.queues["main"].join(), 3)
    assert client.transcribe.await_count == 2 and worker.completed == 2 and not worker.failed


async def wait_for_shared_request(ctx):
    async with asyncio.timeout(2):
        while not any(r.users == 2 for r in ctx.telegram_transcripts.values()):
            await asyncio.sleep(0)


async def test_read_deadline_does_not_cancel_worker_rpc(premium, monkeypatch):
    server, ctx, client, _, worker, emit = premium
    ctx.config = replace(ctx.config, transcribe=replace(ctx.config.transcribe, telegram_on_read=True))
    monkeypatch.setattr(message_transcripts, "_WAIT_SECONDS", 0.3)
    release = asyncio.Event()

    async def delayed(request):
        await release.wait()
        return t.messages.TranscribedAudio(42, "accepted")

    client.transcribe.side_effect = delayed
    msg = recording()
    client.messages_by_chat[101] = [msg]
    read = asyncio.create_task(call_json(server, "messages", {"chat": 101, "ids": [7]}))
    await asyncio.wait_for(client.requested.wait(), 2)
    await emit(msg, wait=False)
    await wait_for_shared_request(ctx)
    assert "transcript" not in (await read)["data"]["messages"][0]
    release.set()
    await asyncio.wait_for(worker.queues["main"].join(), 2)
    assert worker.completed == 1 and client.transcribe.await_count == 1
    assert ctx.mirror.get_transcript("main", 101, 7)["text"] == "accepted"


@pytest.mark.parametrize("deleted", [True, False])
async def test_shared_read_rejects_late_result(premium, deleted):
    server, ctx, client, runtimes, worker, emit = premium
    ctx.config = replace(ctx.config, transcribe=replace(ctx.config.transcribe, telegram_on_read=True))
    client.transcribe.return_value = t.messages.TranscribedAudio(42, "partial", pending=True)
    await emit(recording(), wait=False)
    await asyncio.wait_for(client.requested.wait(), 2)
    read = asyncio.create_task(call_json(server, "messages", {"chat": 101, "ids": [7]}))
    await wait_for_shared_request(ctx)
    if deleted:
        await ctx.syncer._handle_delete_event(runtimes["main"], SimpleNamespace(chat_id=101, deleted_ids=[7]))
    else:
        edited = recording()
        edited.media.document.id = 9876
        await emit(edited, kind="edit", wait=False)
        ctx.mirror.save_transcript(
            "main",
            101,
            7,
            "whisper-1",
            "replacement",
            source_id="document:9876",
            segments=[dict(start=0, end=1, text="replacement")],
        )
    await client.handlers[0](t.UpdateTranscribedAudio(t.PeerUser(101), 7, 42, "obsolete"))
    result = (await read)["data"]["messages"][0]
    assert "transcript" not in result and result["transcript_error"] == "MESSAGE_CHANGED"
    await asyncio.wait_for(worker.queues["main"].join(), 2)
    saved = ctx.mirror.get_transcript("main", 101, 7)
    if deleted:
        assert saved is None
    else:
        assert saved["source_id"] == "document:9876" and saved["segments"][0]["text"] == "replacement"


async def test_read_finishes_during_background_validation(premium, monkeypatch):
    server, ctx, client, _, worker, emit = premium
    ctx.config = replace(ctx.config, transcribe=replace(ctx.config.transcribe, telegram_on_read=True))
    get_messages = client.get_messages

    async def intercept(entity, ids):
        if isinstance(ids, int):
            await call_json(server, "messages", {"chat": 101, "ids": [7]})
        return await get_messages(entity, ids=ids)

    monkeypatch.setattr(client, "get_messages", intercept)
    await emit(recording())
    assert client.transcribe.await_count == 1 and worker.cached == 1
    assert ctx.mirror.get_transcript("main", 101, 7)["text"] == "mirror main"


async def test_edited_document_removes_stale_fts_hit(premium):
    server, ctx, client, _, _, emit = premium
    await emit(recording())
    edited = recording()
    edited.media.document.id += 1
    await emit(edited, kind="edit")
    assert not ctx.mirror.get_transcript("main", 101, 7)
    result = await call_json(
        server, "sql", {"sql": "SELECT rowid FROM transcripts_fts WHERE transcripts_fts MATCH 'mirror'"}
    )
    assert result["data"]["rows"] == [] and client.transcribe.await_count == 1


@pytest.mark.parametrize("change", ["topic", "ttl", "source"])
async def test_history_in_flight_cannot_restore_revoked_recording(premium, change):
    server, ctx, client, _, worker, emit = premium
    ctx.config = replace(ctx.config, transcribe=replace(ctx.config.transcribe, telegram_on_read=True))
    ctx.policy = ctx.syncer._policy = ChatAccessPolicy(["102:7"])
    client.transcribe.return_value = t.messages.TranscribedAudio(42, "partial", pending=True)
    await emit(recording(topic=7), wait=False)
    await asyncio.wait_for(client.requested.wait(), 2)

    async def get_stats(*args, **kwargs):
        # The batch already contains the old message while the stats RPC runs.
        edit = recording(topic=8 if change == "topic" else 7)
        if change == "ttl":
            edit.ttl_period = 60
        if change == "source":
            edit.media.document.id = 99
        await emit(edit, kind="edit", wait=False)
        if change == "source":
            ctx.mirror.save_transcript(
                "main",
                102,
                7,
                "whisper-1",
                "replacement",
                source_id="document:99",
                segments=[dict(start=0, end=1, text="replacement")],
            )
        return SimpleNamespace()

    client.get_stats = AsyncMock(side_effect=get_stats)
    read = await call_json(server, "messages", {"chat": 102, "topic_id": 7, "ids": [7], "include": ["stats"]})
    client.get_stats.assert_awaited_once()
    assert read["data"]["messages"][0]["transcript_error"] == "MESSAGE_CHANGED"
    await client.handlers[0](t.UpdateTranscribedAudio(t.PeerUser(102), 7, 42, "obsolete"))
    await asyncio.wait_for(worker.queues["main"].join(), 2)
    assert worker.last_error == "MESSAGE_CHANGED"
    saved = ctx.mirror.get_transcript("main", 102, 7)
    if change == "source":
        assert saved["source_id"] == "document:99" and saved["segments"][0]["text"] == "replacement"
    else:
        assert saved is None
