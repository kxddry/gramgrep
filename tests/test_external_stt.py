"""Exercise the actual multipart encoder and MCP boundary without a paid request."""

import asyncio
import time
from dataclasses import replace
from functools import partial
from types import SimpleNamespace
from unittest.mock import AsyncMock

import httpx
import pytest
from telethon.tl import types as t

from tests.test_audit_fixes_media_write import _make_doc_msg
from tests.test_auto_stt import ENV
from tests.test_motion import make_video
from tests.test_syncer import FakeRuntime
from tests.test_tools import FakePool, FakeTelegramClient, call_json, make_env
from tests.test_video_sampling import video_tools
from tg_mcp.config import load_config
from tg_mcp.models import TgMcpError
from tg_mcp.security import ChatAccessPolicy
from tg_mcp.server import build_server
from tg_mcp.syncer import _msg_to_mirror_row
from tg_mcp.tools.media_tools import transcribe_media


@pytest.mark.parametrize(
    "provider,scope",
    [("telegram", "main:101"), ("external", ""), ("external", "main:102"), ("external", "main:101:7")],
)
async def test_key_cannot_authorize_an_automatic_upload(tmp_path, monkeypatch, provider, scope):
    _, ctx, client = make_env(tmp_path, transcribe_api_key="test-key")
    ctx.config = load_config(
        environ=dict(ENV, TG_MIRROR_AUTO_STT_PROVIDER=provider, TG_MIRROR_AUTO_STT=scope)
    )
    msg = _make_doc_msg(
        20, 101, mime_type="audio/ogg", size=5, extra_attrs=[t.DocumentAttributeAudio(5, voice=True)]
    )
    client.media_bytes[20] = b"OggS1"
    monkeypatch.setattr(httpx, "AsyncClient", lambda **kwargs: pytest.fail("Unexpected external client"))
    try:
        with pytest.raises(TgMcpError) as error:
            await transcribe_media(ctx, client, "main", 101, 20, msg, {"type": "voice"}, automatic=True)
        assert error.value.code == "TRANSCRIBE_UNCONFIGURED"
        assert not client.calls
    finally:
        ctx.mirror.close()


@pytest.mark.parametrize(
    "change,code",
    [
        ("already_deleted", "MESSAGE_CHANGED"),
        ("deleted", "MESSAGE_CHANGED"),
        ("source", "MESSAGE_CHANGED"),
        ("topic", "MESSAGE_CHANGED"),
        ("ttl", "MESSAGE_CHANGED"),
        ("policy", "TOPIC_ACCESS_DENIED"),
        ("provider", "TRANSCRIBE_UNCONFIGURED"),
        ("scope", "TRANSCRIBE_UNCONFIGURED"),
    ],
)
async def test_external_upload_rechecks_the_recording_after_download(tmp_path, monkeypatch, change, code):
    _, ctx, client = make_env(tmp_path, transcribe_api_key="test-key")
    cfg = replace(ctx.config.transcribe, auto_chats=frozenset({("main", 101, 7)}))
    ctx.config = replace(ctx.config, transcribe=cfg)
    ctx.policy = ChatAccessPolicy(["@forum:7"])
    msg = _make_doc_msg(
        20,
        101,
        mime_type="audio/ogg",
        size=5,
        extra_attrs=[t.DocumentAttributeAudio(5, voice=True)],
        topic_id=7,
    )
    msg.out = False
    original = _msg_to_mirror_row("main", msg, is_forum=True)
    ctx.mirror.upsert_messages("main", [original])
    started = time.monotonic()
    if change == "already_deleted":
        ctx.mirror.mark_messages_deleted("main", 101, [20])

    async def download(*args, **kwargs):
        if change == "deleted":
            ctx.mirror.mark_messages_deleted("main", 101, [20])
        elif change == "policy":
            ctx.policy = ChatAccessPolicy(["@forum:8"])
        elif change == "provider":
            ctx.config = replace(ctx.config, transcribe=replace(cfg, auto_provider="telegram"))
        elif change == "scope":
            ctx.config = replace(ctx.config, transcribe=replace(cfg, auto_chats=frozenset()))
        else:
            if change == "source":
                msg.media.document.id = 21
            elif change == "topic":
                msg.reply_to.reply_to_top_id = msg.reply_to.reply_to_msg_id = 8
            elif change == "ttl":
                msg.media.ttl_seconds = 30
            ctx.mirror.upsert_messages(
                "main", [_msg_to_mirror_row("main", msg, is_forum=True)], live_edit=True
            )
            # A slower history call still holds the old file, topic and expiration state.
            ctx.mirror.upsert_messages("main", [original], snapshot_started=started)
        return b"OggS1"

    post = AsyncMock(return_value=httpx.Response(200, json={"text": "unexpected"}))
    monkeypatch.setattr(httpx.AsyncClient, "post", post)
    monkeypatch.setattr(client, "download_media", AsyncMock(side_effect=download))
    try:
        with pytest.raises(TgMcpError) as error:
            await transcribe_media(
                ctx,
                client,
                "main",
                101,
                20,
                msg,
                {"type": "voice"},
                automatic=True,
                topic_id=7,
                username="forum",
            )
        assert error.value.code == code
        assert client.download_media.await_count == (0 if change == "already_deleted" else 1)
        post.assert_not_called()
        assert ctx.mirror.get_transcript("main", 101, 20) is None
    finally:
        ctx.mirror.close()


