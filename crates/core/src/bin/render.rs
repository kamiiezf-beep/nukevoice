//! Run a recording through the chain and measure both ends.
//!
//! ```
//! nukevoice-render in.wav out.wav
//! nukevoice-render in.wav out.wav --gain-db 12 --target-lufs -17
//! ```
//!
//! # Why this exists
//!
//! The tables in the README were produced from synthetic speech-like material,
//! because that is the only way to compare `x2`, `x10` and this chain on the
//! same input. But the question a user actually has is about *their* recording:
//! does this make me louder without turning me to gravel? That is answerable
//! offline, before anything gets injected into Discord, which is the whole point
//! of shipping a renderer rather than asking people to trust the numbers.
//!
//! # What it prints
//!
//! Loudness, peak, syllable spread and time spent on the rail, before and after,
//! plus the chain's own activity — how far the rider moved and how hard the
//! limiter worked. The two together are the honest picture: a big loudness gain
//! with a big rail percentage is a trade, not a win, and the numbers say so.
//!
//! Input must be 16-bit PCM at 48 kHz. That is not laziness: resampling here
//! would make every number a measurement of the resampler. `WavError` names the
//! ffmpeg line to convert with, once.

use nukevoice_core::metrics::{rail_pct, spread_lu};
use nukevoice_core::wav::Wav;
use nukevoice_core::{
    measure_lufs, peak_of, Settings, VoiceChain, FRAME_SAMPLES,
};

fn main() {
    let mut args = std::env::args().skip(1);
    let mut input: Option<String> = None;
    let mut output: Option<String> = None;
    let mut settings = Settings::default();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--gain" => {
                let Some(value) = args.next() else {
                    fail("--gain needs a number");
                };
                match value.parse::<f32>() {
                    Ok(gain) if gain.is_finite() && gain >= 0.0 => settings.gain = gain,
                    _ => fail(&format!("--gain {value}: not a non-negative number")),
                }
            }
            "--gain-db" => {
                let Some(value) = args.next() else {
                    fail("--gain-db needs a number");
                };
                match value.parse::<f32>() {
                    Ok(db) if db.is_finite() && (-60.0..=60.0).contains(&db) => {
                        settings.gain = 10f32.powf(db / 20.0)
                    }
                    _ => fail(&format!("--gain-db {value}: expected -60..=60")),
                }
            }
            "--target-lufs" => {
                let Some(value) = args.next() else {
                    fail("--target-lufs needs a number");
                };
                match value.parse::<f32>() {
                    Ok(lufs) if lufs.is_finite() && (-60.0..=-5.0).contains(&lufs) => {
                        settings.target_lufs = lufs
                    }
                    _ => fail(&format!("--target-lufs {value}: expected -60..=-5")),
                }
            }
            "--max-ride" => {
                let Some(value) = args.next() else {
                    fail("--max-ride needs a number");
                };
                match value.parse::<f32>() {
                    Ok(db) if db.is_finite() && (0.0..=48.0).contains(&db) => {
                        settings.max_ride_db = db
                    }
                    _ => fail(&format!("--max-ride {value}: expected 0..=48 dB")),
                }
            }
            "--ceiling" => {
                let Some(value) = args.next() else {
                    fail("--ceiling needs a number");
                };
                match value.parse::<f32>() {
                    Ok(db) if db.is_finite() && (-12.0..0.0).contains(&db) => {
                        settings.ceiling_db = db
                    }
                    _ => fail(&format!("--ceiling {value}: expected -12..<0 dBFS")),
                }
            }
            "--lookahead" => {
                let Some(value) = args.next() else {
                    fail("--lookahead needs a number");
                };
                match value.parse::<f32>() {
                    Ok(ms) if ms.is_finite() && (1.0..=20.0).contains(&ms) => {
                        settings.lookahead_ms = ms
                    }
                    _ => fail(&format!("--lookahead {value}: expected 1..=20 ms")),
                }
            }
            "--no-rider" => settings.ride = false,
            "--help" | "-h" => {
                usage();
                std::process::exit(0);
            }
            other => {
                if input.is_none() {
                    input = Some(other.to_string());
                } else if output.is_none() {
                    output = Some(other.to_string());
                } else {
                    fail(&format!("unexpected argument {other}"));
                }
            }
        }
    }

    let (Some(input), Some(output)) = (input, output) else {
        usage();
        std::process::exit(2);
    };

    let bytes = match std::fs::read(&input) {
        Ok(bytes) => bytes,
        Err(e) => fail(&format!("cannot read {input}: {e}")),
    };
    let wav = match Wav::parse(&bytes) {
        Ok(wav) => wav,
        Err(e) => fail(&format!("{input}: {e}")),
    };

    let mono = wav.to_mono();
    if mono.is_empty() {
        fail(&format!("{input}: the data chunk holds no samples"));
    }
    let seconds = mono.len() as f64 / wav.sample_rate as f64;

    let mut rendered = mono.clone();
    let mut chain = match VoiceChain::new(wav.sample_rate, settings.clone()) {
        Ok(chain) => chain,
        Err(e) => fail(e),
    };

    // Frames by hand rather than `process_all`, because the meters describe the
    // block that just finished and that is the only way to report what the chain
    // actually did across the file.
    let mut peak_reduction = 0.0_f32;
    let mut ride_min = f32::INFINITY;
    let mut ride_max = f32::NEG_INFINITY;
    for chunk in rendered.chunks_mut(FRAME_SAMPLES) {
        chain.process_i16(chunk);
        let meters = chain.meters();
        peak_reduction = peak_reduction.max(meters.reduction_db);
        // The rider is silent until it has seen speech, and `gain_db` is 0 in
        // that window; folding in zeroes would understate the range it moved.
        if seconds > 1.0 {
            ride_min = ride_min.min(meters.ride_db);
            ride_max = ride_max.max(meters.ride_db);
        }
    }
    if !ride_min.is_finite() {
        ride_min = 0.0;
        ride_max = 0.0;
    }

    match std::fs::write(&output, Wav::write_mono(&rendered, wav.sample_rate)) {
        Ok(()) => {}
        Err(e) => fail(&format!("cannot write {output}: {e}")),
    }

    let before = Table::of(&mono);
    let after = Table::of(&rendered);

    println!("input   {input}  ({} ch, {:.2} s)", wav.channels, seconds);
    println!("output  {output}  (mono, {} Hz)", wav.sample_rate);
    println!();
    println!("{:<10}{:>12}{:>12}{:>10}", "", "before", "after", "delta");
    for row in ["lufs", "peak", "spread", "rail"] {
        let (b, a) = match row {
            "lufs" => (before.lufs, after.lufs),
            "peak" => (before.peak_db, after.peak_db),
            "spread" => (before.spread, after.spread),
            _ => (before.rail, after.rail),
        };
        println!(
            "{:<10}{:>12}{:>12}{:>10}",
            row,
            fmt(row, b),
            fmt(row, a),
            fmt_signed(row, a - b)
        );
    }
    println!();
    println!(
        "chain   gain {:+.2} dB, rider {}, seed {:.1} LUFS, ceiling {:.2} dBFS",
        gain_db(settings.gain),
        if settings.ride { "on" } else { "off" },
        settings.target_lufs,
        settings.ceiling_db
    );
    println!(
        "        limiter peak reduction {peak_reduction:.2} dB, rider moved {ride_min:+.2} .. {ride_max:+.2} dB"
    );
    println!(
        "read    seed is where the rider starts on the first speech, not a clamp; \
         after that it follows limiter reduction"
    );
    println!(
        "        rail is the share of samples within 0.5 dB of full scale, \
         spread the loud-to-quiet gap in LU"
    );
}

