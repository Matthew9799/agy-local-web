//! v5.2.1 thinking-stream repetition-trap detector.

use std::time::{Duration, Instant};

use super::sanitize::floor_char_boundary;

/// v5.2.1: anti-loop detection constants for streaming thinking output.
pub const LOOP_DETECTION_WINDOW: usize = 500;
pub const LOOP_DETECTION_MIN_CYCLE: usize = 3;
pub const LOOP_DETECTION_MAX_CYCLE: usize = 200;
pub const LOOP_DETECTION_THRESHOLD: f64 = 0.75;
/// Cooldown between repeat alerts for the SAME ongoing loop episode.
pub const LOOP_DETECTION_COOLDOWN_SECS: f64 = 20.0;
/// System notice prepended to the NEXT LLM request when thinking was detected
/// looping mid-turn (hidden restart — never rendered in the UI).
pub const LOOP_RESTART_NOTICE: &str = "[LOOP-RECOVERY NOTICE] Your previous response detected that your thinking output had entered a repetition loop (the same phrase/cycle repeated many times within the last few hundred characters). Do NOT resume that line of thought: restate the current task state in one or two fresh sentences, then proceed directly with a concrete next step (a tool call or a concise answer). Never repeat text you already produced.";

/// Result of a confident repetition scan over the rolling thinking window.
#[derive(Debug, Clone)]
pub struct LoopScanInfo {
    pub cycle: usize,
    pub repeats: usize,
    pub coverage: f64,
    pub phases: usize,
    pub confidence: f64,
    pub sample: String,
}

/// v5.2.1: client-side dynamic-programming repetition detector for thinking deltas.
///
/// Keeps a rolling window of the last LOOP_DETECTION_WINDOW thought characters
/// and, after each feed, scans every period p (3..=min(max_cycle, n/3)) for
/// the longest run of byte-identical p-sized blocks ending at the window tail:
///
/// * `coverage`: `(run + 1) * p / n` — how much of the recent window the
///   repetition explains;
/// * `phases`: number of independent phase offsets (`0..p-1`) whose characters
///   are ALL identical across the covered span — guards against false
///   positives on legitimately repetitive text (tables, code lists) where
///   only one alignment lines up;
/// * `confidence`: `coverage * phase_bonus`, capped at 1.0 (1 phase -> 0.8,
///   2 -> 0.9, 3+ -> 1.0).
///
/// Confidence >= LOOP_DETECTION_THRESHOLD reports a loop episode. One report
/// per episode, with cooldown-gated re-alerts while the loop continues.
pub struct ThinkingLoopDetector {
    window: usize,
    threshold: f64,
    cooldown: Duration,
    min_cycle: usize,
    max_cycle: usize,
    buf: String,
    last_report: Option<Instant>,
    episodes: u32,
}

impl ThinkingLoopDetector {
    pub fn new() -> Self {
        Self {
            window: LOOP_DETECTION_WINDOW,
            threshold: LOOP_DETECTION_THRESHOLD,
            cooldown: Duration::from_secs_f64(LOOP_DETECTION_COOLDOWN_SECS),
            min_cycle: LOOP_DETECTION_MIN_CYCLE,
            max_cycle: LOOP_DETECTION_MAX_CYCLE,
            buf: String::new(),
            last_report: None,
            episodes: 0,
        }
    }

    /// Append a thought delta, trimming the rolling window to `window` chars.
    pub fn feed(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        self.buf.push_str(delta);
        if self.buf.len() > self.window {
            let cut = self.buf.len() - self.window;
            let cut = floor_char_boundary(&self.buf, cut);
            self.buf.drain(..cut);
        }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.last_report = None;
        self.episodes = 0;
    }

    /// Scan the current window; returns Some(info) on a confident repetition
    /// (cooldown-gated per episode), None otherwise.
    pub fn scan(&mut self) -> Option<LoopScanInfo> {
        let text = self.buf.as_str();
        let n = text.len();
        let max_p = self.max_cycle.min(n / 3);
        if n < self.min_cycle * 3 || max_p < self.min_cycle {
            return None;
        }
        let bytes = text.as_bytes();
        let mut best: Option<LoopScanInfo> = None;
        for p in self.min_cycle..=max_p {
            let tail = &bytes[n - p..];
            let mut run = 0usize;
            let mut i = n as isize - 2 * p as isize;
            while i >= 0 {
                let start = i as usize;
                if &bytes[start..start + p] == tail {
                    run += 1;
                    i -= p as isize;
                } else {
                    break;
                }
            }
            if run < 1 {
                continue;
            }
            let covered = (run + 1) * p;
            let coverage = covered as f64 / n as f64;
            let span_start = (i + p as isize).max(0) as usize;
            let body = &bytes[span_start..span_start + covered];
            let mut phases = 0usize;
            for o in 0..p {
                let seg = &body[o.min(body.len())..];
                if seg.len() < 2 {
                    continue;
                }
                let first = seg[0];
                if seg.iter().step_by(p).all(|&c| c == first) {
                    phases += 1;
                }
            }
            let phase_bonus = if phases <= 1 {
                0.8
            } else if phases == 2 {
                0.9
            } else {
                1.0
            };
            let confidence = (coverage * phase_bonus).min(1.0);
            let cand = LoopScanInfo {
                cycle: p,
                repeats: run + 1,
                coverage: (coverage * 1000.0).round() / 1000.0,
                phases,
                confidence: (confidence * 1000.0).round() / 1000.0,
                sample: text[n - p..].chars().take(80).collect(),
            };
            let better = match &best {
                None => true,
                Some(b) => cand.confidence > b.confidence,
            };
            if better {
                best = Some(cand);
            }
        }
        let best = best?;
        if best.confidence < self.threshold {
            return None;
        }
        if let Some(last) = self.last_report {
            if last.elapsed() < self.cooldown {
                return None;
            }
        }
        self.episodes += 1;
        self.last_report = Some(Instant::now());
        Some(best)
    }
}

impl Default for ThinkingLoopDetector {
    fn default() -> Self {
        Self::new()
    }
}
