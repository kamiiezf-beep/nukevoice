//! The numbers the README quotes, in one place.
//!
//! These live in the library rather than in the measurement example so that the
//! offline renderer and the published tables compute them the same way. A metric
//! with two implementations is a metric that will disagree with itself eventually.
//!
//! All of these are offline measurements of a finished buffer. Nothing here runs
//! on an audio thread.

use crate::{measure_lufs, FULL_SCALE, SAMPLE_RATE};

/// Short-term loudness across 400 ms windows, hopping 100 ms. Pauses are
/// included on purpose: spread is about the material, not about the meter.
pub fn windows_lufs(pcm: &[i16]) -> Vec<f32> {
    let window = SAMPLE_RATE as usize * 400 / 1000;
    let hop = SAMPLE_RATE as usize * 100 / 1000;
    if pcm.len() < window {
        return vec![measure_lufs(pcm)];
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start + window <= pcm.len() {
        out.push(measure_lufs(&pcm[start..start + window]));
        start += hop;
    }
    out
}

fn percentile(sorted: &[f32], p: f32) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f32 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Loud-to-quiet gap in LU: the 90th minus the 10th percentile of short-term
/// loudness. Windows below −50 LUFS are dropped first, so this measures syllable
/// spread rather than pause length.
///
/// The first second is skipped: every processor starts cold, and measuring the
/// fade-in is measuring the start of a file rather than the behaviour of a
/// processor.
pub fn spread_lu(pcm: &[i16]) -> f32 {
    let first = SAMPLE_RATE as usize;
    if pcm.len() <= first + SAMPLE_RATE as usize {
        return 0.0;
    }
    let mut values: Vec<f32> = windows_lufs(&pcm[first..])
        .into_iter()
        .filter(|&l| l > -50.0)
        .collect();
    if values.len() < 4 {
        return 0.0;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    percentile(&values, 0.9) - percentile(&values, 0.1)
}

/// Samples within half a dB of the rail, as a percentage of the file.
///
/// This is the honest distortion proxy for a fixed-ceiling comparison: it is
/// literally "how much of this output is wall".
pub fn rail_pct(pcm: &[i16]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    // The rail is 32767; half a dB down from full scale is about 30850.
    let near = pcm.iter().filter(|&&s| s.abs() >= 30_850).count();
    100.0 * near as f32 / pcm.len() as f32
}

/// Energy in the sample-to-sample difference, relative to the signal, in dB.
///
/// Secondary reading only. It rises when a waveform gets corners, but it is
/// dominated by whatever high-frequency content the source already had, so on a
/// bright signal it under-reports clipping. [`rail_pct`] is the number to trust.
pub fn edge_energy_db(pcm: &[i16]) -> f32 {
    let mut signal = 0.0_f64;
    let mut edge = 0.0_f64;
    let mut prev = 0.0_f64;
    for &s in pcm {
        let x = s as f64 / FULL_SCALE as f64;
        signal += x * x;
        let d = x - prev;
        edge += d * d;
        prev = x;
    }
    if signal <= 0.0 || edge <= 0.0 {
        return -100.0;
    }
    (10.0 * (edge / signal).log10()) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rail_is_zero_on_a_normal_signal() {
        assert_eq!(rail_pct(&[0, 1000, -1000, 30_000]), 0.0);
    }

    #[test]
    fn rail_counts_the_wall() {
        // 30850 is half a dB down; 30849 is not.
        let pcm = [32_767, 30_850, 30_849, 0];
        assert!((rail_pct(&pcm) - 50.0).abs() < 1e-4, "{}", rail_pct(&pcm));
    }

    #[test]
    fn spread_is_zero_on_a_short_file() {
        assert_eq!(spread_lu(&vec![0i16; 1000]), 0.0);
    }

    #[test]
    fn a_steady_signal_has_low_spread() {
        let pcm: Vec<i16> = (0..SAMPLE_RATE as usize * 4)
            .map(|i| ((i as f32 * 0.05).sin() * 10_000.0) as i16)
            .collect();
        let spread = spread_lu(&pcm);
        assert!(spread < 2.0, "steady tone spread {spread}");
    }

    #[test]
    fn a_gated_signal_has_more_spread_than_a_steady_one() {
        let steady: Vec<i16> = (0..SAMPLE_RATE as usize * 4)
            .map(|i| ((i as f32 * 0.05).sin() * 10_000.0) as i16)
            .collect();
        // The same tone, muted for a third of every second.
        let gated: Vec<i16> = steady
            .iter()
            .enumerate()
            .map(|(i, &s)| {
                if (i / (SAMPLE_RATE as usize / 3)) % 2 == 0 {
                    s
                } else {
                    0
                }
            })
            .collect();
        assert!(
            spread_lu(&gated) > spread_lu(&steady),
            "gated {} steady {}",
            spread_lu(&gated),
            spread_lu(&steady)
        );
    }

    #[test]
    fn edges_rise_when_a_signal_is_clipped() {
        let clean: Vec<i16> = (0..SAMPLE_RATE as usize)
            .map(|i| ((i as f32 * 0.02).sin() * 20_000.0) as i16)
            .collect();
        let clipped: Vec<i16> = clean.iter().map(|&s| (s as i32 * 4).clamp(-32767, 32767) as i16).collect();
        assert!(
            edge_energy_db(&clipped) > edge_energy_db(&clean),
            "clipped {} clean {}",
            edge_energy_db(&clipped),
            edge_energy_db(&clean)
        );
    }
}
