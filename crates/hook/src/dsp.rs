//! The effect chain: everything that happens to the microphone between Discord
//! handing us PCM and Opus compressing it.
//!
//! # Shape
//!
//! One [`Chain`], called once per encoded frame with an interleaved `i16` slice.
//! Every stage is either in-place or writes into a small pre-allocated scratch,
//! so the steady state does no allocation at all: the audio thread is the one
//! place in this DLL where a `malloc` is a bug rather than a cost.
//!
//! Stages, in the order they run, and why that order:
//!
//! 1. **gain** - first, so everything after it sees the level the user chose.
//! 2. **drive** - a saturator. Before the reverb, because feeding a reverb a
//!    quiet signal and then distorting it makes the tail clip instead of sing.
//! 3. **telephone** - a fixed 300-3400 Hz band, so the narrow band is what the
//!    reverb diffuses.
//! 4. **reverb** - a Freeverb, scaled from its 44.1 kHz tunings to 48 kHz.
//! 5. **crush** - bit depth and hold. Last of the creative stages: quantising
//!    before the reverb would fill the tail with quantisation noise.
//! 6. **width** - mid/side. Collapsing to mono is `width = 0`.
//! 7. **limiter** - last, and it is not optional in spirit: gain of +40 dB
//!    without a ceiling is a square wave, not a loud voice.
//!
//! # Why the parameters are atomics
//!
//! The panel thread changes them while the encoder thread reads them. Every
//! field is a single `f32` stored as bits, so a snapshot can be one frame stale
//! but can never be torn, and no lock is taken on the audio path.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// The largest channel count the chain keeps independent state for. Discord
/// voice is mono or stereo; 5.1 is six channels of the same processing reusing
/// two sets of reverb tail, which is inaudible as a reuse because the tail is
/// diffuse by construction.
pub const MAX_CHANNELS: usize = 6;

fn load_f32(cell: &AtomicU32) -> f32 {
    f32::from_bits(cell.load(Ordering::Acquire))
}

pub fn store_f32(cell: &AtomicU32, value: f32) {
    cell.store(value.to_bits(), Ordering::Release);
}

/// Public form of [`store_f32`] for the panel, which owns its own sliders and
/// does not go through the `Params` setters (they exist for the copy that has
/// a name for each field, and adding one per field would double the surface for
/// no gain).
pub fn store_bits(cell: &AtomicU32, value: f32) {
    cell.store(value.to_bits(), Ordering::Release);
}

/// The live parameter block. One instance, read by the audio thread, written by
/// the panel.
pub struct Params {
    /// Master switch. Off means the hook calls the original encoder untouched.
    pub enabled: AtomicBool,
    /// Linear gain. `10^(db/20)`.
    pub gain: AtomicU32,
    /// Saturation amount. `1.0` is bypass.
    pub drive: AtomicU32,
    /// Reverb wet fraction, `0.0..1.0`.
    pub reverb_mix: AtomicU32,
    /// Reverb room size, `0.0..1.0`.
    pub reverb_size: AtomicU32,
    /// Reverb damping, `0.0..1.0`.
    pub reverb_damping: AtomicU32,
    /// Stereo width, `0.0..2.0`. `0.0` is mono, `1.0` is unchanged.
    pub width: AtomicU32,
    /// Bit depth for the crusher, `0` for off, otherwise `4..16`.
    pub crush_bits: AtomicU32,
    /// The 300-3400 Hz band.
    pub telephone: AtomicBool,
    /// Peak ceiling. On by default; it is what makes +40 dB usable.
    pub limiter: AtomicBool,
}

