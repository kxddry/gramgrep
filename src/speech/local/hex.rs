//! Timing and audio preparation adapted from anomalyco/hex v3.9.1,
//! transcription/{gguf_session,local_transcriber}.rs and dictation.rs.
//! Copyright (c) 2026 Christopher Langton. See src/models/HEX-LICENSE.
use super::RATE;
use std::ops::Range;

const QUIET_SPAN_SAMPLES: usize = RATE / 10;
const QUIET_SEARCH_SAMPLES: usize = 5 * RATE;
const TIMED_WINDOW_SAMPLES: usize = 30 * RATE;
const MINIMUM_SAMPLES: usize = RATE * 1500 / 1000;
const UNIFIED_TRAILING_SAMPLES: usize = RATE * 400 / 1000;

pub(super) fn prepare(samples: &mut Vec<f32>, unified: bool) {
    let extra = if unified { UNIFIED_TRAILING_SAMPLES } else { 0 };
    samples.resize(samples.len().max(MINIMUM_SAMPLES) + extra, 0.);
}

// Hex's timed file path cuts near pauses and keeps the original sample
// position for each chunk, including when a preceding chunk is silent.
pub(super) fn timed_ranges(samples: &[f32], max_ms: i64) -> Vec<Range<usize>> {
    let limit = usize::try_from(max_ms)
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(RATE / 1000))
        .map_or(TIMED_WINDOW_SAMPLES, |n| n.min(TIMED_WINDOW_SAMPLES));
    chunk_ranges(samples, limit)
}

fn quiet_cut(samples: &[f32], max_samples: usize) -> usize {
    let max_samples = max_samples.max(1);
    let search = QUIET_SEARCH_SAMPLES.min(max_samples / 2).max(1);
    let span = QUIET_SPAN_SAMPLES.min(search);
    let quiet =
        max_samples - search + quietest_span(&samples[max_samples - search..max_samples], span);
    quiet.max(1)
}

fn chunk_ranges(samples: &[f32], max_samples: usize) -> Vec<Range<usize>> {
    let max_samples = max_samples.max(1);
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < samples.len() {
        if samples.len() - start <= max_samples {
            ranges.push(start..samples.len());
            break;
        }
        let cut = start + quiet_cut(&samples[start..], max_samples);
        ranges.push(start..cut);
        start = cut;
    }
    ranges
}

fn quietest_span(samples: &[f32], span: usize) -> usize {
    if samples.is_empty() {
        return 0;
    }
    let span = span.clamp(1, samples.len());

    let sample_energy = |sample: f32| f64::from(sample) * f64::from(sample);
    let mut energy = samples[..span]
        .iter()
        .copied()
        .map(sample_energy)
        .sum::<f64>();
    let mut quietest = energy;
    let mut quietest_start = 0;
    for next in 1..=samples.len() - span {
        let leaving = sample_energy(samples[next - 1]);
        let entering = sample_energy(samples[next + span - 1]);
        energy += entering - leaving;
        if energy <= quietest {
            quietest = energy;
            quietest_start = next;
        }
    }
    quietest_start + span / 2
}