/// `Settings::gain` is linear, so the log line needs the conversion.
fn gain_db(gain: f32) -> f32 {
    if gain <= 0.0 {
        f32::NEG_INFINITY
    } else {
        20.0 * gain.log10()
    }
}

struct Table {
    lufs: f32,
    peak_db: f32,
    spread: f32,
    rail: f32,
}

impl Table {
    fn of(pcm: &[i16]) -> Self {
        let peak = peak_of(pcm);
        Self {
            lufs: measure_lufs(pcm),
            // A silent file has no peak to speak of; -inf would break the
            // column formatting, so it is pinned to the quietest finite dBFS.
            peak_db: if peak <= 0.0 {
                20.0 * f32::MIN_POSITIVE.log10()
            } else {
                20.0 * peak.log10()
            },
            spread: spread_lu(pcm),
            rail: rail_pct(pcm),
        }
    }
}

fn fmt(row: &str, value: f32) -> String {
    match row {
        "rail" => format!("{value:.2}%"),
        _ => format!("{value:.2}"),
    }
}

fn fmt_signed(row: &str, value: f32) -> String {
    match row {
        "rail" => format!("{value:+.2}%"),
        _ => format!("{value:+.2}"),
    }
}

fn usage() {
    eprintln!(
        "usage: nukevoice-render <in.wav> <out.wav> [options]\n\
         \n\
         input must be 16-bit PCM, mono or stereo, 48000 Hz.\n\
         convert first:  ffmpeg -i in.wav -ar 48000 -ac 1 in48.wav\n\
         \n\
         options:\n\
           --gain <x>          linear gain before the limiter (default 1.0)\n\
           --gain-db <db>      the same thing in dB, -60..60 (overrides --gain)\n\
           --target-lufs <L>   loudness the rider aims for, -60..-5 (default -17)\n\
           --max-ride <db>     ceiling on rider lift, 0..48 (default 36)\n\
           --ceiling <db>      peak ceiling in dBFS, -12..<0 (default -0.15)\n\
           --lookahead <ms>    limiter lookahead, 1..20 (default 5)\n\
           --no-rider          plain gain + limiter, no loudness riding\n\
           --help              this"
    );
}

fn fail(message: &str) -> ! {
    eprintln!("nukevoice-render: {message}");
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::*;
    use nukevoice_core::SAMPLE_RATE;

    #[test]
    fn gain_db_round_trips() {
        assert!((gain_db(10f32.powf(12.0 / 20.0)) - 12.0).abs() < 1e-4);
        assert!((gain_db(1.0)).abs() < 1e-6);
        assert_eq!(gain_db(0.0), f32::NEG_INFINITY);
    }

    #[test]
    fn a_table_reports_a_tone_sensibly() {
        let pcm: Vec<i16> = (0..SAMPLE_RATE as usize)
            .map(|i| {
                let phase = 2.0 * std::f32::consts::PI * 440.0 * i as f32 / SAMPLE_RATE as f32;
                (phase.sin() * 16_000.0) as i16
            })
            .collect();
        let table = Table::of(&pcm);
        assert!(table.peak_db < 0.0 && table.peak_db > -7.0, "{}", table.peak_db);
        assert!(table.lufs < 0.0);
        assert_eq!(table.rail, 0.0);
    }
}