impl Params {
    /// Defaults chosen to be *off* except for the limiter: a hook that changes
    /// the voice the moment it loads is a hook nobody can A/B.
    pub const fn new() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            gain: AtomicU32::new(0x3F80_0000), // 1.0
            drive: AtomicU32::new(0x3F80_0000), // 1.0
            reverb_mix: AtomicU32::new(0),
            reverb_size: AtomicU32::new(0x3F00_0000), // 0.5
            reverb_damping: AtomicU32::new(0x3F00_0000), // 0.5
            width: AtomicU32::new(0x3F80_0000), // 1.0
            crush_bits: AtomicU32::new(0),
            telephone: AtomicBool::new(false),
            limiter: AtomicBool::new(true),
        }
    }

    pub fn snapshot(&self) -> Settings {
        Settings {
            enabled: self.enabled.load(Ordering::Acquire),
            gain: load_f32(&self.gain).clamp(0.0, 100.0),
            drive: load_f32(&self.drive).clamp(1.0, 40.0),
            reverb_mix: load_f32(&self.reverb_mix).clamp(0.0, 1.0),
            reverb_size: load_f32(&self.reverb_size).clamp(0.0, 1.0),
            reverb_damping: load_f32(&self.reverb_damping).clamp(0.0, 1.0),
            width: load_f32(&self.width).clamp(0.0, 2.0),
            crush_bits: self.crush_bits.load(Ordering::Acquire).clamp(0, 16),
            telephone: self.telephone.load(Ordering::Acquire),
            limiter: self.limiter.load(Ordering::Acquire),
        }
    }

    pub fn set_gain_db(&self, db: f32) {
        store_f32(&self.gain, 10f32.powf(db / 20.0));
    }

    pub fn gain_db(&self) -> f32 {
        20.0 * load_f32(&self.gain).max(1e-6).log10()
    }

    pub fn set_reverb_mix(&self, value: f32) {
        store_f32(&self.reverb_mix, value.clamp(0.0, 1.0));
    }

    pub fn set_width(&self, value: f32) {
        store_f32(&self.width, value.clamp(0.0, 2.0));
    }

    pub fn set_crush_bits(&self, bits: u32) {
        self.crush_bits.store(bits.min(16), Ordering::Release);
    }
}

impl Default for Params {
    fn default() -> Self {
        Self::new()
    }
}

/// A plain copy of [`Params`], taken once per frame so a parameter that changes
/// mid-frame cannot make the left channel and the right channel disagree.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub gain: f32,
    pub drive: f32,
    pub reverb_mix: f32,
    pub reverb_size: f32,
    pub reverb_damping: f32,
    pub width: f32,
    pub crush_bits: u32,
    pub telephone: bool,
    pub limiter: bool,
}

impl Settings {
    /// Whether this configuration changes a single sample. When it does not, the
    /// hook skips the copy entirely, which is what keeps a disabled chain at
    /// zero cost rather than "cheap".
    pub fn is_idle(&self) -> bool {
        !self.enabled
            || ((self.gain - 1.0).abs() < 1e-6
                && (self.drive - 1.0).abs() < 1e-6
                && self.reverb_mix <= 0.0
                && (self.width - 1.0).abs() < 1e-6
                && self.crush_bits == 0
                && !self.telephone
                && !self.limiter)
    }
}

// ---------------------------------------------------------------------------
// Freeverb
// ---------------------------------------------------------------------------

/// Freeverb's comb tunings, in samples at 44.1 kHz.
const COMB_TUNING: [usize; 8] = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
/// Freeverb's allpass tunings, in samples at 44.1 kHz.
const ALLPASS_TUNING: [usize; 4] = [556, 441, 341, 225];
/// Freeverb's stereo spread, applied to the right channel's delays.
const STEREO_SPREAD: usize = 23;
const SAMPLE_RATE: f32 = 48_000.0;
const TUNING_RATE: f32 = 44_100.0;

/// Scale a 44.1 kHz tuning to the rate the voice engine runs at.
fn tuned(samples: usize, extra: usize) -> usize {
    let scaled = ((samples + extra) as f32 * (SAMPLE_RATE / TUNING_RATE)).round() as usize;
    scaled.max(1)
}

struct Comb {
    buffer: Vec<f32>,
    index: usize,
    store: f32,
}

impl Comb {
    fn new(len: usize) -> Self {
        Self {
            buffer: vec![0.0; len],
            index: 0,
            store: 0.0,
        }
    }

    fn process(&mut self, input: f32, feedback: f32, damp: f32) -> f32 {
        let output = self.buffer[self.index];
        // One-pole lowpass in the feedback path: that is the "damping" the
        // reverb exposes, and it is what stops a long tail from ringing forever.
        self.store = output * (1.0 - damp) + self.store * damp;
        self.buffer[self.index] = input + self.store * feedback;
        self.index += 1;
        if self.index >= self.buffer.len() {
            self.index = 0;
        }
        output
    }
}

