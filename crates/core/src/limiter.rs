//! Lookahead peak limiter.
//!
//! The point of the lookahead is that the gain reduction is already in place by
//! the time the peak reaches the output, so the limiter never overshoots and
//! never has to clamp: no clipped sample ever leaves this stage.
//!
//! How it works, per sample:
//!
//! 1. Ask for the gain that this sample alone would need:
//!    `desired = min(1, ceiling / |x|)`.
//! 2. Keep a sliding minimum of `desired` across the whole lookahead window,
//!    using a monotonic deque. That is `safe`: the smallest gain any sample in
//!    the window is going to need.
//! 3. Apply `safe` to the sample from `lookahead` frames ago.
//!
//! Because `safe` is by construction the minimum over every sample that will
//! arrive during the next `lookahead` frames, the applied gain can only ever be
//! too low - never too high. Overshoot is impossible, so the output is clamped
//! only as a numerical guard rather than as part of the algorithm.
//!
//! Release is the only audible part. Attack is free, because the value was
//! chosen `lookahead` frames ahead of time. Release is linear in dB, which is
//! what the ear expects: a gain that lets go at the same *proportion* per
//! millisecond regardless of how deep the reduction went.

use std::collections::VecDeque;

/// Discord's frame is 20 ms at 48 kHz. A lookahead of 5 ms is 240 samples,
/// which is enough to catch a plosive without making the monitor path feel
/// laggy.
pub const DEFAULT_LOOKAHEAD_MS: f32 = 5.0;

/// Full-scale is ±1.0 in float. -0.15 dBFS leaves room for the inter-sample
/// overshoot that the true-peak meter sees but this per-sample meter cannot.
pub const DEFAULT_CEILING: f32 = 0.9825;

/// A release slow enough to not pump on speech, fast enough to recover before
/// the next syllable.
pub const DEFAULT_RELEASE_DB_PER_SEC: f32 = 120.0;

#[derive(Clone, Debug)]
pub struct Limiter {
    lookahead: usize,
    ceiling: f32,
    /// Linear gain step applied once per sample during release.
    release_step: f32,
    /// The delayed signal itself.
    delay: Vec<f32>,
    delay_pos: usize,
    /// Indices into the incoming stream, kept in increasing order of `desired`.
    window: VecDeque<(u64, f32)>,
    /// Absolute sample counter, so the window can expire entries by age rather
    /// than by position in a wrapping buffer.
    clock: u64,
    /// The gain currently in force.
    gain: f32,
    /// Peak reduction seen since the last `take_reduction`, in dB, as a
    /// positive number.
    peak_reduction_db: f32,
}

impl Limiter {
    pub fn new(sample_rate: u32, lookahead_ms: f32, ceiling: f32, release_db_per_sec: f32) -> Self {
        let lookahead = ((sample_rate as f32 * lookahead_ms / 1000.0).round() as usize).max(1);
        let ceiling = ceiling.clamp(0.05, 1.0);
        let release_step = 10f32.powf(release_db_per_sec / (20.0 * sample_rate as f32));
        Self {
            lookahead,
            ceiling,
            release_step,
            delay: vec![0.0; lookahead],
            delay_pos: 0,
            window: VecDeque::with_capacity(lookahead + 1),
            clock: 0,
            gain: 1.0,
            peak_reduction_db: 0.0,
        }
    }

    pub fn with_defaults(sample_rate: u32) -> Self {
        Self::new(
            sample_rate,
            DEFAULT_LOOKAHEAD_MS,
            DEFAULT_CEILING,
            DEFAULT_RELEASE_DB_PER_SEC,
        )
    }

    pub fn lookahead(&self) -> usize {
        self.lookahead
    }

    pub fn ceiling(&self) -> f32 {
        self.ceiling
    }

    pub fn set_ceiling(&mut self, ceiling: f32) {
        self.ceiling = ceiling.clamp(0.05, 1.0);
    }

    /// The strongest gain reduction applied since this was last called, in dB
    /// as a positive number. A meter reads this.
    pub fn take_reduction(&mut self) -> f32 {
        let value = self.peak_reduction_db;
        self.peak_reduction_db = 0.0;
        value
    }

    pub fn reset(&mut self) {
        self.delay.iter_mut().for_each(|s| *s = 0.0);
        self.window.clear();
        self.clock = 0;
        self.delay_pos = 0;
        self.gain = 1.0;
        self.peak_reduction_db = 0.0;
    }

    #[inline]
    fn push_desired(&mut self, desired: f32) {
        // Drop anything at least as loud as the new sample: it can never be the
        // minimum again while this one is in the window.
        while let Some(&(_, back)) = self.window.back() {
            if back >= desired {
                self.window.pop_back();
            } else {
                break;
            }
        }
        self.window.push_back((self.clock, desired));

        // Expire entries that have left the window.
        let oldest = self.clock.saturating_sub(self.lookahead as u64);
        while let Some(&(stamp, _)) = self.window.front() {
            if stamp < oldest {
                self.window.pop_front();
            } else {
                break;
            }
        }
    }

