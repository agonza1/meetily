"""Generate a local Whisper comparison pass from a saved recording on Apple Silicon."""

import argparse
import json
import math
import os
from pathlib import Path
import subprocess

CHUNK_SECONDS = 300


def run(audio: Path, model: Path, output: Path) -> None:
    # The runner accepts a local model directory so the recording never leaves the Mac.
    os.environ["HF_HUB_OFFLINE"] = "1"
    os.environ["HF_HUB_DISABLE_TELEMETRY"] = "1"
    import mlx_whisper
    import numpy as np

    duration = float(subprocess.check_output([
        "ffprobe", "-v", "error", "-show_entries", "format=duration",
        "-of", "default=noprint_wrappers=1:nokey=1", str(audio),
    ], text=True))
    segments = []
    for start in range(0, math.ceil(duration), CHUNK_SECONDS):
        decoded = subprocess.check_output([
            "ffmpeg", "-nostdin", "-v", "error", "-ss", str(start), "-t", str(CHUNK_SECONDS),
            "-i", str(audio), "-vn", "-ac", "1", "-ar", "16000", "-f", "f32le", "-",
        ])
        if not decoded:
            continue
        result = mlx_whisper.transcribe(
            np.frombuffer(decoded, dtype=np.float32), path_or_hf_repo=str(model),
            language="en", temperature=0.0, condition_on_previous_text=False, verbose=None,
        )
        segments.extend({
            "text": segment["text"],
            "audio_start_time": start + segment["start"],
            "audio_end_time": start + segment["end"],
        } for segment in result["segments"])

    fd = os.open(output, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as handle:
        json.dump({"segments": segments}, handle)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("audio", type=Path)
    parser.add_argument("model", type=Path, help="local MLX Whisper English model directory")
    parser.add_argument("output", type=Path, help="new private JSON file outside the repo")
    args = parser.parse_args()
    if not args.model.is_dir():
        parser.error("model must be a local directory")
    output = args.output.resolve()
    checkout = Path(__file__).resolve().parents[1]
    if any(parent.exists() and parent.samefile(checkout) for parent in output.parents):
        parser.error("save the private audio-check JSON outside this checkout")
    if output.exists():
        parser.error("output already exists")
    try:
        run(args.audio.resolve(), args.model.resolve(), output)
    except (ImportError, OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
