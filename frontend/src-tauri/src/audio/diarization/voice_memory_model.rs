//! CAM++ frontend adapted from Meetily upstream PR #833 (MIT).
use anyhow::{ensure, Context, Result};
use ndarray::Array3;
use ort::{
    session::{builder::GraphOptimizationLevel, Session},
    value::TensorRef,
};
use realfft::{RealFftPlanner, RealToComplex};
use ring::digest::{digest, SHA256};
use std::{path::Path, sync::Arc};

pub(super) const SIZE: usize = 29_596_978;
pub(super) const DIM: usize = 512;
pub(super) const VERSION: &str = "campp-voxceleb-357a834f";
const ORIGINAL: &str = "357a834f702b80161e5b981182c038e18553c1f2ca752ed6cec2052365d4129b";
const PATCHED: &str = "a9dda3bb22ddb88504012891d87544f8d68fc859f559f4520eab10cf51c4c7a3";
const POOL: &[u8] = b"\x0a\x11count_include_pad\x18\x01";

fn sha(data: &[u8]) -> String {
    digest(&SHA256, data)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(super) fn verify(bytes: &[u8]) -> Result<()> {
    ensure!(
        bytes.len() == SIZE && sha(bytes) == ORIGINAL,
        "Cannot verify the local voice model."
    );
    Ok(())
}

pub(super) struct Model {
    session: Session,
    frontend: Fbank,
    int16_scale: bool,
    global_mean: bool,
}

impl Model {
    pub(super) fn open(path: &Path) -> Result<Self> {
        crate::ensure_onnx_runtime_available()?;
        ensure!(
            std::fs::metadata(path)?.len() == SIZE as u64,
            "Cannot verify the local voice model."
        );
        let mut bytes = std::fs::read(path)?;
        verify(&bytes)?;
        // Match the benchmark's ORT compatibility fix for partial final pools.
        for i in 0..=bytes.len() - POOL.len() {
            if &bytes[i..i + POOL.len()] == POOL {
                bytes[i + POOL.len() - 1] = 0;
            }
        }
        ensure!(
            sha(&bytes) == PATCHED,
            "Cannot verify the voice model frontend."
        );
        let session = Session::builder()?
            .with_optimization_level(GraphOptimizationLevel::Level3)?
            .with_execution_providers(vec![
                ort::execution_providers::CPUExecutionProvider::default().build(),
            ])?
            .with_intra_threads(2)?
            .commit_from_memory(&bytes)?;
        let meta = |key| {
            session
                .metadata()
                .ok()
                .and_then(|m| m.custom(key).ok().flatten())
        };
        let int16_scale = meta("normalize_samples").is_some_and(|v| v == "0");
        let global_mean = meta("feature_normalize_type").is_none_or(|v| v == "global-mean");
        Ok(Self {
            session,
            frontend: Fbank::new(),
            int16_scale,
            global_mean,
        })
    }

    pub(super) fn embed(&mut self, pcm: &[f32]) -> Result<Vec<f32>> {
        let scaled;
        let pcm = if self.int16_scale {
            scaled = pcm.iter().map(|x| x * 32768.0).collect::<Vec<_>>();
            &scaled
        } else {
            pcm
        };
        let mut frames = self.frontend.compute(pcm);
        let n = frames.len();
        if self.global_mean {
            let mut mean = [0.; 80];
            for frame in &frames {
                for (m, x) in mean.iter_mut().zip(frame) {
                    *m += x / n as f32;
                }
            }
            for frame in &mut frames {
                for (x, m) in frame.iter_mut().zip(mean) {
                    *x -= m;
                }
            }
        }
        let input = Array3::from_shape_vec((1, n, 80), frames.into_iter().flatten().collect())?;
        let out = self
            .session
            .run(ort::inputs!["x" => TensorRef::from_array_view(input.view())?])?;
        let embedding = out
            .get("embedding")
            .context("Missing voice model output")?
            .try_extract_array::<f32>()?;
        ensure!(embedding.len() == DIM, "Invalid voice model output");
        Ok(embedding.iter().copied().collect())
    }
}

/// Kaldi log-mel: 25 ms Povey, 10 ms hop, reflect edges, no dither.
struct Fbank {
    window: Vec<f32>,
    banks: Vec<(usize, Vec<f32>)>,
    fft: Arc<dyn RealToComplex<f32>>,
}

impl Fbank {
    fn new() -> Self {
        let angle = 2.0 * std::f64::consts::PI / 399.0;
        let window = (0..400)
            .map(|i| (0.5 - 0.5 * (angle * i as f64).cos()).powf(0.85) as f32)
            .collect();
        let mel = |hz: f64| 1127.0 * (1.0 + hz / 700.0).ln();
        let delta = (mel(7600.) - mel(20.)) / 81.0;
        let banks = (0..80)
            .map(|j| {
                let left = mel(20.) + j as f64 * delta;
                let center = left + delta;
                let right = left + 2.0 * delta;
                let mut first = None;
                let mut weights = Vec::new();
                for i in 0..256 {
                    let m = mel(31.25 * i as f64);
                    if m > left && m < right {
                        first.get_or_insert(i);
                        weights.push(if m <= center {
                            ((m - left) / (center - left)) as f32
                        } else {
                            ((right - m) / (right - center)) as f32
                        });
                    }
                }
                (first.unwrap_or(0), weights)
            })
            .collect();
        Self {
            window,
            banks,
            fft: RealFftPlanner::<f32>::new().plan_fft_forward(512),
        }
    }

    fn compute(&self, samples: &[f32]) -> Vec<[f32; 80]> {
        let n = samples.len() as i64;
        let mut frame = vec![0.; 512];
        let mut spectrum = self.fft.make_output_vec();
        let mut scratch = self.fft.make_scratch_vec();
        (0..(n + 80) / 160)
            .map(|i| {
                for (j, slot) in frame[..400].iter_mut().enumerate() {
                    let mut index = i * 160 - 120 + j as i64;
                    while !(0..n).contains(&index) {
                        index = if index < 0 {
                            -index - 1
                        } else {
                            2 * n - index - 1
                        };
                    }
                    *slot = samples[index as usize];
                }
                let mean = frame[..400].iter().sum::<f32>() / 400.;
                frame[..400].iter_mut().for_each(|x| *x -= mean);
                for j in (1..400).rev() {
                    frame[j] -= 0.97 * frame[j - 1];
                }
                frame[0] -= 0.97 * frame[0];
                for (x, w) in frame[..400].iter_mut().zip(&self.window) {
                    *x *= w;
                }
                frame[400..].fill(0.);
                self.fft
                    .process_with_scratch(&mut frame, &mut spectrum, &mut scratch)
                    .expect("FFT planner sizes");
                std::array::from_fn(|j| {
                    let (first, weights) = &self.banks[j];
                    weights
                        .iter()
                        .enumerate()
                        .map(|(i, w)| w * spectrum[first + i].norm_sqr())
                        .sum::<f32>()
                        .max(f32::EPSILON)
                        .ln()
                })
            })
            .collect()
    }
}
