"""Generate a synthetic WAV and cue sheet for an isolated live-caption replay."""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
import wave


RATE = 16_000


def speech(text, voice, path):
    subprocess.run(["say", "-v", voice, "-r", "165", "-o", str(path), text], check=True)
    return subprocess.check_output([
        "ffmpeg", "-v", "error", "-i", str(path), "-af",
        "silenceremove=start_periods=1:start_threshold=-45dB,areverse,"
        "silenceremove=start_periods=1:start_threshold=-45dB,areverse",
        "-ar", str(RATE), "-ac", "1", "-f", "s16le", "-",
    ])


def generate(output, voice):
    cues = []
    audio = bytearray()

    def silence(seconds):
        audio.extend(bytes(round(seconds * RATE) * 2))

    def add(text, label, pcm):
        cues.append({"label": label, "speech": text, "start_sample": len(audio) // 2,
                     "end_sample": (len(audio) + len(pcm)) // 2})
        audio.extend(pcm)

    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "speech.aiff"

        def burst(text, label):
            add(text, label, speech(text, voice, path))

        silence(0.5)
        burst("Please enter reference B", "short-pause-left")
        silence(0.63)
        burst("four two for this test", "short-pause-right")
        silence(2.0)
        burst("Yes yes, take a fresh reading", "genuine-break-and-repeat")
        silence(2.0)
        # Center a voiced reference around 24s from the start of a continuous turn.
        # Check the observed VAD seam during replay; onset padding can shift it.
        filler = "The fixture continues while the caption window fills"
        loop = speech(filler, voice, path)
        left = speech("The next reference is K", voice, path)
        left_edge = 2 * round(23.9 * RATE) - len(left)
        add(filler, "sustained", (loop * (1 + left_edge // len(loop)))[:left_edge])
        add("The next reference is K", "window-left", left)
        burst("seven six, read that back now", "window-right")
        silence(3)
        burst("After resuming we are recording again", "resume-before-this")
        silence(0.65)
        burst("Final marker is sunset", "stop-at-end")

    with wave.open(str(output), "wb") as wav:
        wav.setparams((1, 2, RATE, 0, "NONE", "not compressed"))
        wav.writeframes(audio)
    output.with_suffix(".json").write_text(json.dumps({
        "sample_rate": RATE, "voice": voice,
        "wav_sha256": hashlib.sha256(output.read_bytes()).hexdigest(), "cues": cues,
    }, indent=2) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="WAV output (and adjacent JSON cue sheet)")
    parser.add_argument("--voice", default="Samantha")
    args = parser.parse_args()
    generate(args.output, args.voice)
