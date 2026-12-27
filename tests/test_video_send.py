"""MCP send through Telethon's real media builder, with no network or user sessions."""

import asyncio
import io
import json
import os
import shutil
import subprocess
from datetime import UTC, datetime
from pathlib import Path
from types import MethodType, SimpleNamespace

import httpx
import pytest
from PIL import Image
from telethon.client.uploads import UploadMethods
from telethon.tl import functions as fn
from telethon.tl import types as t

from tests.test_audit_fixes_read import _install_hooked_client
from tests.test_e2e_server import BASE_URL, call_tool_json, make_e2e_config
from tests.test_tools import call_json, make_env
from tg_mcp import uploads, video_upload
from tg_mcp.tools import upload_media
from tg_mcp.transport import create_http_app
from tg_mcp.video_upload import VideoUpload, prepare_video


@pytest.fixture
async def wire(tmp_path):
    server, ctx, _ = make_env(tmp_path)
    state = SimpleNamespace(
        server=server,
        ctx=ctx,
        root=ctx.sandbox.roots[0],
        requests=[],
        parts=[],
        documents={},
        response="full",
        mismatch=False,
        stop=asyncio.Event(),
        started=asyncio.Event(),
        returned=asyncio.Event(),
    )
    state.stop.set()

    async def upload(fp, *, file_name=None, progress_callback=None, **kwargs):
        state.stream = fp
        state.parts.append((file_name or fp.name, fp.read()))
        if progress_callback:
            progress_callback(len(state.parts[-1][1]), len(state.parts[-1][1]))
        state.started.set()
        try:
            await state.stop.wait()
        finally:
            state.returned.set()
        return t.InputFile(len(state.parts), 1, file_name or fp.name, "test")

    async def rpc(req, default):
        assert bytes(req)
        state.requests.append(req)
        if isinstance(req, fn.messages.SendMultiMediaRequest):
            updates = []
            for i, item in reversed(list(enumerate(req.multi_media))):
                if state.response == "incomplete" and i:
                    continue
                updates.append(t.UpdateMessageID(i + 11, item.random_id))
                if state.response != "ids":
                    reply = state.documents[item.media.id.id]
                    if state.response == "different" and i:
                        reply.document.attributes.append(t.DocumentAttributeAnimated())
                    msg = t.Message(i + 11, t.PeerUser(101), datetime.now(UTC), media=reply, out=True)
                    updates.append(t.UpdateNewMessage(msg, 1, 1))
            return SimpleNamespace(updates=updates)
        assert isinstance(req, (fn.messages.UploadMediaRequest, fn.messages.SendMediaRequest))
        media = req.media
        attrs = [t.DocumentAttributeVideo(0, 1, 1)] if state.mismatch else media.attributes
        result = t.MessageMediaDocument(
            document=t.Document(media.file.id, 9, b"ref", datetime.now(UTC), media.mime_type, 123, 1, attrs)
        )
        if isinstance(req, fn.messages.UploadMediaRequest):
            state.documents[result.document.id] = result
            return result
        if state.response == "ids":
            return SimpleNamespace(updates=[t.UpdateMessageID(11, req.random_id)])
        if state.response == "timeout":
            raise TimeoutError
        return SimpleNamespace(id=11, media=result)

    client = state.client = _install_hooked_client(ctx, rpc)
    client.entities[101] = t.User(101, access_hash=111)
    client.entities[102] = t.User(102, access_hash=222)
    client.upload_file = upload
    client._file_to_media = MethodType(UploadMethods._file_to_media, client)
    try:
        yield state
    finally:
        await ctx.uploads.close()
        ctx.mirror.close()


def _clip(dest, *, audio=False, fast=True):
    if not shutil.which("ffmpeg") or not shutil.which("ffprobe"):
        pytest.skip("needs ffmpeg and ffprobe")
    if b"libx264 " not in subprocess.check_output(["ffmpeg", "-v", "error", "-encoders"]):
        pytest.skip("needs libx264")
    subprocess.run(
        [
            "ffmpeg",
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=240x320:r=8:d=1.75",
            *(["-f", "lavfi", "-i", "sine=duration=1.75", "-c:a", "aac"] if audio else []),
            "-c:v",
            "libx264",
            "-threads",
            "1",
            *(["-movflags", "+faststart"] if fast else []),
            str(dest),
        ],
        check=True,
        timeout=15,
    )
    return dest


