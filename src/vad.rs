//! Activity detection: decide whether a finished segment is kept or dropped.
//!
//! Pluggable via [`Activity`](crate::Activity). The dependency-free energy gate
//! is always available; Silero V5 neural VAD is behind the `silero` feature.
//!
//! A detector scores the segment window-by-window and keeps it only when the
//! fraction of *active* windows reaches `min_active_ratio` (`0.0` = keep if any
//! window is active; e.g. `0.05` = drop a segment that is >= 95% silent).

use crate::config::Activity;
#[cfg_attr(not(feature = "silero"), allow(unused_imports))]
use crate::error::{Error, Result};

/// A segment is kept iff `is_active` returns true.
pub(crate) trait ActivityDetector: Send {
    fn is_active(&mut self, samples: &[f32]) -> bool;
}

/// Keep iff there is >= 1 active window AND the active fraction meets the ratio.
fn keep(active: usize, total: usize, ratio: f32) -> bool {
    active > 0 && total > 0 && (active as f32 / total as f32) >= ratio
}

/// Keeps every segment.
struct KeepAll;
impl ActivityDetector for KeepAll {
    fn is_active(&mut self, _samples: &[f32]) -> bool {
        true
    }
}

/// Dependency-free RMS energy gate (20 ms windows). Lets steady noise through.
struct EnergyGate {
    threshold_lin: f32,
    min_active_ratio: f32,
    window: usize,
}

impl EnergyGate {
    fn new(threshold_dbfs: f32, min_active_ratio: f32, sample_rate: u32) -> Self {
        Self {
            threshold_lin: 10f32.powf(threshold_dbfs / 20.0),
            min_active_ratio,
            window: ((sample_rate / 50).max(1)) as usize, // 20 ms
        }
    }
}

impl ActivityDetector for EnergyGate {
    fn is_active(&mut self, samples: &[f32]) -> bool {
        let mut active = 0usize;
        let mut total = 0usize;
        for w in samples.chunks(self.window) {
            total += 1;
            let sum_sq: f32 = w.iter().map(|x| x * x).sum();
            let rms = (sum_sq / w.len() as f32).sqrt();
            if rms >= self.threshold_lin {
                active += 1;
            }
        }
        keep(active, total, self.min_active_ratio)
    }
}

/// The Silero VAD v5 ONNX model (snakers4/silero-vad v5.1.2, MIT; see
/// `models/LICENSE-silero-vad`).
#[cfg(feature = "silero")]
const SILERO_MODEL: &[u8] = include_bytes!("../models/silero_vad.onnx");

/// The process-wide ONNX Runtime environment.
///
/// ort allows exactly one environment per process and offers no way to fetch
/// one created elsewhere, so clipclip creates it lazily on first Silero use and
/// keeps it for the life of the process.
#[cfg(feature = "silero")]
fn ort_env() -> Result<&'static ort::environment::Environment> {
    use std::sync::OnceLock;
    static ENV: OnceLock<ort::environment::Environment> = OnceLock::new();
    if let Some(env) = ENV.get() {
        return Ok(env);
    }
    let env = ort::init().with_name("clipclip").build().map_err(|e| {
        Error::Vad(format!(
            "creating the ONNX Runtime environment failed ({e}); if your application \
             also uses `ort`, note that only one environment may exist per process"
        ))
    })?;
    // A concurrent first call may have won the race; either value is the one
    // process-wide environment, so keep whichever got stored.
    Ok(ENV.get_or_init(|| env))
}

/// Silero V5 neural VAD. 16 kHz only, fixed 512-sample window.
///
/// The model is recurrent: `state` carries its hidden state from one window to
/// the next (and across segments, which are contiguous audio).
#[cfg(feature = "silero")]
struct SileroVad {
    session: ort::session::Session,
    state: Vec<f32>,
    threshold: f32,
    min_active_ratio: f32,
}

#[cfg(feature = "silero")]
impl SileroVad {
    const WINDOW: usize = 512;
    const SAMPLE_RATE: i64 = 16_000;
    const STATE_SHAPE: [usize; 3] = [2, 1, 128];
    const STATE_LEN: usize = 2 * 128;

