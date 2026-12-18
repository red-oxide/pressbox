#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
# SPDX-License-Identifier: GPL-3.0-only
"""A demo pressbox server, for screenshots and trying the clients.

Serves a few made-up feeds (news, a blog and a podcast with chapters and a
transcript) on 127.0.0.1:8471, and runs pressboxd against them on
127.0.0.1:8470 with a throwaway database and the static token `demo-token`:

    just demo            # or: python3 demo/demo.py path/to/pressboxd

Everything is generated here, dates relative to now, so every run looks the
same and nothing personal shows. Stop it with Ctrl-C.
"""

import argparse
import datetime as dt
import http.server
import json
import os
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
import zlib
from email.utils import format_datetime
from typing import ClassVar
from xml.sax.saxutils import escape

FEEDS_PORT = 8471
SERVER_PORT = 8470
TOKEN = "demo-token"
BASE = f"http://127.0.0.1:{FEEDS_PORT}"
NOW = dt.datetime.now(dt.timezone.utc).replace(microsecond=0)


def ago(hours: float) -> str:
    return format_datetime(NOW - dt.timedelta(hours=hours))


# --- Artwork: flat PNGs, two colors split diagonally ------------------------


def png(size: int, top: tuple, bottom: tuple) -> bytes:
    rows = bytearray()
    for y in range(size):
        rows.append(0)
        for x in range(size):
            rows.extend(top if x + y < size else bottom)

    def chunk(kind: bytes, data: bytes) -> bytes:
        body = kind + data
        return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body))

    header = struct.pack(">IIBBBBB", size, size, 8, 2, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(bytes(rows), 9))
        + chunk(b"IEND", b"")
    )


ART = {
    "bullpen": ((223, 70, 1), (39, 37, 31)),
    "box-score": ((0, 45, 98), (223, 70, 1)),
    "lab-notes": ((46, 125, 50), (245, 240, 225)),
}

# --- Audio: quiet WAV, so the player has something real to play -------------

EPISODE_SECONDS = 600


def wav(seconds: int, rate: int = 8000) -> bytes:
    samples = bytes([128]) * (seconds * rate)
    return (
        b"RIFF"
        + struct.pack("<I", 36 + len(samples))
        + b"WAVEfmt "
        + struct.pack("<IHHIIHH", 16, 1, 1, rate, rate, 1, 8)
        + b"data"
        + struct.pack("<I", len(samples))
        + samples
    )


# --- Feeds -------------------------------------------------------------------

BOX_SCORE = [
    (
        3,
        "Rotation set for the opening homestand",
        (
            "The manager named his five starters on Tuesday, with the young left-hander "
            "slotted fourth after a spring of strikeouts and few walks."
        ),
    ),
    (
        9,
        "Minor-league report: the double-A club's hot start",
        (
            "Twelve wins in fifteen games, built on a bullpen that has allowed four runs in "
            "its last forty innings."
        ),
    ),
    (
        20,
        "Why the shift rules changed how infielders train",
        (
            "Coaches say range drills replaced positioning charts, and the numbers on balls "
            "in play back them up."
        ),
    ),
    (
        30,
        "Ballpark food, ranked by the people who sell it",
        (
            "Vendors on the upper deck agree on the crab fries, and disagree on everything "
            "else."
        ),
    ),
    (
        52,
        "Scouting the spring's top catching prospects",
        "Framing, arm strength and game calling: what scouts watched for in March.",
    ),
]

LAB_NOTES = [
    (
        5,
        "Declaring a home server in one flake",
        (
            "Every service, its secrets and its backups in one place, and what changed when "
            "the old shell scripts went away."
        ),
    ),
    (
        26,
        "A week with a tiling Wayland compositor",
        (
            "Scrolling columns instead of a grid took two days to get used to, and then it "
            "was hard to go back."
        ),
    ),
    (
        74,
        "Self-hosting feeds, five years on",
        "Why a feed reader still beats a timeline for keeping up with a few dozen sites.",
    ),
]

EPISODES = [
    (
        2,
        "Episode 42: Building a bullpen",
        (
            "How front offices find relievers, and why so many come from other teams' "
            "rotations."
        ),
    ),
    (
        50,
        "Episode 41: The art of the scouting report",
        "A former area scout on what a report says, and what it leaves out.",
    ),
    (
        122,
        "Episode 40: Spring training stories",
        "Bus rides, back fields and the players who made it from a minor-league camp.",
    ),
]