    #[inline]
    fn step(&mut self, x: f32) -> f32 {
        let magnitude = x.abs();
        let desired = if magnitude > self.ceiling {
            self.ceiling / magnitude
        } else {
            1.0
        };

        self.push_desired(desired);

        // The delayed sample is what comes out now; the window minimum is the
        // safest gain for it.
        let delayed = self.delay[self.delay_pos];
        self.delay[self.delay_pos] = x;
        self.delay_pos += 1;
        if self.delay_pos == self.lookahead {
            self.delay_pos = 0;
        }

        let safe = self
            .window
            .front()
            .map(|&(_, gain)| gain)
            .unwrap_or(1.0)
            .min(1.0);

        let applied = if safe < self.gain {
            // Attack: immediate. The lookahead already covered it.
            safe
        } else {
            // Release: linear in dB, but never above what is safe.
            (self.gain * self.release_step).min(safe)
        };
        self.gain = applied;

        if applied < 1.0 {
            let reduction_db = -20.0 * applied.log10();
            if reduction_db > self.peak_reduction_db {
                self.peak_reduction_db = reduction_db;
            }
        }

        self.clock += 1;

        let out = delayed * applied;
        // Numerical guard only. With a correct window this never fires; it
        // exists so a denormal or a NaN cannot leave the stage.
        if out.is_finite() {
            out.clamp(-self.ceiling, self.ceiling)
        } else {
            0.0
        }
    }

    /// In-place over one block of interleaved-free mono samples.
    pub fn process(&mut self, samples: &mut [f32]) {
        for sample in samples.iter_mut() {
            *sample = self.step(*sample);
        }
    }

    /// How many frames of latency this introduces. The caller has to account
    /// for it if it is aligning anything else against the stream.
    pub fn latency_frames(&self) -> usize {
        self.lookahead
    }
}

