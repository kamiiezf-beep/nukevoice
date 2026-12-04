//! `nukevoice-core` - the audio half of nukevoice.
//!
//! # Why this is not "gain and clamp"
//!
//! Discord drops anything outside ±32767, and every voice tool hits that wall.
//! That much is true and it is not going to change. What *is* a choice is what
//! happens on the way to the wall.
//!
//! A `x2` or `x10` module multiplies the samples and lets them clip. Clipping is
//! the worst possible use of a fixed ceiling: it adds broadband distortion that
//! the ear reads as "loud but bad", it eats the very headroom that carries
//! intelligibility, and it does nothing for the quiet parts of a sentence -
//! which is where words actually get lost.
//!
//! This chain spends the same ceiling differently:
//!
//! ```text
//!   i16 -> DC block -> rider gain -> user gain -> lookahead limiter -> soft knee -> i16
//!                            ^                          |
//!                            +------ reduction --------+
//! ```
//!
//! * The **lookahead limiter** never overshoots, because it decides the gain
//!   for a sample before that sample reaches the output. Nothing is ever
//!   clamped, so nothing is ever distorted by the ceiling itself.
//! * The **rider** watches how hard the limiter is working and lifts or drops
//!   the whole signal to keep that work at a fixed, comfortable amount. Quiet
//!   speech gets lifted; shouts get held. That is the part a static gain
//!   cannot do.
//!
//! The result sits at the same ±32767 ceiling as everything else and measures
//! louder on a short-term loudness meter, because the dynamic range that used
//! to be spent on clipping is spent on the quiet half of the sentence instead.
//!
//! # Rate
//!
//! 48 kHz mono, which is what Discord's voice pipeline runs at. Other rates are
//! refused rather than silently mis-measured: the K-weighting coefficients are
//! the published 48 kHz set and are not valid anywhere else.

#![deny(unsafe_code)]
#![deny(clippy::all)]

pub mod kweight;
pub mod limiter;
pub mod metrics;
pub mod rider;
pub mod ini;
pub mod wav;

pub use kweight::{mean_square_to_lufs, KWeight, SAMPLE_RATE};
pub use limiter::{soft_limit, Limiter};
pub use rider::LoudnessRider;
pub use ini::{Ini, IniError, IniErrorKind};
pub use metrics::{edge_energy_db, rail_pct, spread_lu, windows_lufs};
pub use wav::{Wav, WavError};

/// Full-scale for int16.
pub const FULL_SCALE: f32 = 32768.0;

/// Discord's nominal frame: 20 ms at 48 kHz.
pub const FRAME_SAMPLES: usize = 960;

/// Everything a caller can turn.
#[derive(Clone, Debug)]
pub struct Settings {
    /// Straight gain applied before the limiter. 1.0 is "off".
    pub gain: f32,
    /// Peak the chain is allowed to reach, in dBFS. Must be below 0 so the
    /// int16 conversion never round-trips back over the ceiling.
    pub ceiling_db: f32,
    /// Lookahead in milliseconds.
    pub lookahead_ms: f32,
    /// Let the rider move the gain on its own.
    pub ride: bool,
    /// Limiter reduction the rider aims to hold, in dB.
    pub target_reduction_db: f32,
    /// Short-term loudness the rider seeds toward on first speech, LUFS.
    pub target_lufs: f32,
    /// Ceiling on how far the rider may lift.
    pub max_ride_db: f32,
    /// One-pole high-pass corner. 20 Hz kills mic offset and desk rumble
    /// without touching the lowest voice harmonic.
    pub dc_hz: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            gain: 1.0,
            ceiling_db: -0.15,
            lookahead_ms: limiter::DEFAULT_LOOKAHEAD_MS,
            ride: true,
            target_reduction_db: rider::DEFAULT_TARGET_REDUCTION_DB,
            target_lufs: rider::DEFAULT_TARGET_LUFS,
            max_ride_db: rider::DEFAULT_MAX_GAIN_DB,
            dc_hz: 20.0,
        }
    }
}

/// One-pole DC blocker. Not a real high-pass, but it is one multiply and one
/// add per sample and it removes the offset that would otherwise cost headroom
/// on every single frame.
#[derive(Clone, Copy, Debug)]
struct DcBlock {
    coeff: f32,
    prev_in: f32,
    prev_out: f32,
}

impl DcBlock {
    fn new(sample_rate: u32, hz: f32) -> Self {
        let coeff = (-2.0 * std::f32::consts::PI * hz / sample_rate as f32).exp();
        Self {
            coeff,
            prev_in: 0.0,
            prev_out: 0.0,
        }
    }

    #[inline]
    fn run(&mut self, x: f32) -> f32 {
        let y = x - self.prev_in + self.coeff * self.prev_out;
        self.prev_in = x;
        self.prev_out = if y.is_finite() { y } else { 0.0 };
        y
    }