def article_html(summary: str) -> str:
    paragraphs = [
        summary,
        (
            "This is sample text from the pressbox demo server. Every feed here is made up, "
            "so the screenshots show what the apps look like without anyone's real "
            "subscriptions."
        ),
        (
            "Items have a title, a summary and full text, like most feeds. Mark them read, "
            "star the ones to keep, or search them from any client: the state is the same "
            "everywhere."
        ),
    ]
    return "".join(f"<p>{escape(p)}</p>" for p in paragraphs)


def rss(
    slug: str, title: str, link: str, description: str, items: list, podcast=False
) -> str:
    entries = []
    for n, (hours, item_title, summary) in enumerate(items):
        guid = f"{slug}-{len(items) - n}"
        extra = ""
        if podcast:
            number = 42 - n
            extra = (
                f'<enclosure url="{BASE}/audio/{number}.wav" length="{EPISODE_SECONDS * 8000 + 44}" type="audio/wav"/>'
                f"<itunes:duration>{EPISODE_SECONDS}</itunes:duration>"
                f"<itunes:episode>{number}</itunes:episode>"
                f'<itunes:image href="{BASE}/art/{slug}.png"/>'
                f'<podcast:chapters url="{BASE}/chapters/{number}.json" type="application/json+chapters"/>'
                f'<podcast:transcript url="{BASE}/transcripts/{number}.vtt" type="text/vtt"/>'
            )
        entries.append(
            f"<item><title>{escape(item_title)}</title>"
            f"<link>{link}{guid}</link><guid>{guid}</guid>"
            f"<pubDate>{ago(hours)}</pubDate>"
            f"<description>{escape(summary)}</description>"
            f"<content:encoded>{escape(article_html(summary))}</content:encoded>"
            f"{extra}</item>"
        )
    return (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/" '
        'xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd" '
        'xmlns:podcast="https://podcastindex.org/namespace/1.0">'
        f"<channel><title>{escape(title)}</title><link>{link}</link>"
        f"<description>{escape(description)}</description>"
        f"<image><url>{BASE}/art/{slug}.png</url><title>{escape(title)}</title><link>{link}</link></image>"
        + (
            f'<itunes:image href="{BASE}/art/{slug}.png"/><podcast:medium>podcast</podcast:medium>'
            if podcast
            else ""
        )
        + "".join(entries)
        + "</channel></rss>"
    )


CHAPTERS = [
    (0, "Cold open"),
    (45, "Where relievers come from"),
    (210, "Converting starters"),
    (380, "Listener questions"),
    (540, "Wrapping up"),
]

TRANSCRIPT = [
    ("Host", "Welcome back to The Bullpen. Today it's all about relievers."),
    ("Guest", "Thanks for having me. It's my favorite part of a roster to build."),
    ("Host", "So where do most of them come from these days?"),
    (
        "Guest",
        "Other teams' rotations, mostly. A starter with two good pitches can be a great reliever.",
    ),
    ("Host", "And the third pitch never shows up?"),
    ("Guest", "Exactly. In one inning, you don't need it."),
]


def vtt() -> str:
    def stamp(s: int) -> str:
        return f"00:{s // 60:02}:{s % 60:02}.000"

    cues = []
    for i, (speaker, text) in enumerate(TRANSCRIPT):
        start = 3 + i * 8
        cues.append(f"{stamp(start)} --> {stamp(start + 7)}\n<v {speaker}>{text}")
    return "WEBVTT\n\n" + "\n\n".join(cues) + "\n"


def routes() -> dict:
    files = {
        "/box-score.xml": (
            "application/rss+xml",
            rss(
                "box-score",
                "Box Score Daily",
                "https://example.org/box-score/",
                "Baseball news, every morning.",
                BOX_SCORE,
            ),
        ),
        "/lab-notes.xml": (
            "application/rss+xml",
            rss(
                "lab-notes",
                "Lab Notes",
                "https://example.org/lab-notes/",
                "Notes from a home lab.",
                LAB_NOTES,
            ),
        ),
        "/bullpen.xml": (
            "application/rss+xml",
            rss(
                "bullpen",
                "The Bullpen",
                "https://example.org/bullpen/",
                "A podcast about baseball's relief pitchers.",
                EPISODES,
                podcast=True,
            ),
        ),
    }
    for slug, (top, bottom) in ART.items():
        files[f"/art/{slug}.png"] = ("image/png", png(256, top, bottom))
    audio = wav(EPISODE_SECONDS)
    chapters = json.dumps(
        {
            "version": "1.2.0",
            "chapters": [{"startTime": s, "title": t} for s, t in CHAPTERS],
        }
    )
    for number in (40, 41, 42):
        files[f"/audio/{number}.wav"] = ("audio/wav", audio)
        files[f"/chapters/{number}.json"] = ("application/json+chapters", chapters)
        files[f"/transcripts/{number}.vtt"] = ("text/vtt", vtt())
    return {
        path: (kind, body.encode() if isinstance(body, str) else body)
        for path, (kind, body) in files.items()
    }