    fn new(threshold: f32, min_active_ratio: f32) -> Result<Self> {
        use ort::session::{builder::GraphOptimizationLevel, Session};
        let vad_err = |e: &dyn std::fmt::Display| Error::Vad(format!("loading Silero: {e}"));
        let session = Session::builder(ort_env()?)
            .map_err(|e| vad_err(&e))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| vad_err(&e))?
            .with_intra_threads(1)
            .map_err(|e| vad_err(&e))?
            .with_inter_threads(1)
            .map_err(|e| vad_err(&e))?
            .commit_from_memory(SILERO_MODEL)
            .map_err(|e| vad_err(&e))?;
        Ok(Self {
            session,
            state: vec![0.0; Self::STATE_LEN],
            threshold,
            min_active_ratio,
        })
    }

    /// Speech probability of one 512-sample window; advances the model state.
    fn predict(&mut self, window: &[f32; Self::WINDOW]) -> ort::Result<f32> {
        use ort::value::Tensor;
        let inputs = ort::inputs![
            "input" => Tensor::from_array(([1, Self::WINDOW], window.to_vec()))?,
            "state" => Tensor::from_array((Self::STATE_SHAPE, self.state.clone()))?,
            "sr" => Tensor::from_array(([0usize; 0], vec![Self::SAMPLE_RATE]))?,
        ];
        let outputs = self.session.run(inputs)?;
        let (_, next_state) = outputs["stateN"].try_extract_tensor::<f32>()?;
        let (_, prob) = outputs["output"].try_extract_tensor::<f32>()?;
        if next_state.len() != Self::STATE_LEN || prob.is_empty() {
            return Err(ort::Error::new("unexpected Silero output shape"));
        }
        self.state.copy_from_slice(next_state);
        Ok(prob[0])
    }

    /// Whether one window counts as speech. An inference error keeps the
    /// window (fail open: dropping audio silently is worse than keeping it).
    fn window_active(&mut self, window: &[f32; Self::WINDOW]) -> bool {
        match self.predict(window) {
            Ok(p) => p > self.threshold,
            Err(e) => {
                log::error!("Silero VAD inference failed, keeping the window: {e}");
                true
            }
        }
    }
}

#[cfg(feature = "silero")]
impl ActivityDetector for SileroVad {
    fn is_active(&mut self, samples: &[f32]) -> bool {
        let mut active = 0usize;
        let mut total = 0usize;
        let (windows, rem) = samples.as_chunks::<{ Self::WINDOW }>();
        for w in windows {
            total += 1;
            if self.window_active(w) {
                active += 1;
            }
        }
        if !rem.is_empty() {
            total += 1;
            let mut padded = [0.0f32; Self::WINDOW];
            padded[..rem.len()].copy_from_slice(rem);
            if self.window_active(&padded) {
                active += 1;
            }
        }
        keep(active, total, self.min_active_ratio)
    }
}

/// Build the configured detector for the given output sample rate.
pub(crate) fn make_detector(
    activity: &Activity,
    sample_rate: u32,
) -> Result<Box<dyn ActivityDetector>> {
    Ok(match *activity {
        Activity::KeepAll => Box::new(KeepAll),
        Activity::Energy {
            threshold_dbfs,
            min_active_ratio,
        } => Box::new(EnergyGate::new(
            threshold_dbfs,
            min_active_ratio,
            sample_rate,
        )),
        #[cfg(feature = "silero")]
        Activity::Silero {
            threshold,
            min_active_ratio,
        } => Box::new(SileroVad::new(threshold, min_active_ratio)?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(n: usize, amp: f32) -> Vec<f32> {
        (0..n)
            .map(|i| amp * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16_000.0).sin())
            .collect()
    }

    #[test]
    fn energy_gate_rejects_silence_keeps_loud() {
        let mut g = EnergyGate::new(-50.0, 0.0, 16_000);
        assert!(!g.is_active(&vec![0.0f32; 16_000]));
        assert!(g.is_active(&tone(16_000, 0.3)));
    }

    #[test]
    fn min_active_ratio_drops_mostly_silent() {
        let total = 16_000 * 30;
        let mut buf = vec![0.0f32; total];
        let t = tone(total / 50, 0.3); // ~2% active
        buf[..t.len()].copy_from_slice(&t);
        assert!(EnergyGate::new(-50.0, 0.0, 16_000).is_active(&buf));
        assert!(!EnergyGate::new(-50.0, 0.05, 16_000).is_active(&buf));
    }

    #[cfg(feature = "silero")]
    #[test]
    fn silero_loads_and_scores_silence_inactive() {
        let mut vad = SileroVad::new(0.5, 0.0).expect("silero init");
        assert!(!vad.is_active(&vec![0.0f32; 16_000]));
    }
}
