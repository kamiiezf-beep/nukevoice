//! K-weighting and loudness measurement, BS.1770 style.
//!
//! Two biquads in series: a high shelf that lifts the top end the way a head
//! does, then a high-pass that stops DC and rumble from counting as loudness.
//! The coefficients below are the published 48 kHz set from ITU-R BS.1770-4,
//! Table 1 and Table 2. They are not tuned, not approximated, and not
//! re-derived - they are the ones every meter uses.
//!
//! Loudness in LUFS is `-0.691 + 10 * log10(mean_square)`. The constant is the
//! reference offset that puts a 1 kHz sine at -3.01 dBFS on 0 LUFS. For mono
//! the channel weight is 1.

/// 48 kHz only. This crate is used at Discord's rate and nothing else, and a
/// silent resample would be worse than an error.
pub const SAMPLE_RATE: u32 = 48_000;

/// A direct-form-I biquad. Direct form I is chosen over transposed direct form
/// II because at 48 kHz with these coefficients the difference in numerical
/// behaviour is nil, and this is the form whose state is legible in a debugger.
#[derive(Clone, Copy, Debug)]
pub struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl Biquad {
    pub const fn new(b: [f32; 3], a: [f32; 3]) -> Self {
        Self {
            b0: b[0],
            b1: b[1],
            b2: b[2],
            // a[0] is always 1 for the published sets; the division is skipped
            // rather than performed 48000 times a second for a value of one.
            a1: a[1],
            a2: a[2],
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    #[inline]
    pub fn run(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2
            - self.a1 * self.y1
            - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }

    pub fn reset(&mut self) {
        self.x1 = 0.0;
        self.x2 = 0.0;
        self.y1 = 0.0;
        self.y2 = 0.0;
    }
}

/// BS.1770-4 stage 1: the "pre-filter" high shelf.
pub const SHELF_B: [f32; 3] = [1.535_124_9, -2.691_696_2, 1.198_392_8];
pub const SHELF_A: [f32; 3] = [1.0, -1.690_659_3, 0.732_480_77];

/// BS.1770-4 stage 2: the RLB high-pass.
pub const RLB_B: [f32; 3] = [1.0, -2.0, 1.0];
pub const RLB_A: [f32; 3] = [1.0, -1.990_047_5, 0.990_072_25];

/// The K-weighting chain. Cheap enough to run on every sample: four multiplies
/// and four adds per biquad.
#[derive(Clone, Copy, Debug)]
pub struct KWeight {
    shelf: Biquad,
    rlb: Biquad,
}

impl Default for KWeight {
    fn default() -> Self {
        Self::new()
    }
}

impl KWeight {
    pub const fn new() -> Self {
        Self {
            shelf: Biquad::new(SHELF_B, SHELF_A),
            rlb: Biquad::new(RLB_B, RLB_A),
        }
    }

    #[inline]
    pub fn run(&mut self, x: f32) -> f32 {
        self.rlb.run(self.shelf.run(x))
    }

    pub fn reset(&mut self) {
        self.shelf.reset();
        self.rlb.reset();
    }
}

/// Turns a mean square into LUFS.
#[inline]
pub fn mean_square_to_lufs(mean_square: f32) -> f32 {
    if mean_square <= 0.0 {
        // -inf is not usable in a control loop; -100 is below any real signal
        // and is what every meter floors at.
        return -100.0;
    }
    -0.691 + 10.0 * (mean_square / 1.0).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scale is defined so that a full-scale 1 kHz sine reads -3.01 LUFS:
    /// a sine's mean square is half its peak squared, which is -3.01 dB, and
    /// the K-weighting shelf contributes +0.691 dB at 1 kHz, which cancels the
    /// -0.691 offset in the formula exactly. If this drifts, the coefficients
    /// are wrong, not the test.
    #[test]
    fn a_full_scale_khz_sine_reads_minus_three() {
        let amplitude = 1.0_f32;
        let mut k = KWeight::new();
        let mut sum = 0.0_f64;
        let total = SAMPLE_RATE as usize * 2;
        let skip = SAMPLE_RATE as usize / 2; // let the filters settle
        for i in 0..total {
            let phase = 2.0 * std::f32::consts::PI * 1000.0 * (i as f32) / SAMPLE_RATE as f32;
            let y = k.run(amplitude * phase.sin());
            if i >= skip {
                sum += (y as f64) * (y as f64);
            }
        }
        let mean_square = (sum / (total - skip) as f64) as f32;
        let lufs = mean_square_to_lufs(mean_square);
        assert!(
            (lufs + 3.01).abs() < 0.1,
            "expected -3.01 LUFS for a full-scale 1 kHz sine, got {lufs:.3}"
        );
    }

    /// And half the amplitude is 6.02 LU down from there.
    #[test]
    fn half_scale_is_six_lu_lower() {
        fn measure(amplitude: f32) -> f32 {
            let mut k = KWeight::new();
            let mut sum = 0.0_f64;
            let total = SAMPLE_RATE as usize;
            let skip = total / 2;
            for i in 0..total {
                let phase = 2.0 * std::f32::consts::PI * 1000.0 * (i as f32) / SAMPLE_RATE as f32;
                let y = k.run(amplitude * phase.sin());
                if i >= skip {
                    sum += (y as f64) * (y as f64);
                }
            }
            mean_square_to_lufs((sum / (total - skip) as f64) as f32)
        }
        let delta = measure(1.0) - measure(0.5);
        assert!((delta - 6.0206).abs() < 0.05, "got {delta:.4} LU");
    }

    /// The high-pass has to reject DC, otherwise a mic with an offset reads as
    /// loud no matter how quiet it actually is.
    #[test]
    fn dc_is_rejected() {
        let mut k = KWeight::new();
        let mut last = 0.0;
        for _ in 0..SAMPLE_RATE {
            last = k.run(0.5);
        }
        assert!(last.abs() < 1e-3, "DC leaked through at {last}");
    }

    #[test]
    fn silence_floors_instead_of_going_infinite() {
        assert_eq!(mean_square_to_lufs(0.0), -100.0);
    }
}
