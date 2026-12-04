//! The loudness rider.
//!
//! A limiter alone does not make you louder, it only stops you going over. What
//! makes quiet syllables audible is a slow gain that rides the *short-term
//! loudness* toward a target instead of following the waveform.
//!
//! The controller is deliberately built around gain reduction rather than
//! around a raw target level. The reason is that "how much is the limiter
//! working" is the only thing that matters at the ceiling:
//!
//! * If the limiter is barely reducing anything, there is unused headroom and
//!   the rider lifts the gain.
//! * If the limiter is working hard, the peaks are already at the ceiling and
//!   more input gain buys nothing except more distortion. The rider backs off.
//!
//! So the rider drives the limiter to a *target reduction*, and holds it there.
//! Speech with 3 dB of steady limiter action on the peaks is loud and clean;
//! speech with 15 dB is a wall of pump.
//!
//! The measurement window is 400 ms, which is the short-term window in
//! EBU R128, so "loudness" here means the same thing it means on a meter.

use crate::kweight::{mean_square_to_lufs, KWeight};

/// 400 ms of short-term loudness, per EBU Tech 3341.
pub const SHORT_TERM_MS: f32 = 400.0;

/// The rider's speed. Slow: about a second to close a 6 dB gap. Anything faster
/// is audible as breathing on speech.
pub const DEFAULT_SPEED_DB_PER_SEC: f32 = 6.0;

/// How much limiter reduction we want to see, on average. Below 2 dB nothing is
/// being gained; above 8 dB speech starts to sound squashed.
pub const DEFAULT_TARGET_REDUCTION_DB: f32 = 4.0;

/// Upper bound on the rider, so a silent room cannot ride the gain to +60 dB
/// and then blow up on the next word. The bound is generous on purpose: the
/// limiter guarantees the ceiling regardless of how far the rider travels, so
/// travel costs nothing but a moment of extra limiting. The thing that keeps
/// room tone from being lifted is `SILENCE_FLOOR_LUFS`, not this.
pub const DEFAULT_MAX_GAIN_DB: f32 = 36.0;

/// Nothing below this short-term level counts as speech to ride. -60 LUFS is
/// room tone.
pub const SILENCE_FLOOR_LUFS: f32 = -60.0;

/// The gate the rider actually closes on, as block RMS in dBFS.
///
/// Two measurements, two jobs. The 400 ms K-weighted figure is the *level*
/// because that is what the ear calls loudness, but as a gate it is uselessly
/// slow: after the last word it takes a couple of seconds to drift down to the
/// floor, and for those seconds a controller watching it keeps lifting. Then the
/// next word arrives already too loud.
///
/// So the gate is the block's own RMS, which is zero the instant the room goes
/// quiet. -50 dBFS is below a speaking voice at any sane mic gain and above
/// most room tone.
pub const GATE_DBFS: f32 = -50.0;

/// Where the rider puts the signal when it first hears speech. Short-term
/// loudness around -17 LUFS is a voice that sits forward in a mix without
/// sounding squashed.
///
/// This exists because a controller that starts at 0 dB of gain and walks up at
/// its normal speed takes *seconds* to arrive, and for those seconds the first
/// words of the call are quiet. That fade-in is not a property of the material,
/// it is a property of starting from a guess. So the rider measures once, seeds
/// itself, and lets the controller do the rest.
pub const DEFAULT_TARGET_LUFS: f32 = -17.0;

/// How much speech the rider listens to before it seeds its gain.
const WARMUP_SECONDS: f32 = 0.4;

#[derive(Clone, Debug)]
pub struct LoudnessRider {
    kweight: KWeight,
    /// One-pole on the K-weighted power, time constant = short-term window.
    power_coeff: f32,
    power: f32,
    /// Rider gain in dB, and its target.
    gain_db: f32,
    speed: f32,
    target_reduction_db: f32,
    max_gain_db: f32,
    min_gain_db: f32,
    target_lufs: f32,
    /// Seconds of above-floor speech seen since the last reset.
    signal_seconds: f32,
    warmed: bool,
    enabled: bool,
    last_lufs: f32,
}

