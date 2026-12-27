"""Prepare native Telegram videos using only the descriptor approved for upload."""

from __future__ import annotations

import io
import json
import math
import os
import shutil
from dataclasses import dataclass
from fractions import Fraction
from pathlib import Path
from typing import Any, BinaryIO

from telethon.tl import types

from tg_mcp import motion
from tg_mcp.models import TgMcpError

_THUMB_SIDE = 320
_THUMB_BYTES = 20_000
_CODECS = {"h264": "h264", "hevc": "h265", "av1": "av1"}
_INPUT = (
    "-v",
    "error",
    "-max_alloc",
    "33554432",
    "-max_pixels",
    str(motion.MAX_PIXELS),
    "-max_streams",
    "16",
    "-format_whitelist",
    "mov",
    "-threads",
    "1",
)
_ENTRIES = (
    "stream=codec_name,codec_type,width,height,duration,sample_aspect_ratio:"
    "stream_disposition=attached_pic:stream_side_data=rotation:stream_tags=rotate:"
    "format=duration:format_tags=major_brand"
)


def _rewind(source: BinaryIO) -> None:
    # Discard Python's read-ahead buffer before sharing the seek position with FFmpeg.
    source.seek(0, os.SEEK_END)
    source.seek(0)


@dataclass(frozen=True)
class VideoUpload:
    filename: str
    mime: str
    attribute: types.DocumentAttributeVideo
    thumb: io.BytesIO | None

    def options(self) -> dict[str, Any]:
        return {
            "mime_type": self.mime,
            "attributes": [types.DocumentAttributeFilename(self.filename), self.attribute],
            "supports_streaming": bool(self.attribute.supports_streaming),
            # Preserve a silent clip as a video instead of an animated GIF.
            "nosound_video": True,
            "thumb": self.thumb,
        }


def _fast_start(source: BinaryIO) -> bool:
    """Only advertise progressive playback when moov precedes media data."""
    _rewind(source)
    end = os.fstat(source.fileno()).st_size
    # Skip top-level boxes by their declared length, never scan a large payload.
    for _ in range(64):
        pos = source.tell()
        header = source.read(8)
        if len(header) != 8:
            return False
        size = int.from_bytes(header[:4])
        if size == 1:
            size = int.from_bytes(source.read(8))
        if size < source.tell() - pos or pos + size > end:
            return False
        if header[4:] in (b"moov", b"mdat", b"moof"):
            return header[4:] == b"moov"
        source.seek(pos + size)
    return False


def _dimensions(stream: dict[str, Any]) -> tuple[int, int]:
    width, height = int(stream["width"]), int(stream["height"])
    if min(width, height) <= 1 or width * height > motion.MAX_PIXELS:
        raise ValueError
    sar = stream.get("sample_aspect_ratio")
    if sar and sar not in ("N/A", "0:1"):
        width = round(width * Fraction(sar.replace(":", "/")))
    rotation = next(
        (d["rotation"] for d in stream.get("side_data_list", []) if "rotation" in d),
        stream.get("tags", {}).get("rotate", 0),
    )
    if min(width, height) <= 1 or width * height > motion.MAX_PIXELS or float(rotation) % 90:
        raise ValueError
    return (height, width) if float(rotation) % 180 else (width, height)


async def _thumbnail(source: BinaryIO, protocol: str, width: int, height: int) -> io.BytesIO | None:
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        return None
    _rewind(source)
    scale = min(1, _THUMB_SIDE / max(width, height))
    w, h = max(1, round(width * scale)), max(1, round(height * scale))
    try:
        jpeg = await motion.run_process(
            ffmpeg,
            "-nostdin",
            "-filter_threads",
            "1",
            *_INPUT,
            "-protocol_whitelist",
            protocol,
            "-i",
            f"{protocol}:",
            "-map",
            "0:V:0",
            "-frames:v",
            "1",
            "-vf",
            f"scale={w}:{h},setsar=1",
            "-threads",
            "1",
            "-c:v",
            "mjpeg",
            "-q:v",
            "8",
            "-f",
            "image2pipe",
            "pipe:1",
            source=source,
        )
    except (OSError, TimeoutError, TgMcpError):
        return None
    if not jpeg.startswith(b"\xff\xd8") or len(jpeg) >= _THUMB_BYTES:
        return None
    thumb = io.BytesIO(jpeg)
    thumb.name = "preview.jpg"
    return thumb


async def prepare_video(source: BinaryIO) -> VideoUpload:
    ffprobe = shutil.which("ffprobe")
    if not ffprobe:
        raise TgMcpError(
            "VIDEO_UNAVAILABLE",
            "No message sent. Install ffprobe on the MCP server to send native video, "
            "or use file_mode='document' to attach the original as a file.",
        )
    try:
        # fd: is seekable. Older FFmpeg builds only support pipe: on stdin.
        for protocol in ("fd", "pipe"):
            _rewind(source)
            try:
                raw = await motion.run_process(
                    ffprobe,
                    *_INPUT,
                    "-protocol_whitelist",
                    protocol,
                    "-show_entries",
                    _ENTRIES,
                    "-of",
                    "json",
                    "-i",
                    f"{protocol}:",
                    source=source,
                )
                break
            except TgMcpError:
                if protocol == "pipe":
                    raise
        data = json.loads(raw)
        videos = [
            s
            for s in data["streams"]
            if s.get("codec_type") == "video" and not s.get("disposition", {}).get("attached_pic")
        ]
        video = videos[0]
        width, height = _dimensions(video)
        duration = float(video.get("duration") or data["format"]["duration"])
        if not math.isfinite(duration) or duration <= 0:
            raise ValueError
        codec = _CODECS[video["codec_name"]]
        audio = [s for s in data["streams"] if s.get("codec_type") == "audio"]
        quicktime = data["format"].get("tags", {}).get("major_brand", "").strip() == "qt"
        mime, suffix = ("video/quicktime", ".mov") if quicktime else ("video/mp4", ".mp4")
        name = Path(source.name)
        if name.suffix.lower() != suffix:
            name = name.with_suffix(suffix)
        attr = types.DocumentAttributeVideo(
            duration=duration,
            w=width,
            h=height,
            video_codec=codec,
            supports_streaming=not quicktime and _fast_start(source),
            nosound=not audio,
        )
        return VideoUpload(name.name, mime, attr, await _thumbnail(source, protocol, width, height))
    except (TgMcpError, OSError, TimeoutError, ValueError, KeyError, IndexError, TypeError, ArithmeticError):
        raise TgMcpError(
            "VIDEO_UNSUPPORTED",
            "No message sent. Could not verify video dimensions, duration or codec. "
            "Use a playable MP4 (H.264/AAC, +faststart) or file_mode='document' for the original file.",
        ) from None
    finally:
        _rewind(source)