@pytest.mark.parametrize("video", [False, pytest.param(True, marks=video_tools)])
async def test_openai_live_event_and_concurrent_manual_call(tmp_path, monkeypatch, video):
    model = "gpt-transcribe" if video else "gpt-4o-transcribe-diarize"
    cfg = load_config(
        environ=dict(
            ENV,
            TG_DATA_DIR=str(tmp_path),
            TG_MIRROR_AUTO_STT_PROVIDER="external",
            TG_MIRROR_AUTO_STT="main:101:7" if video else "main:101",
            TELEGRAM_TRANSCRIBE_OPENAI_MODEL=model,
        )
    )
    server, ctx = build_server(replace(cfg, webhooks=None))
    client = FakeTelegramClient()
    ctx.pool = FakePool(client)
    runtime = FakeRuntime(cfg.accounts[0], client, is_premium=False)
    client.entities[101] = SimpleNamespace(id=101, title="Forum", forum=True) if video else t.User(101)
    if video:
        clip = tmp_path / "round.mp4"
        make_video(clip, 2, "192x192", audio=True)
        client.media_bytes[20] = clip.read_bytes()
        attrs = [t.DocumentAttributeVideo(2, 192, 192, round_message=True)]
    else:
        client.media_bytes[20] = b"OggS-voice"
        attrs = [t.DocumentAttributeAudio(45, voice=True)]
    msg = _make_doc_msg(
        20,
        101,
        mime_type="video/mp4" if video else "audio/ogg",
        filename="round.mp4" if video else "voice.oga",
        size=len(client.media_bytes[20]),
        extra_attrs=attrs,
        topic_id=7 if video else None,
    )
    msg.out = False
    client.messages_by_chat[101] = [msg]
    uploads = []
    uploading = asyncio.Event()
    manual_fetch = asyncio.Event()
    segment = {"start": 0.0, "end": 1.0, "text": "Hi", "speaker": "A"}

    async def accept(request):
        uploads.append(request)
        uploading.set()
        await manual_fetch.wait()
        return httpx.Response(200, json={"text": "Hi"} if video else {"text": "A: Hi", "segments": [segment]})

    monkeypatch.setattr(
        httpx, "AsyncClient", partial(httpx.AsyncClient, transport=httpx.MockTransport(accept))
    )
    await ctx.syncer.start()
    try:
        async with asyncio.timeout(10):
            event = SimpleNamespace(message=msg, chat=client.entities[101], chat_id=101)
            await ctx.syncer._handle_message_event(runtime, event, kind="new")
            await uploading.wait()
            get_messages = client.get_messages

            async def fetch(*args, **kwargs):
                manual_fetch.set()
                return await get_messages(*args, **kwargs)

            monkeypatch.setattr(client, "get_messages", fetch)
            target = dict(action="transcribe", chat=101, msg_id=20)
            result = (await call_json(server, "media", target))["data"]
            await ctx.syncer.auto_stt.queues["main"].join()
        assert result["cached"] and result["model"] == model
        assert "segments" not in result
        assert sum(name == "download_media" for name, _ in client.calls) == 1
        row = ctx.mirror.get_transcript("main", 101, 20)
        assert row["source_id"] == "document:20" and row["origin"] == "external"
        assert row["text"] == result["transcript"]
        (request,) = uploads
        assert request.method == "POST" and request.url == "https://api.openai.com/v1/audio/transcriptions"
        assert request.headers["authorization"] == "Bearer test-key"
        assert request.headers["content-type"].startswith("multipart/form-data; boundary=")
        body = request.content
        assert f'name="model"\r\n\r\n{model}\r\n'.encode() in body
        if video:
            assert b'filename="speech.mp3"\r\nContent-Type: audio/mpeg' in body
            assert client.media_bytes[20] not in body and b'name="response_format"' not in body
        else:
            assert b'filename="audio.ogg"\r\nContent-Type: audio/ogg\r\n\r\nOggS-voice' in body
            assert b'name="chunking_strategy"\r\n\r\nauto' in body
            assert b'name="response_format"\r\n\r\ndiarized_json' in body
            assert b"timestamp_granularities" not in body
            timed = (await call_json(server, "media", dict(target, timestamps=True)))["data"]
            assert timed["cached"] and timed["segments"] == [segment]
        assert len(uploads) == 1
        forced = (await call_json(server, "media", dict(target, force=True)))["data"]
        assert not forced["cached"] and len(uploads) == 2
        assert uploads[-1].url == request.url
    finally:
        await ctx.syncer.stop()
        ctx.close_decoder()
        ctx.mirror.close()
