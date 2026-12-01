# Meetily vs. Krisp transcript benchmark

This benchmark compares transcripts from parallel recordings of the same call. The repository contains aggregate results. Keep recordings, speaker names, transcripts, and model weights outside the checkout.

## Run the comparison

Use Python 3.10 or newer. Pass the saved Meetily `transcripts.json` and the matching Krisp transcript as Markdown with `**Speaker | MM:SS**` or `**Speaker | HH:MM:SS**` headings. A JSON object with the Markdown under `transcript` also works.

```sh
python3 benchmark/compare_transcripts.py /private/input/meetily.json /private/input/krisp.md
```

The runner normalizes case and punctuation and removes the speaker headings. It finds shared phrases of at least eight consecutive words and scores from the first shared phrase through the last. It reports the excluded words at both ends separately. This handles different start times without assuming that the two recording clocks agree. The gap report highlights spans with at least 30 Krisp words and no Meetily words between the same bounding phrases.

The edit percentages measure disagreement relative to the selected comparison text. Absolute word error rate requires a human-verified transcript of the same speech. For a verified plain-text reference and hypotheses covering the same interval, use [the existing WER runner](../scripts/asr-benchmark/README.md).

## Check against the saved audio

Run the optional audio pass on Apple Silicon with FFmpeg, FFprobe, and `mlx-whisper==0.4.3` installed in a Python environment. The script takes an existing local model directory. The recorded benchmark used [Whisper Small English at the pinned MLX revision](https://huggingface.co/mlx-community/whisper-small.en-mlx/tree/1fa3439a64ecf5b59b4544e010f67d7a84537194).

```sh
python3 benchmark/transcribe_audio_check.py /private/input/audio.mp4 \
  /private/models/whisper-small.en /private/input/audio-check.json
python3 benchmark/compare_transcripts.py /private/input/meetily.json /private/input/krisp.md \
  --audio-check /private/input/audio-check.json
```

The audio checker decodes consecutive five-minute chunks of the saved recording on-device. The comparison uses common phrase boundaries across all three transcripts. Long gaps include an exact audio match count when both bounding phrases can be aligned. A null count means at least one boundary could not be aligned. The audio-check timestamps are the starts of the matching segments.

## Results from one parallel call

The Meetily capture was 66:41 and used standard Parakeet TDT 0.6B v3 INT8. Krisp reported 69:55. The shared span had 8,849 Krisp words and 6,309 Meetily words. The comparison measured 42.69% disagreement, with 2,766 deletions, 786 substitutions, and 226 insertions relative to Krisp.

The independent pass recovered all 38 words of one Krisp passage around 27:00 in Meetily’s saved audio. Meetily had no words between the same bounding phrases. A second 68-word gap remains unconfirmed because the independent pass could not align both boundaries. The saved Meetily transcript had no speaker labels. Krisp reported seven.

On the same 8,344-word span of the independent pass, Krisp differed by 17.31% and Meetily by 43.78%. The independent pass used Meetily’s own saved audio.

See [the aggregate results](results/parallel-call.json) for the full measurements. Parallel recordings can differ in capture, transcription, and post-processing. The saved audio confirms recoverable omissions in the Meetily transcript. The contribution of capture, voice activity detection, and decoding remains unresolved.
