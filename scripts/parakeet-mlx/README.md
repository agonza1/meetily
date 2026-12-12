# Apple Silicon transcription

To package the Parakeet MLX helper locally, build it on an Apple Silicon Mac. Use a separate Python 3.12 environment and run these commands from the repository root.

```sh
uv venv --python 3.12 /path/to/mlx-build-env
uv pip install --python /path/to/mlx-build-env/bin/python \
  mlx==0.32.4 parakeet-mlx==0.7.0 librosa==1.0.1 numpy==2.5.5 pyinstaller==6.20.0
scripts/parakeet-mlx/build.sh /path/to/mlx-build-env/bin/python
cd frontend
pnpm tauri build --target aarch64-apple-darwin --config src-tauri/tauri.parakeet-mlx.conf.json
```

The Apple Silicon Mac build includes the helper. Setup defaults to **Lightning (MLX)** when the helper is bundled, and downloads only the selected transcription model. Existing selections are kept. You can switch in **Settings → Transcription**.

With **Lightning (MLX)** selected, Meetily uses the same local MLX model for live captions and the final transcript. A small portion of the live caption can change as more speech arrives across a short gap or decoder-window boundary. **Captions delayed · Recording continues** reports sustained decode lag during speech with healthy capture, not high CPU or memory use. After recording stops, if audio saving is enabled, Meetily processes saved audio in 24-second regions with three seconds of context on both sides. If the final pass fails or returns no text, Meetily keeps any available live captions.

### Synthetic replay

Run `python3 scripts/parakeet-mlx/live-caption-fixture.py target/live-caption-fixture.wav` on macOS with `ffmpeg` and the Samantha voice available. Generate the WAV once and reuse it for both builds. Its adjacent JSON cue sheet records the WAV hash and sample boundaries. Pause and resume during the silence before the `resume-before-this` cue and stop immediately after `stop-at-end`. The forced-cut cue targets 24 seconds from the start of continuous speech; verify the observed cut because VAD and capture buffering shift it. Use an isolated app profile, and wait for Stop and saving to finish before switching builds.

Record first visible caption relative to first speech onset, median and p95 latency for the same spoken markers in both runs, and omissions and duplicates around the short pause, forced cut, repeat, and Stop. Score caption visibility separately from the saved transcript. The generated cue sheet labels spans, not exact per-word onset; annotate word onsets on the same WAV if reporting word-level percentiles.

The helper uses the [Parakeet MLX implementation](https://github.com/senstella/parakeet-mlx) and the [Parakeet v3 MLX model](https://huggingface.co/mlx-community/parakeet-tdt-0.6b-v3). FFmpeg decodes audio in Meetily. The helper reads only local model files and receives audio through its input pipe.