class Handler(http.server.BaseHTTPRequestHandler):
    files: ClassVar[dict] = {}

    def do_GET(self):
        self.respond(body=True)

    def do_HEAD(self):
        self.respond(body=False)

    def respond(self, body: bool):
        found = self.files.get(self.path.split("?")[0])
        if found is None:
            self.send_error(404)
            return
        kind, data = found
        start, end = 0, len(data) - 1
        # Byte ranges, which players ask for.
        ranged = self.headers.get("Range", "").startswith("bytes=")
        if ranged:
            first, _, last = self.headers["Range"][6:].partition("-")
            if first:
                start = int(first)
                end = min(int(last), end) if last else end
            else:
                start = max(0, len(data) - int(last))
        self.send_response(206 if ranged else 200)
        self.send_header("Content-Type", kind)
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("Content-Length", str(end - start + 1))
        if ranged:
            self.send_header("Content-Range", f"bytes {start}-{end}/{len(data)}")
        self.end_headers()
        if body:
            self.wfile.write(data[start : end + 1])

    def log_message(self, *args):
        pass


def config(directory: str) -> str:
    token = os.path.join(directory, "token")
    with open(token, "w") as f:
        f.write(TOKEN)
    feeds = {
        "box-score": ("Box Score Daily", ["news"]),
        "lab-notes": ("Lab Notes", ["tech"]),
        "bullpen": ("The Bullpen", ["podcasts"]),
    }
    lines = [
        f'listen = "127.0.0.1:{SERVER_PORT}"',
        f'database = "{os.path.join(directory, "pressbox.db")}"',
        f'token_file = "{token}"',
        # Chapters and transcripts are on 127.0.0.1 too.
        "fetch_private_addresses = true",
    ]
    for slug, (title, tags) in feeds.items():
        lines += [
            "",
            f"[feeds.{slug}]",
            f'url = "{BASE}/{slug}.xml"',
            f'title = "{title}"',
            f"tags = {json.dumps(tags)}",
        ]
    path = os.path.join(directory, "pressbox.toml")
    with open(path, "w") as f:
        f.write("\n".join(lines) + "\n")
    return path


def wait_until_fetched(server: subprocess.Popen, timeout: float = 60) -> None:
    """Until pressboxd is up and has items from every feed."""
    request = urllib.request.Request(
        f"http://127.0.0.1:{SERVER_PORT}/api/v1/feeds",
        headers={"Authorization": f"Bearer {TOKEN}"},
    )
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if server.poll() is not None:
            sys.exit(f"pressboxd exited ({server.returncode})")
        try:
            with urllib.request.urlopen(request, timeout=2) as response:
                feeds = json.load(response)
            if len(feeds) == 3 and all(f.get("total", 0) > 0 for f in feeds):
                return
        except OSError:
            pass
        time.sleep(0.5)
    sys.exit("pressboxd didn't fetch the demo feeds in time")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument(
        "pressboxd",
        nargs="?",
        default=shutil.which("pressboxd"),
        help="the pressboxd binary (default: from PATH)",
    )
    args = parser.parse_args()
    if not args.pressboxd:
        sys.exit("pressboxd not found: pass its path")

    Handler.files = routes()
    feeds = http.server.ThreadingHTTPServer(("127.0.0.1", FEEDS_PORT), Handler)
    threading.Thread(target=feeds.serve_forever, daemon=True).start()

    # Under /tmp: macOS's $TMPDIR is too long a path for the control socket.
    with tempfile.TemporaryDirectory(prefix="pressbox-demo-", dir="/tmp") as directory:
        server = subprocess.Popen([args.pressboxd, "--config", config(directory)])
        signal.signal(signal.SIGTERM, lambda *_: server.terminate())
        try:
            wait_until_fetched(server)
            print(
                f"pressbox demo: http://127.0.0.1:{SERVER_PORT}, token {TOKEN}",
                flush=True,
            )
            server.wait()
        except KeyboardInterrupt:
            pass
        finally:
            server.terminate()
            server.wait()
            feeds.shutdown()


if __name__ == "__main__":
    main()
