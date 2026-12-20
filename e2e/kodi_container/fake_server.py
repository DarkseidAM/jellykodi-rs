#!/usr/bin/env python3
"""Fake Jellyfin host for the real-Kodi container tier.

Runs INSIDE a container attached to the tier's dedicated bridge network, so the
sidecar reaches it by container name and the fake never listens on a host
interface. Writes its advertised base URL (``http://<advertise-host>:<port>``)
to ``--url-file`` so run.sh can point the sidecar at it.

Two tier-specific patches on top of ``e2e.fakejellyfin.app``:

* ``video_stream`` serves a real playable video (a pure-stdlib uncompressed
  AVI; the stock fake serves 7 junk bytes, which real Kodi cannot play) so
  ``Player.Open`` can report a playing video.
* the Items-family handlers hold until the sync-gate file exists, so drive.py
  deterministically observes the pre-swap empty library that real Kodi already
  holds open, then releases the first full sync and watches the staging swap
  land into that same open DB.
"""

from __future__ import annotations

import argparse
import asyncio
import os
import pathlib
import struct
import sys

#: Safety cap: never hold a request forever if drive.py never opens the gate.
GATE_MAX_WAIT = 900.0


def build_avi(width: int = 32, height: int = 24, fps: int = 25, seconds: int = 120) -> bytes:
    """Minimal uncompressed (BGR24) AVI — decode-verified with ffmpeg."""
    row_padded = (width * 3 + 3) & ~3
    frame_size = row_padded * height
    nframes = fps * seconds

    def chunk(fourcc: bytes, data: bytes) -> bytes:
        if len(data) % 2:
            data += b"\x00"
        return fourcc + struct.pack("<I", len(data)) + data

    def lst(fourcc: bytes, data: bytes) -> bytes:
        return chunk(b"LIST", fourcc + data)

    frames = bytearray()
    for n in range(nframes):
        base = (n * 3) & 0xFF
        row = bytearray()
        for x in range(width):
            row += bytes(((base + x * 2) & 0xFF, (base + 128) & 0xFF, (x * 4) & 0xFF))
        row += b"\x00" * (row_padded - len(row))
        frames += chunk(b"00dc", bytes(row) * height)

    avih = struct.pack(
        "<10I",
        1_000_000 // fps, frame_size * fps, 0, 0x10,
        nframes, 0, 1, frame_size, width, height,
    ) + b"\x00" * 16
    strh = (
        b"vidsDIB "
        + struct.pack(
            "<IHH8I4h",
            0, 0, 0, 0, 1, fps, 0, nframes, frame_size, 0xFFFFFFFF, 0,
            0, 0, width, height,
        )
    )
    strf = struct.pack(
        "<IiiHHIIiiII",
        40, width, height, 1, 24, 0, frame_size, 0, 0, 0, 0,
    )
    hdrl = lst(
        b"hdrl",
        chunk(b"avih", avih) + lst(b"strl", chunk(b"strh", strh) + chunk(b"strf", strf)),
    )
    idx = bytearray()
    offset = 4
    for _ in range(nframes):
        idx += struct.pack("<4sIII", b"00dc", 0x10, offset, frame_size)
        offset += 8 + frame_size + (frame_size % 2)
    movi = lst(b"movi", bytes(frames))
    body = b"AVI " + hdrl + movi + chunk(b"idx1", bytes(idx))
    return b"RIFF" + struct.pack("<I", len(body)) + body


def install_tier_patches(fapp, gate_file: str) -> None:
    from aiohttp import web

    avi = build_avi()

    async def playable_video_stream(request):
        # Trickle the body (~1.2 MB/s). Kodi decodes these tiny frames faster
        # than real time when they arrive at once, which can close the player
        # before drive.py observes it; a streaming response keeps the playback
        # window open for several seconds.
        resp = web.StreamResponse(
            status=200,
            headers={
                "Content-Type": "video/x-msvideo",
                "Content-Length": str(len(avi)),
            },
        )
        await resp.prepare(request)
        chunk = 64 * 1024
        try:
            for offset in range(0, len(avi), chunk):
                await resp.write(avi[offset:offset + chunk])
                await asyncio.sleep(0.05)
        except ConnectionResetError:
            return resp
        await resp.write_eof()
        return resp

    fapp.video_stream = playable_video_stream

    async def wait_gate() -> None:
        loop = asyncio.get_event_loop()
        deadline = loop.time() + GATE_MAX_WAIT
        while not os.path.exists(gate_file):
            if loop.time() >= deadline:
                return
            await asyncio.sleep(0.1)

    def gated(orig):
        async def handler(request):
            await wait_gate()
            return await orig(request)

        return handler

    for name in (
        "user_items",
        "user_items_latest",
        "user_item_detail",
        "user_items_resume",
        "shows_next_up",
        "show_episodes",
        "persons",
    ):
        setattr(fapp, name, gated(getattr(fapp, name)))


def write_url_file(path: str, url: str) -> None:
    target = pathlib.Path(path)
    tmp = target.with_suffix(target.suffix + ".tmp")
    tmp.write_text(url + "\n", encoding="utf-8")
    tmp.replace(target)


async def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--repo-root", required=True)
    ap.add_argument("--url-file", required=True)
    ap.add_argument("--gate", required=True)
    ap.add_argument("--bind-host", default="0.0.0.0")
    ap.add_argument("--advertise-host", default="")
    args = ap.parse_args()

    sys.path.insert(0, args.repo_root)
    from e2e.fakejellyfin import app as fapp  # noqa: E402
    from e2e.fixtures.library import build_library  # noqa: E402

    install_tier_patches(fapp, args.gate)
    fake = await fapp.start_fake(build_library(), bind_host=args.bind_host)

    url = fake.base_url
    if args.advertise_host:
        port = url.rsplit(":", 1)[1]
        url = f"http://{args.advertise_host}:{port}"
    write_url_file(args.url_file, url)
    await asyncio.Event().wait()  # run until run.sh tears us down


if __name__ == "__main__":
    asyncio.run(main())