/// Hard-knee safety net used after the limiter, for the one case the limiter
/// cannot see: inter-sample peak. A cubic soft knee over the last 1 dB shaves
/// the overshoot without the audible crunch of a clamp.
#[inline]
pub fn soft_limit(x: f32, ceiling: f32) -> f32 {
    let knee = ceiling * 0.89; // roughly the last 1 dB
    let magnitude = x.abs();
    if magnitude <= knee {
        return x;
    }
    let span = ceiling - knee;
    if span <= 0.0 {
        return x.clamp(-ceiling, ceiling);
    }
    let over = magnitude - knee;
    // tanh-shaped: slope 1 at the knee, 0 at the ceiling.
    let shaped = knee + span * (over / span).tanh();
    shaped.copysign(x).min(ceiling)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn impulse_train(n: usize, amplitude: f32, every: usize) -> Vec<f32> {
        let mut v = vec![0.02_f32; n];
        let mut i = every;
        while i < n {
            v[i] = amplitude;
            i += every;
        }
        v
    }

    /// The whole contract of the limiter in one assertion: nothing leaves above
    /// the ceiling, ever, for any input.
    #[test]
    fn never_exceeds_the_ceiling() {
        let ceiling = 0.9;
        let mut limiter = Limiter::new(48_000, 5.0, ceiling, 120.0);
        let mut block = impulse_train(48_000, 40.0, 97);
        limiter.process(&mut block);
        let worst = block.iter().fold(0.0_f32, |m, s| m.max(s.abs()));
        assert!(worst <= ceiling + 1e-6, "peak {worst} above {ceiling}");
    }

    /// The real measure of "is this clipping": harmonic distortion. A limiter
    /// moves the gain over milliseconds, so its distortion is small and sits
    /// below the fundamental. A clamp corners the waveform, so it sprays energy
    /// into every harmonic. Same ceiling, very different spectrum.
    #[test]
    fn a_limited_sine_is_much_cleaner_than_a_clipped_one() {
        let ceiling = 0.9;
        // 200 Hz divides 48 kHz exactly, so a whole number of periods can be
        // measured and the transform has no leakage to explain away.
        let freq = 200.0f32;
        let period = 240usize;
        let n = 48_000;
        let source: Vec<f32> = (0..n)
            .map(|i| {
                let phase = 2.0 * std::f32::consts::PI * freq * (i as f32) / 48_000.0;
                phase.sin() * 9.0 // ~19 dB over the ceiling
            })
            .collect();

        /// Residual after the best-fit fundamental, relative to total energy.
        fn thd_db(signal: &[f32], start: usize, freq: f32, rate: f32) -> f32 {
            let omega = 2.0 * std::f64::consts::PI * freq as f64 / rate as f64;
            let (mut re, mut im) = (0.0_f64, 0.0_f64);
            for (k, &s) in signal.iter().enumerate() {
                let phase = omega * (start + k) as f64;
                re += s as f64 * phase.cos();
                im += s as f64 * phase.sin();
            }
            let count = signal.len() as f64;
            // A*sin(t + phi): re collects A*sin(phi), im collects A*cos(phi).
            let amplitude = 2.0 * (re * re + im * im).sqrt() / count;
            let phi = re.atan2(im);
            let mut residual = 0.0_f64;
            let mut total = 0.0_f64;
            for (k, &s) in signal.iter().enumerate() {
                let phase = omega * (start + k) as f64;
                let fitted = amplitude * (phase + phi).sin();
                residual += (s as f64 - fitted).powi(2);
                total += (s as f64).powi(2);
            }
            (10.0 * (residual / total).log10()) as f32
        }

        let mut limiter = Limiter::new(48_000, 5.0, ceiling, 120.0);
        let mut limited = source.clone();
        limiter.process(&mut limited);

        let clipped: Vec<f32> = source
            .iter()
            .map(|s| s.clamp(-ceiling, ceiling))
            .collect();

        // Past the lookahead and the release settling, over whole periods.
        let start = n / 2;
        let periods = 50;
        let len = periods * period;
        let limited_thd = thd_db(&limited[start..start + len], start, freq, 48_000.0);
        let clipped_thd = thd_db(&clipped[start..start + len], start, freq, 48_000.0);

        assert!(
            limited_thd + 10.0 < clipped_thd,
            "limiter {limited_thd:.1} dB THD vs clamp {clipped_thd:.1} dB - not clean enough"
        );

        let peak = limited.iter().fold(0.0_f32, |m, s| m.max(s.abs()));
        assert!(peak <= ceiling + 1e-6, "peak {peak}");
    }

    /// Quiet material must pass through untouched. A limiter that attenuates
    /// everything is a pad, not a limiter.
    #[test]
    fn quiet_material_is_untouched_next_to_nothing() {
        let mut limiter = Limiter::new(48_000, 5.0, 0.98, 120.0);
        let mut block: Vec<f32> = (0..4800)
            .map(|i| 0.05 * (i as f32 * 0.01).sin())
            .collect();
        let before = block.clone();
        limiter.process(&mut block);
        // Compare after the lookahead delay has drained.
        let latency = limiter.latency_frames();
        for i in latency * 2..block.len() {
            let want = before[i - latency];
            assert!(
                (block[i] - want).abs() < 1e-5,
                "sample {i} moved: {} vs {want}",
                block[i]
            );
        }
    }

    /// Release has to bring the gain back, or a single transient would duck the
    /// rest of the call.
    #[test]
    fn gain_recovers_after_a_transient() {
        let mut limiter = Limiter::new(48_000, 5.0, 0.9, 120.0);
        let mut block = vec![0.0_f32; 48_000];
        block[100] = 30.0;
        for i in 200..48_000 {
            block[i] = 0.2;
        }
        limiter.process(&mut block);
        // By the end, a 0.2 signal must be passing at full level again.
        let tail_peak = block[47_000..].iter().fold(0.0_f32, |m, s| m.max(s.abs()));
        assert!(
            (tail_peak - 0.2).abs() < 0.01,
            "tail peak {tail_peak} - gain did not recover"
        );
    }

    #[test]
    fn reduction_is_reported_in_db() {
        let mut limiter = Limiter::new(48_000, 5.0, 0.5, 120.0);
        let mut block = vec![1.0_f32; 4800];
        limiter.process(&mut block);
        let reduction = limiter.take_reduction();
        // 1.0 into a 0.5 ceiling is 6.02 dB.
        assert!(
            (reduction - 6.0206).abs() < 0.2,
            "reported {reduction} dB"
        );
    }

    #[test]
    fn a_nan_does_not_survive() {
        let mut limiter = Limiter::new(48_000, 5.0, 0.9, 120.0);
        let mut block = vec![f32::NAN, 0.1, f32::INFINITY, 0.1];
        limiter.process(&mut block);
        assert!(block.iter().all(|s| s.is_finite()), "{block:?}");
    }

    #[test]
    fn soft_limit_leaves_small_signals_alone() {
        for &x in &[0.0_f32, 0.1, -0.1, 0.5, -0.5] {
            assert!((soft_limit(x, 0.98) - x).abs() < 1e-6, "moved {x}");
        }
    }

    #[test]
    fn soft_limit_caps_without_a_hard_corner() {
        let ceiling = 0.98;
        let a = soft_limit(0.980, ceiling);
        let b = soft_limit(0.981, ceiling);
        let c = soft_limit(2.0, ceiling);
        assert!(a <= ceiling && b <= ceiling && c <= ceiling);
        // Continuous at the ceiling: two nearly equal inputs stay nearly equal.
        assert!((a - b).abs() < 0.01, "{a} vs {b}");
    }
}