@pytest.mark.parametrize("audio", [False, True])
async def test_real_mp4_metadata_thumb_and_wire_name(wire, audio):
    clip = _clip(wire.root / "Видео.MP4", audio=audio)
    result = await call_json(wire.server, "send", {"chat": 101, "file_path": str(clip)})
    assert result["ok"] and result["data"]["sent"], result
    assert result["data"]["videos"][0]["verified"]
    (req,) = wire.requests
    media = req.media
    assert media.mime_type == "video/mp4" and media.nosound_video and not media.force_file
    (attr,) = [a for a in media.attributes if isinstance(a, t.DocumentAttributeVideo)]
    assert (attr.w, attr.h, attr.duration) == (240, 320, 1.75)
    assert attr.supports_streaming and bool(attr.nosound) == (not audio)
    assert media.file.name == clip.name and wire.parts[0] == (clip.name, clip.read_bytes())
    assert media.thumb.name.endswith(".jpg")
    with Image.open(io.BytesIO(wire.parts[1][1])) as preview:
        assert preview.format == "JPEG" and max(preview.size) <= 320
    assert str(wire.root) not in wire.ctx.audit.path.read_text()


async def test_rotated_video_uses_display_dimensions_and_checked_descriptor(wire):
    src = _clip(wire.root / "original.mp4")
    dest = wire.root / "rotated.mp4"
    rotation_flag = b"-display_rotation" in subprocess.check_output(["ffmpeg", "-hide_banner", "-h", "full"])
    subprocess.run(
        [
            "ffmpeg",
            "-nostdin",
            "-v",
            "error",
            *(["-display_rotation:v:0", "90"] if rotation_flag else []),
            "-i",
            str(src),
            "-map",
            "0",
            "-c",
            "copy",
            *([] if rotation_flag else ["-metadata:s:v:0", "rotate=90"]),
            "-movflags",
            "+faststart",
            str(dest),
        ],
        check=True,
        timeout=10,
    )
    original = dest.read_bytes()
    with wire.ctx.sandbox.open_upload(dest) as fp:
        if os.name != "nt":
            dest.unlink()
            dest.write_bytes(b"replacement")
        fp.read(8)
        result = await prepare_video(fp)
        assert (result.attribute.w, result.attribute.h) == (320, 240)
        assert fp.tell() == 0 and fp.read() == original


async def test_album_preflight_order_and_silent_video(wire):
    first = _clip(wire.root / "first.mp4", audio=True)
    other = wire.root / "second.mp4"
    other.write_bytes(b"#EXTM3U\nhttps://invalid.invalid/media.ts")
    args = {"chat": 101, "file_paths": [str(first), str(other)], "text": "caption", "silent": True}
    rejected = await call_json(wire.server, "send", args)
    assert rejected["error"]["code"] == "VIDEO_UNSUPPORTED"
    assert rejected["error"]["detail"] == {"sent": False, "file_index": 2}
    assert not wire.parts and not wire.requests
    other.unlink()
    _clip(other, fast=False)
    response = await call_json(wire.server, "send", args)
    data = response["data"]
    assert data["message_ids"] == [11, 12] and data["album_size"] == 2
    assert [v["streaming"] for v in data["videos"]] == [True, False]
    assert [v["has_audio"] for v in data["videos"]] == [True, False]
    assert all(v["verified"] for v in data["videos"])
    a, b, group = wire.requests
    assert a.media.nosound_video and b.media.nosound_video
    assert isinstance(group, fn.messages.SendMultiMediaRequest) and group.silent
    assert [i.message for i in group.multi_media] == ["caption", ""]
    assert all(isinstance(i.media, t.InputMediaDocument) for i in group.multi_media)


@pytest.fixture
def synthetic(wire, monkeypatch):
    async def probe(fp):
        return VideoUpload(fp.name, "video/mp4", t.DocumentAttributeVideo(2.5, 720, 1280), None)

    monkeypatch.setattr(upload_media, "prepare_video", probe)
    clip = wire.root / "tiny.mp4"
    clip.write_bytes(b"contents")
    return {"chat": 101, "file_path": str(clip)}