    fn reset(&mut self) {
        self.prev_in = 0.0;
        self.prev_out = 0.0;
    }
}

/// The whole chain. Holds no allocation after construction and does no work in
/// `process` that is not arithmetic, so it is safe to call from the audio
/// thread.
#[derive(Clone, Debug)]
pub struct VoiceChain {
    settings: Settings,
    dc: DcBlock,
    limiter: Limiter,
    rider: LoudnessRider,
    scratch: Vec<f32>,
    /// Output of the last block, so the rider's meter sees what was actually
    /// sent rather than what came in.
    meters: Meters,
    sample_rate: u32,
}

/// Read-only numbers for a UI. All of these describe the block just finished.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Meters {
    /// Gain reduction the limiter applied, dB, positive.
    pub reduction_db: f32,
    /// How far the rider has moved the gain, dB. Negative is an attenuation.
    pub ride_db: f32,
    /// Short-term loudness of the output, LUFS.
    pub short_term_lufs: f32,
    /// Peak of the output block as a fraction of full scale.
    pub peak: f32,
}

impl VoiceChain {
    pub fn new(sample_rate: u32, settings: Settings) -> Result<Self, &'static str> {
        if sample_rate != SAMPLE_RATE {
            return Err("nukevoice-core only runs at 48 kHz");
        }
        let ceiling = 10f32.powf(settings.ceiling_db / 20.0).clamp(0.05, 1.0);
        let limiter = Limiter::new(
            sample_rate,
            settings.lookahead_ms,
            ceiling,
            limiter::DEFAULT_RELEASE_DB_PER_SEC,
        );
        let mut rider = LoudnessRider::new(sample_rate);
        rider.set_enabled(settings.ride);
        rider.set_target_reduction_db(settings.target_reduction_db);
        rider.set_target_lufs(settings.target_lufs);
        rider.set_max_gain_db(settings.max_ride_db);
        Ok(Self {
            dc: DcBlock::new(sample_rate, settings.dc_hz),
            settings,
            limiter,
            rider,
            scratch: Vec::with_capacity(FRAME_SAMPLES * 4),
            meters: Meters {
                short_term_lufs: rider::SILENCE_FLOOR_LUFS,
                ..Default::default()
            },
            sample_rate,
        })
    }

    pub fn with_defaults() -> Self {
        Self::new(SAMPLE_RATE, Settings::default()).expect("48 kHz is the only supported rate")
    }

    pub fn meters(&self) -> Meters {
        self.meters
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Change settings while running. The limiter's own state is preserved so a
    /// ceiling change does not reset the delay line mid-sentence.
    pub fn apply(&mut self, settings: Settings) {
        if (settings.ceiling_db - self.settings.ceiling_db).abs() > f32::EPSILON {
            let ceiling = 10f32.powf(settings.ceiling_db / 20.0).clamp(0.05, 1.0);
            self.limiter.set_ceiling(ceiling);
        }
        if (settings.dc_hz - self.settings.dc_hz).abs() > f32::EPSILON {
            self.dc = DcBlock::new(self.sample_rate, settings.dc_hz);
        }
        self.rider.set_enabled(settings.ride);
        self.rider.set_target_reduction_db(settings.target_reduction_db);
        self.rider.set_target_lufs(settings.target_lufs);
        self.rider.set_max_gain_db(settings.max_ride_db);
        self.settings = settings;
    }

    pub fn reset(&mut self) {
        self.dc.reset();
        self.limiter.reset();
        self.rider.reset();
        self.meters = Meters {
            short_term_lufs: rider::SILENCE_FLOOR_LUFS,
            ..Default::default()
        };
    }

    /// In-place over one block of interleaved-free mono int16.
    ///
    /// This is the function the hook calls once per Discord frame. It allocates
    /// nothing and takes no locks.
    pub fn process_i16(&mut self, samples: &mut [i16]) {
        if samples.is_empty() {
            return;
        }
        self.scratch.clear();
        self.scratch.reserve(samples.len());

        let ride_gain = if self.settings.ride {
            self.rider.gain()
        } else {
            1.0
        };
        let gain = self.settings.gain * ride_gain;

        for &sample in samples.iter() {
            let x = sample as f32 / FULL_SCALE;
            let x = self.dc.run(x) * gain;
            // A bad setting must not be able to introduce a NaN that survives to
            // the encoder as a click.
            self.scratch.push(if x.is_finite() { x } else { 0.0 });
        }

        self.limiter.process(&mut self.scratch);
        let reduction_db = self.limiter.take_reduction();
        let ceiling = self.limiter.ceiling();

        let mut peak = 0.0_f32;
        for (slot, &value) in samples.iter_mut().zip(self.scratch.iter()) {
            let shaped = soft_limit(value, ceiling);
            peak = peak.max(shaped.abs());
            // Round half away from zero so the quantiser is symmetric; the
            // truncating alternative adds a tiny DC offset on every frame.
            let scaled = (shaped * FULL_SCALE).clamp(-32767.0, 32767.0);
            *slot = (scaled + scaled.signum() * 0.5) as i16;
        }

        let block_seconds = samples.len() as f32 / self.sample_rate as f32;
        self.rider.update(&self.scratch, reduction_db, block_seconds);

        self.meters = Meters {
            reduction_db,
            ride_db: self.rider.gain_db(),
            short_term_lufs: self.rider.short_term_lufs(),
            peak,
        };
    }

    /// Convenience for tests and for the offline verifier: process a whole
    /// buffer in frames.
    pub fn process_all(&mut self, samples: &mut [i16], frame: usize) {
        let frame = frame.max(1);
        for chunk in samples.chunks_mut(frame) {
            self.process_i16(chunk);
        }
    }
}