struct Allpass {
    buffer: Vec<f32>,
    index: usize,
}

impl Allpass {
    fn new(len: usize) -> Self {
        Self {
            buffer: vec![0.0; len],
            index: 0,
        }
    }

    fn process(&mut self, input: f32) -> f32 {
        let buffered = self.buffer[self.index];
        let output = -input + buffered;
        self.buffer[self.index] = input + buffered * 0.5;
        self.index += 1;
        if self.index >= self.buffer.len() {
            self.index = 0;
        }
        output
    }
}

struct ChannelReverb {
    combs: [Comb; 8],
    allpasses: [Allpass; 4],
}

impl ChannelReverb {
    fn new(spread: usize) -> Self {
        Self {
            combs: COMB_TUNING.map(|tuning| Comb::new(tuned(tuning, spread))),
            allpasses: ALLPASS_TUNING.map(|tuning| Allpass::new(tuned(tuning, spread))),
        }
    }

    fn process(&mut self, input: f32, feedback: f32, damp: f32) -> f32 {
        let mut out = 0.0;
        for comb in self.combs.iter_mut() {
            out += comb.process(input, feedback, damp);
        }
        // Eight parallel combs sum to a large number; scaling here keeps the
        // allpass stages in a sane range instead of relying on the limiter to
        // rescue them.
        out *= 0.1;
        for allpass in self.allpasses.iter_mut() {
            out = allpass.process(out);
        }
        out
    }
}

/// The reverb, per channel. The right channel gets the spread so the tail is
/// genuinely stereo rather than the same tail twice.
struct Freeverb {
    channels: [ChannelReverb; 2],
}

impl Freeverb {
    fn new() -> Self {
        Self {
            channels: [ChannelReverb::new(0), ChannelReverb::new(STEREO_SPREAD)],
        }
    }

    fn process(&mut self, channel: usize, input: f32, feedback: f32, damp: f32) -> f32 {
        self.channels[channel % 2].process(input, feedback, damp)
    }
}

// ---------------------------------------------------------------------------
// Biquad
// ---------------------------------------------------------------------------

/// One second-order section, RBJ cookbook form. Used for the telephone band.
#[derive(Clone, Copy)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn lowpass(cutoff: f32, q: f32) -> Self {
        let omega = 2.0 * std::f32::consts::PI * cutoff / SAMPLE_RATE;
        let (sin, cos) = omega.sin_cos();
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 - cos) / 2.0) / a0,
            b1: (1.0 - cos) / a0,
            b2: ((1.0 - cos) / 2.0) / a0,
            a1: (-2.0 * cos) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn highpass(cutoff: f32, q: f32) -> Self {
        let omega = 2.0 * std::f32::consts::PI * cutoff / SAMPLE_RATE;
        let (sin, cos) = omega.sin_cos();
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos) / 2.0) / a0,
            b1: (-(1.0 + cos)) / a0,
            b2: ((1.0 + cos) / 2.0) / a0,
            a1: (-2.0 * cos) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn process(&mut self, input: f32) -> f32 {
        // Transposed direct form II: two state words, no delay line, and it is
        // the form that stays well-behaved when the coefficients are changed
        // while audio is flowing.
        let output = self.b0 * input + self.z1;
        self.z1 = self.b1 * input - self.a1 * output + self.z2;
        self.z2 = self.b2 * input - self.a2 * output;
        output
    }
}

// ---------------------------------------------------------------------------
// Limiter
// ---------------------------------------------------------------------------

/// A feed-forward peak limiter with instantaneous attack and a 60 ms release.
///
/// Instantaneous attack is not a lookahead limiter and it does not need to be:
/// the ceiling is enforced on every sample, and the release only has to be slow
/// enough that the gain does not chatter between syllables.
struct Limiter {
    gain: f32,
    release: f32,
    ceiling: f32,
}

impl Limiter {
    fn new() -> Self {
        Self {
            gain: 1.0,
            // exp(-1 / (0.06 * 48000))
            release: 0.999_653_1,
            ceiling: 0.98,
        }
    }

