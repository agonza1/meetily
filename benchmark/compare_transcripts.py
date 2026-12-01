"""Compare Meetily and Krisp transcripts from one call without printing their text."""

import argparse
from dataclasses import dataclass, field
from difflib import Match, SequenceMatcher
import json
import math
from pathlib import Path
import re
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts" / "asr-benchmark"))
from wer import word_errors, words


KRISP_TURN = re.compile(r"^\*\*[^\n]*? \| ((?:\d{1,2}:)?\d{1,2}:\d{2})\*\*[ \t]*$", re.M)
MIN_ANCHOR_WORDS = 8


@dataclass
class Transcript:
    tokens: list[str] = field(default_factory=list)
    times: list[float] = field(default_factory=list)

    def add_turn(self, text: str, seconds: float) -> None:
        tokens = words(text)
        self.tokens.extend(tokens)
        self.times.extend([seconds] * len(tokens))


def read_meetily(path: Path) -> Transcript:
    transcript = Transcript()
    segments = json.loads(path.read_text(encoding="utf-8"))["segments"]
    for segment in segments:
        text = segment["text"]
        seconds = segment["audio_start_time"]
        if not isinstance(text, str):
            raise ValueError("segment text must be a string")
        if (type(seconds) not in (int, float) or not math.isfinite(seconds) or seconds < 0):
            raise ValueError("segment timestamps must be finite nonnegative seconds")
        transcript.add_turn(text, float(seconds))
    return transcript


def timestamp_seconds(stamp: str) -> int:
    seconds = 0
    for field in stamp.split(":"):
        seconds = 60 * seconds + int(field)
    return seconds


def read_krisp(path: Path) -> Transcript:
    content = path.read_text(encoding="utf-8")
    if path.suffix.lower() == ".json":
        content = json.loads(content)["transcript"]
    if re.search(r"\[.*\b(?:truncated|characters dropped)\b.*\]", content, re.I):
        raise ValueError("Krisp transcript looks truncated")
    transcript = Transcript()
    turns = KRISP_TURN.split("\n".join(content.splitlines()))
    for stamp, text in zip(turns[1::2], turns[2::2]):
        transcript.add_turn(text, timestamp_seconds(stamp))
    if not transcript.tokens:
        raise ValueError("expected Krisp speaker headings with elapsed times")
    return transcript


def shared_anchors(left: Transcript, right: Transcript) -> list[Match]:
    matcher = SequenceMatcher(None, left.tokens, right.tokens, autojunk=False)
    return [block for block in matcher.get_matching_blocks() if block.size >= MIN_ANCHOR_WORDS]


def aligned_indices(left: Transcript, right: Transcript) -> dict[int, int]:
    return {
        block.a + offset: block.b + offset
        for block in shared_anchors(left, right)
        for offset in range(block.size)
    }


def edit_counts(reference: list[str], hypothesis: list[str]) -> dict:
    total, substitutions, deletions, insertions = word_errors(reference, hypothesis)
    return {
        "substitutions": substitutions, "deletions": deletions, "insertions": insertions,
        "normalized_disagreement_percent": round(100 * total / len(reference), 2),
    }


def compare(krisp: Transcript, meetily: Transcript, audio_check: Transcript | None = None) -> dict:
    anchors = shared_anchors(krisp, meetily)
    if not anchors:
        raise ValueError("could not establish shared transcript boundaries")
    first, last = anchors[0], anchors[-1]
    krisp_end = last.a + last.size
    meetily_end = last.b + last.size
    reference = krisp.tokens[first.a:krisp_end]
    hypothesis = meetily.tokens[first.b:meetily_end]
    if len(reference) < len(krisp.tokens) / 2 or len(hypothesis) < len(meetily.tokens) / 2:
        raise ValueError("shared phrases cover too little of the transcripts")
    gaps = []
    audio_map = aligned_indices(krisp, audio_check) if audio_check else {}
    for left, right in zip(anchors, anchors[1:]):
        krisp_gap = right.a - left.a - left.size
        meetily_gap = right.b - left.b - left.size
        if krisp_gap < 30 or meetily_gap:
            continue
        gap = {
            "krisp_words": krisp_gap,
            "krisp_turn_start_range_s": [krisp.times[left.a + left.size], krisp.times[right.a - 1]],
            "meetily_neighbor_turns_s": [meetily.times[left.b + left.size - 1], meetily.times[right.b]],
        }
        if audio_check:
            before = audio_map.get(left.a + left.size - 1)
            after = audio_map.get(right.a)
            gap["audio_check_exact_words"] = None
            if before is not None and after is not None:
                matches = [audio_map[i] for i in range(left.a + left.size, right.a)
                           if i in audio_map and before < audio_map[i] < after]
                gap["audio_check_exact_words"] = len(matches)
                if matches:
                    gap["audio_check_turn_start_range_s"] = [
                        audio_check.times[matches[0]], audio_check.times[matches[-1]],
                    ]
        gaps.append(gap)

    return {
        "anchor_count": len(anchors),
        "krisp": {"words": len(krisp.tokens), "overlap_words": len(reference),
                  "before_overlap": first.a, "after_overlap": len(krisp.tokens) - krisp_end},
        "meetily": {"words": len(meetily.tokens), "overlap_words": len(hypothesis),
                    "before_overlap": first.b, "after_overlap": len(meetily.tokens) - meetily_end},
        "overlap_edits_relative_to_krisp": edit_counts(reference, hypothesis),
        "krisp_spans_with_no_meetily_words": sorted(gaps, key=lambda gap: -gap["krisp_words"]),
    }


def audio_agreement(audio_check: Transcript, krisp: Transcript, meetily: Transcript) -> dict:
    krisp_map = aligned_indices(audio_check, krisp)
    meetily_map = aligned_indices(audio_check, meetily)
    shared = krisp_map.keys() & meetily_map.keys()
    if not shared or max(shared) - min(shared) + 1 < len(audio_check.tokens) / 2:
        raise ValueError("all three transcripts share too little for the audio pass")
    first, last = min(shared), max(shared)
    reference = audio_check.tokens[first:last + 1]
    return {
        "audio_check_words": len(reference),
        "audio_check_turn_start_range_s": [audio_check.times[first], audio_check.times[last]],
        "krisp": edit_counts(reference, krisp.tokens[krisp_map[first]:krisp_map[last] + 1]),
        "meetily": edit_counts(reference, meetily.tokens[meetily_map[first]:meetily_map[last] + 1]),
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("meetily", type=Path, help="Meetily transcripts.json")
    parser.add_argument("krisp", type=Path, help="Krisp Markdown transcript or JSON with a transcript field")
    parser.add_argument("--audio-check", type=Path, help="independent audio pass in Meetily segment format")
    args = parser.parse_args()
    try:
        krisp = read_krisp(args.krisp)
        meetily = read_meetily(args.meetily)
        audio_check = read_meetily(args.audio_check) if args.audio_check else None
        results = compare(krisp, meetily, audio_check)
        if audio_check:
            results["independent_audio_pass"] = audio_agreement(audio_check, krisp, meetily)
    except (OSError, ValueError, KeyError, TypeError) as error:
        parser.error(str(error))
    print(json.dumps(results, indent=2))


if __name__ == "__main__":
    main()