impl LoudnessRider {
    pub fn new(sample_rate: u32) -> Self {
        let window = sample_rate as f32 * SHORT_TERM_MS / 1000.0;
        Self {
            kweight: KWeight::new(),
            power_coeff: 1.0 / window,
            power: 0.0,
            gain_db: 0.0,
            speed: DEFAULT_SPEED_DB_PER_SEC,
            target_reduction_db: DEFAULT_TARGET_REDUCTION_DB,
            max_gain_db: DEFAULT_MAX_GAIN_DB,
            min_gain_db: -18.0,
            target_lufs: DEFAULT_TARGET_LUFS,
            signal_seconds: 0.0,
            warmed: false,
            enabled: true,
            last_lufs: SILENCE_FLOOR_LUFS,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.gain_db = 0.0;
            self.power = 0.0;
            self.signal_seconds = 0.0;
            self.warmed = false;
            self.kweight.reset();
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_target_reduction_db(&mut self, db: f32) {
        self.target_reduction_db = db.clamp(0.0, 12.0);
    }

    pub fn set_max_gain_db(&mut self, db: f32) {
        self.max_gain_db = db.clamp(0.0, 60.0);
    }

    pub fn set_target_lufs(&mut self, lufs: f32) {
        self.target_lufs = lufs.clamp(-40.0, -5.0);
    }

    pub fn target_lufs(&self) -> f32 {
        self.target_lufs
    }

    pub fn warmed(&self) -> bool {
        self.warmed
    }

    /// The ride in force, in dB. A meter shows this; it is the number that
    /// explains why the signal got louder.
    pub fn gain_db(&self) -> f32 {
        self.gain_db
    }

    /// Short-term loudness of the *input*, as last measured.
    pub fn short_term_lufs(&self) -> f32 {
        self.last_lufs
    }

    pub fn reset(&mut self) {
        self.kweight.reset();
        self.power = 0.0;
        self.gain_db = 0.0;
        self.signal_seconds = 0.0;
        self.warmed = false;
        self.last_lufs = SILENCE_FLOOR_LUFS;
    }

    /// One control tick. `reduction_db` is the limiter's gain reduction over the
    /// block just finished, in dB as a positive number.
    pub fn update(&mut self, samples: &[f32], reduction_db: f32, block_seconds: f32) {
        if !self.enabled || samples.is_empty() {
            return;
        }

        // Accumulate K-weighted power over the block.
        let mut raw = 0.0_f64;
        for &sample in samples {
            let weighted = self.kweight.run(sample);
            self.power += self.power_coeff * (weighted * weighted - self.power);
            raw += (sample as f64) * (sample as f64);
        }
        self.last_lufs = mean_square_to_lufs(self.power);

        // Fast gate first, so a pause freezes the gain instead of letting the
        // slow meter drift and the controller keep climbing into the silence.
        let block_rms = (raw / samples.len() as f64).sqrt() as f32;
        if block_rms <= 10f32.powf(GATE_DBFS / 20.0) {
            return;
        }

        // Room tone is not a quiet syllable; do not ride it up.
        if self.last_lufs < SILENCE_FLOOR_LUFS {
            return;
        }

        // First arrival of speech: place the gain where the material actually
        // sits, instead of walking there from zero.
        if !self.warmed {
            self.signal_seconds += block_seconds;
            if self.signal_seconds >= WARMUP_SECONDS {
                self.gain_db = (self.target_lufs - self.last_lufs).clamp(self.min_gain_db, self.max_gain_db);
                self.warmed = true;
            }
            return;
        }

        // Positive = the limiter is working harder than we want, so come down.
        let error_db = reduction_db - self.target_reduction_db;
        let step = self.speed * block_seconds;

        // The controller is asymmetric on purpose. Coming down has to be at
        // least as quick as going up, or a shout takes a second to stop
        // squeezing.
        let move_db = if error_db > 0.0 {
            (error_db * 0.6).min(step * 3.0)
        } else {
            (-error_db * 0.25).min(step)
        };
        let direction = if error_db > 0.0 { -1.0 } else { 1.0 };

        let target = (self.gain_db + direction * move_db).clamp(self.min_gain_db, self.max_gain_db);
        self.gain_db = target;
    }

    /// Linear gain, ready to multiply.
    #[inline]
    pub fn gain(&self) -> f32 {
        10f32.powf(self.gain_db / 20.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speech_like(n: usize) -> Vec<f32> {
        // Amplitude-modulated tones: about as close to a sentence as a test can
        // get without carrying a recording.
        (0..n)
            .map(|i| {
                let t = i as f32 / 48_000.0;
                let syllable = (2.0 * std::f32::consts::PI * 3.0 * t).sin().max(0.0);
                let carrier = (2.0 * std::f32::consts::PI * 220.0 * t).sin();
                syllable * carrier * 0.3
            })
            .collect()
    }

    /// A rider that has already heard enough speech to place itself.
    fn warmed(level: f32) -> LoudnessRider {
        let mut rider = LoudnessRider::new(48_000);
        let block: Vec<f32> = speech_like(9600).iter().map(|s| s * level).collect();
        for _ in 0..4 {
            rider.update(&block, 0.0, 0.2);
        }
        assert!(rider.warmed(), "did not warm up");
        rider
    }

    #[test]
    fn it_seeds_itself_instead_of_fading_in() {
        // A quiet mic needs a big lift, and it should get it within the first
        // few hundred milliseconds rather than a few seconds.
        let mut rider = LoudnessRider::new(48_000);
        let block: Vec<f32> = speech_like(9600).iter().map(|s| s * 0.03).collect();
        for _ in 0..2 {
            rider.update(&block, 0.0, 0.2);
        }
        assert!(rider.warmed());
        assert!(
            rider.gain_db() > 15.0,
            "seeded at only {} dB for a quiet mic",
            rider.gain_db()
        );
    }

    #[test]
    fn warm_up_respects_its_own_travel_limits() {
        let mut rider = LoudnessRider::new(48_000);
        rider.set_max_gain_db(2.0);
        let block: Vec<f32> = speech_like(9600).iter().map(|s| s * 0.05).collect();
        for _ in 0..4 {
            rider.update(&block, 0.0, 0.2);
        }
        assert!(rider.warmed(), "did not warm up");
        assert!(rider.gain_db() <= 2.0 + 1e-3, "{}", rider.gain_db());
    }

    #[test]
    fn a_pause_freezes_the_gain_instead_of_letting_it_creep() {
        // The old slow meter kept climbing for seconds after the last word,
        // which made the next word arrive too loud.
        let mut rider = warmed(1.0);
        let placed = rider.gain_db();
        let silence = vec![0.0_f32; 4800]; // 100 ms
        for _ in 0..30 {
            rider.update(&silence, 0.0, 0.1);
        }
        assert!(
            (rider.gain_db() - placed).abs() < 1e-6,
            "crept from {placed} to {} during a 3 s pause",
            rider.gain_db()
        );
    }

    #[test]
    fn the_rider_comes_down_when_the_limiter_works_hard() {
        let mut rider = warmed(1.0);
        let before = rider.gain_db();
        let block = speech_like(9600); // 200 ms
        // 12 dB of limiter reduction, target is 4.
        rider.update(&block, 12.0, 0.2);
        assert!(
            rider.gain_db() < before,
            "gain went up: {} -> {}",
            before,
            rider.gain_db()
        );
    }

    #[test]
    fn the_rider_goes_up_when_there_is_headroom() {
        let mut rider = warmed(1.0);
        let before = rider.gain_db();
        let block = speech_like(9600);
        rider.update(&block, 0.0, 0.2);
        assert!(rider.gain_db() > before, "gain stayed at {before}");
    }

    #[test]
    fn the_rider_stops_at_the_ceiling_of_its_own_travel() {
        let mut rider = LoudnessRider::new(48_000);
        rider.set_max_gain_db(18.0);
        rider.gain_db = 17.9;
        rider.warmed = true;
        let block = speech_like(9600);
        for _ in 0..1000 {
            rider.update(&block, 0.0, 0.2);
        }
        assert!(rider.gain_db() <= 18.0 + 1e-3, "overshot: {}", rider.gain_db());
    }

    #[test]
    fn silence_does_not_ride() {
        let mut rider = LoudnessRider::new(48_000);
        let block = vec![0.0_f32; 9600];
        for _ in 0..200 {
            rider.update(&block, 0.0, 0.2);
        }
        assert_eq!(rider.gain_db(), 0.0, "rode up on silence");
        assert!(!rider.warmed(), "warmed up on silence");
        assert!(rider.short_term_lufs() <= SILENCE_FLOOR_LUFS);
    }

    #[test]
    fn disabled_is_exactly_zero() {
        let mut rider = LoudnessRider::new(48_000);
        rider.set_enabled(false);
        let block = speech_like(9600);
        rider.update(&block, 0.0, 0.2);
        assert_eq!(rider.gain(), 1.0);
    }

    #[test]
    fn a_long_silence_does_not_unwarm_the_rider() {
        // Leaving and rejoining a call should not cause a second fade-in.
        let mut rider = warmed(0.2);
        let placed = rider.gain_db();
        let silence = vec![0.0_f32; 48_000 * 2];
        for _ in 0..10 {
            rider.update(&silence, 0.0, 0.2);
        }
        assert!(rider.warmed());
        assert!((rider.gain_db() - placed).abs() < 1e-6);
    }
    #[test]
    fn it_converges_to_the_target_reduction() {
        // Feed it a steady 4 dB of limiter action and it should stop moving
        // once it has settled - no hunting.
        let block = speech_like(9600);
        let mut rider = warmed(1.0);
        for _ in 0..400 {
            rider.update(&block, 4.0, 0.2);
        }
        let settled = rider.gain_db();
        for _ in 0..100 {
            rider.update(&block, 4.0, 0.2);
        }
        assert!(
            (rider.gain_db() - settled).abs() < 1e-3,
            "hunting: {settled} -> {}",
            rider.gain_db()
        );
    }
}