    fn process(&mut self, sample: f32) -> f32 {
        let magnitude = sample.abs();
        let target = if magnitude > self.ceiling {
            self.ceiling / magnitude
        } else {
            1.0
        };
        if target < self.gain {
            self.gain = target;
        } else {
            self.gain = target + (self.gain - target) * self.release;
        }
        (sample * self.gain).clamp(-1.0, 1.0)
    }
}

// ---------------------------------------------------------------------------
// The chain
// ---------------------------------------------------------------------------

/// The processing state. One per process; the audio thread is the only caller of
/// [`Chain::process`].
pub struct Chain {
    reverb: Freeverb,
    limiter: Limiter,
    highpass: [Biquad; MAX_CHANNELS],
    lowpass: [Biquad; MAX_CHANNELS],
    hold: [f32; MAX_CHANNELS],
    hold_phase: u32,
}

impl Chain {
    pub fn new() -> Self {
        Self {
            reverb: Freeverb::new(),
            limiter: Limiter::new(),
            highpass: [Biquad::highpass(300.0, 0.707); MAX_CHANNELS],
            lowpass: [Biquad::lowpass(3_400.0, 0.707); MAX_CHANNELS],
            hold: [0.0; MAX_CHANNELS],
            hold_phase: 0,
        }
    }

    /// Process one interleaved frame in place.
    ///
    /// `channels` is clamped to `1..=MAX_CHANNELS`; `samples.len()` must be a
    /// multiple of it. Anything else returns without touching the buffer, which
    /// is the safe answer for a frame size the caller got wrong.
    pub fn process(&mut self, samples: &mut [i16], channels: usize, settings: &Settings) {
        let channels = channels.clamp(1, MAX_CHANNELS);
        if samples.len() % channels != 0 || samples.is_empty() {
            return;
        }

        let wet = settings.reverb_mix;
        // Freeverb's own feedback curve: room size 1.0 gives 0.98, which is a
        // long tail without self-oscillation.
        let feedback = 0.7 + settings.reverb_size * 0.28;
        let damp = settings.reverb_damping * 0.4;
        let drive_active = (settings.drive - 1.0).abs() > 1e-6;
        let crush_steps = if settings.crush_bits >= 4 {
            (1u32 << settings.crush_bits.min(16)) as f32
        } else {
            0.0
        };
        let width = settings.width;

        for frame in samples.chunks_exact_mut(channels) {
            // 1..4: per-channel tone shaping.
            for (channel, sample) in frame.iter_mut().enumerate() {
                let mut value = *sample as f32 / 32_768.0;
                value *= settings.gain;

                if drive_active {
                    value = (value * settings.drive).tanh() / settings.drive.tanh();
                }

                if settings.telephone {
                    let filtered = self
                        .highpass
                        .get_mut(channel)
                        .map(|high| high.process(value))
                        .unwrap_or(value);
                    value = self
                        .lowpass
                        .get_mut(channel)
                        .map(|low| low.process(filtered))
                        .unwrap_or(filtered);
                }

                if wet > 0.0 {
                    let tail = self.reverb.process(channel, value, feedback, damp);
                    value = value * (1.0 - wet) + tail * wet;
                }

                if crush_steps > 0.0 {
                    // A two-sample hold only at the lowest depths: it is what
                    // turns "quiet" into "cheap sampler" instead of "quiet".
                    if settings.crush_bits <= 6 {
                        let held = self.hold[channel];
                        value = if self.hold_phase & 1 == 0 { value } else { held };
                        self.hold[channel] = value;
                    }
                    value = (value * crush_steps).round() / crush_steps;
                }

                *sample = (value * 32_768.0).clamp(-32_768.0, 32_767.0) as i16;
            }

            // 6: mid/side width. Only for a real stereo pair; on mono this is
            // the identity and running it would just cost two additions.
            if channels == 2 && (width - 1.0).abs() > 1e-6 {
                let left = frame[0] as f32 / 32_768.0;
                let right = frame[1] as f32 / 32_768.0;
                let mid = (left + right) * 0.5;
                let side = (left - right) * 0.5 * width;
                frame[0] = ((mid + side) * 32_768.0).clamp(-32_768.0, 32_767.0) as i16;
                frame[1] = ((mid - side) * 32_768.0).clamp(-32_768.0, 32_767.0) as i16;
            }

            // 7: the ceiling. Applied after everything, on every channel, so a
            // stacked effect cannot push the encoder into clipping.
            if settings.limiter {
                for sample in frame.iter_mut() {
                    let value = *sample as f32 / 32_768.0;
                    *sample = (self.limiter.process(value) * 32_768.0)
                        .clamp(-32_768.0, 32_767.0) as i16;
                }
            }
        }
        self.hold_phase = self.hold_phase.wrapping_add(1);
    }
}