async def test_metadata_mismatch_distinguishes_committed_send_from_staged_album(wire, synthetic):
    wire.mismatch = True
    reply = await call_json(wire.server, "send", synthetic)
    assert reply["data"]["sent"] and reply["data"]["message_id"] == 11
    assert reply["data"]["warning"] and not reply["data"]["videos"][0]["verified"]
    assert reply["data"]["videos"][0]["telegram"]["width"] == 1
    album = await call_json(wire.server, "send", {"chat": 101, "file_paths": [synthetic["file_path"]] * 2})
    assert album["error"]["code"] == "VIDEO_MISMATCH"
    assert album["error"]["detail"]["sent"] is False
    assert [type(r) for r in wire.requests] == [fn.messages.SendMediaRequest, fn.messages.UploadMediaRequest]


async def test_unavailable_probe_fails_closed_document_is_explicit(wire, monkeypatch):
    clip = wire.root / "clip.mp4"
    clip.write_bytes(b"unchanged")
    args = {"chat": 101, "file_path": str(clip)}
    monkeypatch.setattr(video_upload.shutil, "which", lambda _: None)
    failure = await call_json(wire.server, "send", args)
    assert failure["error"]["code"] == "VIDEO_UNAVAILABLE" and not wire.parts
    voice = await call_json(wire.server, "send", dict(args, voice_note=True))
    assert voice["error"]["code"] == "INVALID_ARGUMENT" and not wire.parts
    doc = await call_json(wire.server, "send", dict(args, file_mode="document"))
    assert doc["data"]["sent"] and wire.parts == [("clip.mp4", b"unchanged")]
    assert wire.requests[0].media.force_file
    assert not any(isinstance(a, t.DocumentAttributeVideo) for a in wire.requests[0].media.attributes)


@pytest.mark.parametrize("response", ["incomplete", "different", "ids"])
async def test_album_delivery_is_distinct_from_staging(wire, synthetic, response):
    wire.response = response
    args = {"chat": 101, "file_paths": [synthetic["file_path"]] * 2}
    result = await call_json(wire.server, "send", args)
    if response == "incomplete":
        assert result["error"]["code"] == "SEND_UNCONFIRMED"
        assert result["error"]["detail"]["message_ids"] == [11]
    else:
        data = result["data"]
        assert data["message_ids"] == [11, 12] and data["sent"]
        if response == "different":
            assert [v["verified"] for v in data["videos"]] == [True, False]
            assert data["warning"]
        else:
            assert all(v["verified"] is None for v in data["videos"])
            assert "warning" not in data
    assert len(wire.requests) == 3


async def test_single_id_without_metadata_is_inconclusive(wire, synthetic):
    wire.response = "ids"
    data = (await call_json(wire.server, "send", synthetic))["data"]
    assert data["sent"] and data["videos"][0]["verified"] is None and "warning" not in data


async def test_uncertain_delivery_does_not_repeat_or_clear_draft(wire, synthetic):
    wire.response = "timeout"
    result = await call_json(wire.server, "send", dict(synthetic, clear_draft=True))
    assert result["error"]["code"] == "SEND_UNCONFIRMED"
    assert result["error"]["detail"]["delivery"] == "unknown"
    assert len(wire.parts) == len(wire.requests) == 1
    assert isinstance(wire.requests[0], fn.messages.SendMediaRequest)


async def test_slow_transfer_requires_single_use_continuation(wire, synthetic, monkeypatch):
    wire.stop.clear()
    monkeypatch.setattr(uploads, "_WAIT_SECONDS", 0.04)
    first = await call_json(wire.server, "send", synthetic)
    data = first["data"]
    assert first["ok"] and not data["sent"] and data["status"] == "uploading"
    assert not wire.requests and data["uploaded_bytes"] == len(b"contents")
    resume = dict(synthetic, upload_id=data["upload_id"])
    assert data["upload_id"] not in wire.ctx.audit.path.read_text()
    duplicate = await call_json(wire.server, "send", synthetic)
    assert duplicate["error"]["code"] == "UPLOAD_IN_PROGRESS"
    wire.stop.set()
    await asyncio.wait_for(wire.returned.wait(), 2)
    assert not wire.requests
    results = await asyncio.gather(*(call_json(wire.server, "send", resume) for _ in range(2)))
    assert sorted(result["ok"] for result in results) == [False, True]
    assert next(r for r in results if r["ok"])["data"]["sent"]
    assert next(r for r in results if not r["ok"])["error"]["code"] == "INVALID_UPLOAD"
    assert len(wire.parts) == len(wire.requests) == 1