/// Short-term loudness of a finished buffer, for measurement and for tests.
///
/// Deliberately independent of `VoiceChain`: it must be usable on a plain
/// reference signal that never went through the chain, or the comparison it
/// produces is meaningless.
pub fn measure_lufs(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return rider::SILENCE_FLOOR_LUFS;
    }
    let mut k = KWeight::new();
    let coeff = 1.0 / (SAMPLE_RATE as f32 * rider::SHORT_TERM_MS / 1000.0);
    let mut power = 0.0_f32;
    for &sample in samples {
        let x = sample as f32 / FULL_SCALE;
        let weighted = k.run(x);
        power += coeff * (weighted * weighted - power);
    }
    mean_square_to_lufs(power)
}

/// Peak as a linear fraction of full scale.
pub fn peak_of(samples: &[i16]) -> f32 {
    samples
        .iter()
        .fold(0.0_f32, |m, &s| m.max((s as f32).abs() / FULL_SCALE))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// int16 max is 32767, not 32768. A chain that returns -32768 has produced
    /// a value Discord's marshalling turns into a positive spike.
    #[test]
    fn output_stays_inside_int16() {
        let mut chain = VoiceChain::with_defaults();
        let mut block: Vec<i16> = (0..48_000)
            .map(|i| if i % 50 == 0 { i16::MAX } else { i16::MIN })
            .collect();
        chain.process_all(&mut block, FRAME_SAMPLES);
        assert!(block.iter().all(|&s| s > i16::MIN), "hit -32768");
    }

    #[test]
    fn a_bad_rate_is_refused() {
        assert!(VoiceChain::new(44_100, Settings::default()).is_err());
        assert!(VoiceChain::new(16_000, Settings::default()).is_err());
    }

    #[test]
    fn silence_in_is_silence_out() {
        let mut chain = VoiceChain::with_defaults();
        let mut block = vec![0_i16; 9600];
        chain.process_all(&mut block, FRAME_SAMPLES);
        // The lookahead delay drains fast; nothing should have been invented.
        assert!(block.iter().all(|&s| s.abs() <= 1), "silence grew a signal");
    }

    #[test]
    fn the_chain_runs_at_real_time_speed() {
        // 10 seconds of audio. If this takes longer than the audio it is
        // describing, the audio thread would drop frames.
        let mut chain = VoiceChain::with_defaults();
        let mut block: Vec<i16> = (0..48_000 * 10)
            .map(|i| ((i as f32 * 0.05).sin() * 20_000.0) as i16)
            .collect();
        let start = std::time::Instant::now();
        chain.process_all(&mut block, FRAME_SAMPLES);
        let elapsed = start.elapsed();
        assert!(
            elapsed.as_secs_f32() < 10.0,
            "took {elapsed:?} for ten seconds of audio"
        );
        println!("ten seconds of audio in {elapsed:?}");
    }

    #[test]
    fn meters_report_something_sane() {
        let mut chain = VoiceChain::with_defaults();
        let mut block: Vec<i16> = (0..48_000 * 2)
            .map(|i| ((i as f32 * 0.06).sin() * 24_000.0) as i16)
            .collect();
        chain.process_all(&mut block, FRAME_SAMPLES);
        let m = chain.meters();
        assert!(m.peak <= 1.0, "peak {} over full scale", m.peak);
        assert!(m.reduction_db >= 0.0);
        assert!(m.short_term_lufs < 0.0 && m.short_term_lufs > -80.0);
    }

    #[test]
    fn measure_lufs_agrees_with_the_scale() {
        // Full-scale 1 kHz sine. -3.01 LUFS, by the definition of the scale.
        let amplitude = FULL_SCALE as i16 - 1;
        let buffer: Vec<i16> = (0..SAMPLE_RATE as usize * 2)
            .map(|i| {
                let phase = 2.0 * std::f32::consts::PI * 1000.0 * (i as f32) / SAMPLE_RATE as f32;
                (amplitude as f32 * phase.sin()) as i16
            })
            .collect();
        let lufs = measure_lufs(&buffer);
        assert!((lufs + 3.01).abs() < 0.2, "expected ~-3.01 LUFS, got {lufs}");
    }
}