impl Default for Chain {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            enabled: true,
            gain: 1.0,
            drive: 1.0,
            reverb_mix: 0.0,
            reverb_size: 0.5,
            reverb_damping: 0.5,
            width: 1.0,
            crush_bits: 0,
            telephone: false,
            limiter: false,
        }
    }

    #[test]
    fn a_default_chain_is_idle() {
        let mut idle = settings();
        idle.enabled = false;
        assert!(idle.is_idle());
        let mut untouched = settings();
        untouched.limiter = false;
        assert!(untouched.is_idle());
    }

    #[test]
    fn gain_scales_the_sample_and_the_limiter_holds_the_ceiling() {
        let mut chain = Chain::new();
        let mut samples = [1000i16, -1000, 2000, -2000];
        let mut loud = settings();
        loud.gain = 8.0;
        loud.limiter = true;
        chain.process(&mut samples, 1, &loud);
        assert!(samples.iter().all(|s| s.abs() < 32_000));
        assert!(samples[0] > 1000, "gain did not lift the sample");
    }

    #[test]
    fn the_limiter_never_exceeds_its_ceiling() {
        let mut chain = Chain::new();
        let mut samples = vec![30_000i16; 512];
        let mut loud = settings();
        loud.gain = 40.0;
        loud.limiter = true;
        chain.process(&mut samples, 1, &loud);
        let worst = samples.iter().map(|s| s.abs()).max().unwrap_or(0);
        assert!(worst <= 32_121, "peak {worst} above the ceiling");
    }

    #[test]
    fn collapsing_width_to_zero_makes_both_channels_identical() {
        let mut chain = Chain::new();
        let mut samples = [10_000i16, -6_000, 4_000, 2_000];
        let mut mono = settings();
        mono.width = 0.0;
        chain.process(&mut samples, 2, &mono);
        assert_eq!(samples[0], samples[1]);
        assert_eq!(samples[2], samples[3]);
    }

    #[test]
    fn widening_pushes_the_channels_apart() {
        let mut chain = Chain::new();
        let mut samples = [8_000i16, -8_000];
        let mut wide = settings();
        wide.width = 2.0;
        chain.process(&mut samples, 2, &wide);
        assert!(samples[0] > 8_000);
        assert!(samples[1] < -8_000);
    }

    #[test]
    fn reverb_output_stays_finite_and_audible() {
        let mut chain = Chain::new();
        let mut wet = settings();
        wet.reverb_mix = 1.0;
        wet.reverb_size = 1.0;
        wet.reverb_damping = 0.0;
        let mut impulse = vec![0i16; 4_096];
        impulse[0] = 20_000;
        chain.process(&mut impulse, 1, &wet);
        assert!(impulse.iter().all(|s| *s != i16::MIN));
        let tail = impulse[2_000..].iter().any(|s| *s != 0);
        assert!(tail, "reverb produced no tail");
    }

    #[test]
    fn the_crusher_quantises_to_the_requested_depth() {
        let mut chain = Chain::new();
        let mut crushed = settings();
        crushed.crush_bits = 4;
        let mut samples = vec![12_345i16; 64];
        chain.process(&mut samples, 1, &crushed);
        // Four bits is 16 steps across the full range, so the spacing between
        // representable values is 1/16 of -1.0..1.0, i.e. 4096 in i16 units.
        for sample in &samples {
            assert_eq!(sample.rem_euclid(4_096), 0, "{sample} is off the grid");
        }
    }

    #[test]
    fn a_frame_that_is_not_a_whole_number_of_frames_is_left_alone() {
        let mut chain = Chain::new();
        let before = [1i16, 2, 3];
        let mut samples = before;
        let mut loud = settings();
        loud.gain = 10.0;
        chain.process(&mut samples, 2, &loud);
        assert_eq!(samples, before);
    }
}