async def test_resume_across_independent_http_requests(wire, synthetic, monkeypatch, tmp_path):
    cfg, _, _ = make_e2e_config(tmp_path / "transport")
    app = create_http_app(wire.server, cfg.http)
    wire.stop.clear()
    monkeypatch.setattr(uploads, "_WAIT_SECONDS", 0.05)
    async with app.router.lifespan_context(app):
        async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url=BASE_URL) as http:
            data = (await call_tool_json(http, "send", synthetic))["data"]
        wire.stop.set()
        await asyncio.wait_for(wire.returned.wait(), 2)
        assert not data["sent"] and not wire.requests
        args = dict(synthetic, upload_id=data["upload_id"])
        async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url=BASE_URL) as http:
            result = await call_tool_json(http, "send", args, req_id=2)
        assert result["data"]["sent"] and result["data"]["message_id"] == 11
        assert len(wire.parts) == len(wire.requests) == 1


async def test_file_changes_during_upload_prevent_dispatch(wire, synthetic):
    wire.stop.clear()
    request = asyncio.create_task(call_json(wire.server, "send", synthetic))
    await asyncio.wait_for(wire.started.wait(), 3)
    try:
        Path(synthetic["file_path"]).write_bytes(b"new contents")
    except PermissionError:
        # A Windows handle that prevents writes is equally safe.
        assert os.name == "nt"
        request.cancel()
        await asyncio.gather(request, return_exceptions=True)
    else:
        wire.stop.set()
        assert (await request)["error"]["code"] == "UPLOAD_CHANGED"
    assert not wire.requests


@pytest.mark.parametrize("change", ["chat", "text", "file", "account", "mode", "schedule"])
async def test_continuation_bound_to_authorized_request(wire, synthetic, monkeypatch, change):
    wire.stop.clear()
    monkeypatch.setattr(uploads, "_WAIT_SECONDS", 0.03)
    data = (await call_json(wire.server, "send", synthetic))["data"]
    # Windows denies replacement until staging has released the checked handle.
    transfer = wire.ctx.uploads._active[data["upload_id"]]
    wire.stop.set()
    done, _ = await asyncio.wait({transfer.task}, timeout=2)
    assert done and transfer.task.exception() is None and wire.stream.closed
    resume = dict(synthetic, upload_id=data["upload_id"])
    if change == "file":
        Path(resume["file_path"]).write_bytes(b"modified source")
    else:
        resume.update(
            {
                "chat": {"chat": 102},
                "text": {"text": "different"},
                "account": {"account": "other"},
                "mode": {"file_mode": "document"},
                "schedule": {"schedule_at": "2030-01-01T10:00:00Z"},
            }[change]
        )
    reply = await call_json(wire.server, "send", resume)
    assert reply["error"]["code"] == "INVALID_UPLOAD" and not wire.requests


@pytest.mark.parametrize("expire", [True, False])
async def test_abandoned_transfer_never_dispatches(wire, synthetic, monkeypatch, expire):
    monkeypatch.setattr(uploads, "_WAIT_SECONDS", 0.03)
    monkeypatch.setattr(uploads, "_IDLE_SECONDS", 0.03 if expire else 300)
    wire.stop.clear()
    reply = await call_json(wire.server, "send", synthetic)
    assert not reply["data"]["sent"]
    if not expire:
        await wire.ctx.uploads.close()
    await asyncio.wait_for(wire.returned.wait(), 2)
    assert not wire.requests and not wire.ctx.uploads._active
    resume = dict(synthetic, upload_id=reply["data"]["upload_id"])
    assert (await call_json(wire.server, "send", resume))["error"]["code"] == "INVALID_UPLOAD"
    assert not any(
        json.loads(line).get("detail", {}).get("message_id")
        for line in wire.ctx.audit.path.read_text().splitlines()
    )
