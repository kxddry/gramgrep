"""Prepare attachments without sending a message. The caller owns final dispatch."""

from __future__ import annotations

import os
from pathlib import Path
from typing import Any, BinaryIO

from telethon import utils as tl_utils
from telethon.tl import functions, types

from tg_mcp.models import TgMcpError
from tg_mcp.tools.context import AppContext
from tg_mcp.tools.serializers import extract_media_info, unwrap_error
from tg_mcp.uploads import Progress, file_identity
from tg_mcp.video_upload import VideoUpload, prepare_video

_BIG_FILE_BYTES = 10 * 1024 * 1024  # Telegram's saveBigFilePart threshold
_PART_KIB = 512  # Telegram's maximum upload part


def is_video(fp: BinaryIO) -> bool:
    return Path(fp.name).suffix.lower() in {".mp4", ".mov", ".m4v"} or tl_utils.is_video(fp)


def needs_staging(fp: BinaryIO) -> bool:
    return is_video(fp) or os.fstat(fp.fileno()).st_size > _BIG_FILE_BYTES


def _video_info(index: int, video: VideoUpload) -> dict[str, Any]:
    attr = video.attribute
    return {
        "index": index,
        "width": attr.w,
        "height": attr.h,
        "duration": attr.duration,
        "mime": video.mime,
        "streaming": bool(attr.supports_streaming),
        "has_audio": not attr.nosound,
        "thumbnail": video.thumb is not None,
    }


def check_video_reply(expected: dict[str, Any], reply: Any) -> None:
    if not isinstance(reply, types.MessageMediaDocument) and getattr(reply, "media", None) is None:
        return
    info = extract_media_info(reply)
    if not info:
        return
    expected["telegram"] = {k: info[k] for k in ("type", "mime", "width", "height", "duration") if k in info}
    expected["verified"] = (
        info.get("type") == "video"
        and info.get("width") == expected["width"]
        and info.get("height") == expected["height"]
        and bool(info.get("duration"))
        and abs(info["duration"] - expected["duration"]) < 1
    )


async def stage_files(
    ctx: AppContext,
    client: Any,
    label: str,
    peer: Any,
    cid: int,
    files: list[BinaryIO],
    file_mode: str,
    progress: Progress,
) -> tuple[list[Any], list[dict[str, Any]]]:
    identities = [file_identity(fp) for fp in files]
    videos: dict[int, VideoUpload] = {}
    # Validate the entire album before uploading even its first part.
    for i, fp in enumerate(files):
        if file_mode == "video" or (file_mode == "auto" and is_video(fp)):
            try:
                async with ctx.decode_lock:
                    videos[i] = await prepare_video(fp)
            except TgMcpError as exc:
                exc.detail.update(file_index=i + 1, sent=False)
                raise

    media_items, reports = [], []
    for i, fp in enumerate(files):
        progress.file = i + 1
        progress.update(0, os.fstat(fp.fileno()).st_size)
        await ctx.floodgate.acquire(label, "upload", peer_key=str(cid))
        try:
            if video := videos.get(i):
                handle = await client.upload_file(
                    fp,
                    file_name=video.filename,
                    part_size_kb=_PART_KIB if progress.size > _BIG_FILE_BYTES else None,
                    progress_callback=progress.update,
                )
                _, media, _ = await client._file_to_media(handle, **video.options())
                reports.append(_video_info(i + 1, video))
            else:
                _, media, _ = await client._file_to_media(
                    fp, force_document=file_mode == "document", progress_callback=progress.update
                )
                if file_mode == "document" and isinstance(media, types.InputMediaUploadedDocument):
                    media.force_file = True
            if not media:
                raise TgMcpError("UPLOAD_FAILED", "Could not prepare the media.")
            if len(files) > 1:
                if not isinstance(media, (types.InputMediaUploadedDocument, types.InputMediaUploadedPhoto)):
                    raise TgMcpError("UPLOAD_FAILED", "Unsupported album item.")
                uploaded = await client(functions.messages.UploadMediaRequest(peer=peer, media=media))
                if video:
                    checked = dict(reports[-1])
                    check_video_reply(checked, uploaded)
                    if not checked.get("verified"):
                        raise TgMcpError(
                            "VIDEO_MISMATCH",
                            "Telegram returned different video metadata. Album not sent.",
                            detail={"video": checked},
                        )
                media = tl_utils.get_input_media(
                    getattr(uploaded, "document", None) or getattr(uploaded, "photo", None)
                )
            media_items.append(media)
        except Exception as exc:
            err = unwrap_error(exc, account=label, category="upload", floodgate=ctx.floodgate)
            err.detail.update(file_index=i + 1, sent=False)
            raise err from exc
    if identities != [file_identity(fp) for fp in files]:
        raise TgMcpError("UPLOAD_CHANGED", "An attachment changed during upload. No message sent.")
    return media_items, reports
