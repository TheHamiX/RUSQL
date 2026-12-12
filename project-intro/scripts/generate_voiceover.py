#!/usr/bin/env python3
"""Generate Persian narration and real, grouped word-boundary captions.

Run from any directory with Python and requirements-voiceover.txt installed.
FFprobe is required to measure the resulting audio. Outputs are cached by the
exact text, voice and rate; use --force to regenerate all speech.
"""

from __future__ import annotations

import argparse
import asyncio
import hashlib
import html
import json
from pathlib import Path
import re
import subprocess

import edge_tts


ROOT = Path(__file__).resolve().parents[1]
VOICE = "fa-IR-DilaraNeural"
RATE = "+0%"


def audio_duration(path: Path) -> float:
    value = subprocess.check_output(
        ["ffprobe", "-v", "error", "-show_entries", "format=duration",
         "-of", "default=noprint_wrappers=1:nokey=1", str(path)],
        text=True,
        timeout=15,
    )
    duration = float(value.strip())
    if duration <= 0:
        raise ValueError(f"Invalid audio duration for {path.name}")
    return duration


def group_captions(boundaries: list[dict], duration: float) -> list[dict]:
    """Keep true speech offsets, grouping words into short readable phrases."""
    groups = []
    pending = []

    def flush() -> None:
        if not pending:
            return
        start = pending[0]["offset"] / 10000
        last = pending[-1]
        end = (last["offset"] + last["duration"]) / 10000
        groups.append({
            "text": " ".join(html.unescape(word["text"]) for word in pending),
            "startMs": round(min(start, duration * 1000), 3),
            "endMs": round(min(end, duration * 1000), 3),
            "timestampMs": None,
            "confidence": None,
        })
        pending.clear()

    for boundary in boundaries:
        pending.append(boundary)
        phrase = " ".join(word["text"] for word in pending)
        phrase_duration = (
            boundary["offset"] + boundary["duration"] - pending[0]["offset"]
        ) / 10000000
        has_pause = bool(re.search(r"[.،؛!؟?]$", boundary["text"]))
        if len(pending) >= 11 or phrase_duration >= 5 or (
            len(pending) >= 6 and has_pause
        ) or len(phrase) > 90:
            flush()
    flush()
    if not groups:
        raise ValueError("TTS produced no timed word boundaries")
    return groups


def srt_time(milliseconds: float) -> str:
    millis = round(milliseconds)
    seconds, millis = divmod(millis, 1000)
    minutes, seconds = divmod(seconds, 60)
    hours, minutes = divmod(minutes, 60)
    return f"{hours:02d}:{minutes:02d}:{seconds:02d},{millis:03d}"


def write_srt(path: Path, captions: list[dict]) -> None:
    path.write_text("\n\n".join(
        f"{index}\n{srt_time(caption['startMs'])} --> "
        f"{srt_time(caption['endMs'])}\n{caption['text']}"
        for index, caption in enumerate(captions, 1)
    ) + "\n", encoding="utf-8")


async def create_audio(text: str, target: Path) -> list[dict]:
    temporary = target.with_suffix(".part.mp3")
    boundaries = []
    speaker = edge_tts.Communicate(
        text, VOICE, rate=RATE, boundary="WordBoundary",
        connect_timeout=10, receive_timeout=45, max_retries=1,
    )
    try:
        with temporary.open("wb") as output:
            async for chunk in speaker.stream():
                if chunk["type"] == "audio":
                    output.write(chunk["data"])
                elif chunk["type"] == "WordBoundary":
                    boundaries.append({
                        "text": chunk["text"],
                        "offset": chunk["offset"],
                        "duration": chunk["duration"],
                    })
        if not boundaries or temporary.stat().st_size < 1024:
            raise ValueError("TTS did not produce complete audio and boundaries")
        temporary.replace(target)
        return boundaries
    finally:
        temporary.unlink(missing_ok=True)


async def generate_scene(scene: dict, semaphore: asyncio.Semaphore,
                         force: bool) -> dict:
    async with semaphore:
        scene_id = scene["id"]
        if not re.fullmatch(r"[a-z0-9_-]+", scene_id):
            raise ValueError(f"Unsafe scene identifier: {scene_id!r}")
        text = scene["narration"].strip()
        if not text:
            raise ValueError(f"No narration for {scene_id}")
        target = ROOT / "public" / "voiceover" / f"{scene_id}.mp3"
        metadata_path = target.with_suffix(".json")
        signature = hashlib.sha256(
            f"{VOICE}\n{RATE}\n{text}".encode("utf-8")
        ).hexdigest()
        cached = None
        if not force and target.exists() and metadata_path.exists():
            cached = json.loads(metadata_path.read_text(encoding="utf-8"))
            if cached.get("signature") != signature:
                cached = None

        if cached:
            duration = audio_duration(target)
            captions = cached["captions"]
        else:
            for attempt in range(3):
                try:
                    boundaries = await asyncio.wait_for(
                        create_audio(text, target), timeout=100,
                    )
                    duration = audio_duration(target)
                    captions = group_captions(boundaries, duration)
                    metadata_path.write_text(json.dumps({
                        "voice": VOICE, "rate": RATE,
                        "signature": signature, "captions": captions,
                        "boundaries": boundaries,
                    }, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
                    break
                except Exception as error:
                    if attempt == 2:
                        raise RuntimeError(
                            f"Narration failed for {scene_id} after 3 attempts"
                        ) from error
                    print(f"Retry {scene_id}: {type(error).__name__}: {error}",
                          flush=True)
                    await asyncio.sleep(2 * (attempt + 1))

        write_srt(target.with_suffix(".srt"), captions)
        print(f"{scene_id}: {duration:.3f}s, {len(captions)} caption groups",
              flush=True)
        return {
            "id": scene_id,
            "audio": f"voiceover/{scene_id}.mp3",
            "durationInSeconds": duration,
            "captions": captions,
        }


async def main(force: bool) -> None:
    source = json.loads((ROOT / "src" / "content.json").read_text(encoding="utf-8"))
    scenes = source if isinstance(source, list) else source["scenes"]
    (ROOT / "public" / "voiceover").mkdir(parents=True, exist_ok=True)
    semaphore = asyncio.Semaphore(3)
    narration = await asyncio.gather(*[
        generate_scene(scene, semaphore, force) for scene in scenes
    ])
    output = ROOT / "src" / "voiceover.json"
    temporary = output.with_suffix(".tmp.json")
    temporary.write_text(json.dumps(narration, ensure_ascii=False, indent=2)
                         + "\n", encoding="utf-8")
    temporary.replace(output)
    print(f"Total speech: {sum(item['durationInSeconds'] for item in narration):.3f}s",
          flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--force", action="store_true")
    args = parser.parse_args()
    asyncio.run(main(args.force))
