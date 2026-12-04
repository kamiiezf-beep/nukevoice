//! Offline measurement: what does the chain actually buy at the same ceiling?
//!
//! ```text
//! cargo run --release -p nukevoice-core --example measure
//! ```
//!
//! It builds a synthetic speech-shaped signal (a harmonic stack through two
//! formant resonances, chopped into syllables with pauses), normalises it to a
//! stated mic level, pushes it through four processors that all end up at the
//! same peak ceiling, and prints what a meter says about each.
//!
//! Three numbers matter and none of them is "who reads highest on one meter":
//!
//! * **peak dBFS** - they all end at the ceiling, otherwise the comparison is
//!   a lie about who had more headroom to spend.
//! * **spread** - the gap between loud syllables and quiet ones, in LU. This is
//!   the number that decides whether a sentence stays intelligible, and it is
//!   the one a static gain cannot touch.
//! * **edge energy** - energy in the sample-to-sample difference, relative to
//!   the signal, in dB. A smooth gain envelope barely moves it. Clipping corners
//!   the waveform and sprays broadband harmonics, so it moves a lot. It is a
//!   cheap, honest stand-in for "how much of this is distortion".
//!
//! It also writes `samples/*.wav` next to the crate, so the difference can be
//! listened to instead of only tabulated. 16-bit mono 48 kHz, the same format
//! Discord's encoder is fed.

use nukevoice_core::wav::Wav;
use nukevoice_core::{measure_lufs, peak_of, Settings, VoiceChain, FRAME_SAMPLES, FULL_SCALE};

/// A speech-shaped test signal.
///
/// Not a recording - a recording would be better - but it has the properties
/// that matter here: a voiced harmonic stack with a falling spectrum, two
/// formant bumps, syllable-rate amplitude modulation, and pauses between
/// phrases. A pure sine would flatter any limiter, and white noise would flatter
/// none.
///
/// `peak_dbfs` sets the level it is normalised to, because "how loud is the mic"
/// is the single biggest variable in this comparison and leaving it implicit is
/// how these tables usually end up misleading.
///
/// `shout_db` adds a train of short bursts above the body of the speech - the
/// laugh, the cough, the kid in the next room. It is the case a static gain
/// cannot solve, so it gets its own column in the table.
fn speech_like(seconds: f32, rate: f32, peak_dbfs: f32, shout_db: f32) -> Vec<f32> {
    let n = (seconds * rate) as usize;
    let mut out = Vec::with_capacity(n);
    let f0 = 110.0_f32;
    let harmonics = 24;

    // A two-pole resonance evaluated per harmonic instead of as a filter, so
    // the result is deterministic and carries no state.
    fn formant_gain(freq: f32, centre: f32, q: f32) -> f32 {
        let x = (freq - centre) / (centre / q);
        1.0 / (1.0 + x * x).sqrt()
    }

    let shout_gain = 10f32.powf(shout_db / 20.0);
    for i in 0..n {
        let t = i as f32 / rate;

        // Syllables at ~4 Hz, squared so the gaps are real gaps.
        let syllable = ((2.0 * std::f32::consts::PI * 4.0 * t).sin().max(0.0)).powi(2);

        // A pause every 1.5 s.
        let phrase = t % 1.5;
        let gate = if phrase > 1.25 { 0.0 } else { 1.0 };

        // One shout every 2 s, 150 ms long, with soft edges so it is not a step
        // discontinuity that would count as clipping on its own.
        let burst = if shout_db > 0.0 {
            let phase = t % 2.0;
            if (1.0..1.15).contains(&phase) {
                let k = ((phase - 1.0) / 0.15 * std::f32::consts::PI).sin();
                k * k
            } else {
                0.0
            }
        } else {
            0.0
        };

        // Slight pitch drift, so it is not a machine tone.
        let pitch = f0 * (1.0 + 0.02 * (2.0 * std::f32::consts::PI * 0.7 * t).sin());

        let mut sample = 0.0_f32;
        for h in 1..=harmonics {
            let freq = pitch * h as f32;
            if freq > rate / 2.0 {
                break;
            }
            let phase = 2.0 * std::f32::consts::PI * freq * t;
            let weight = 1.0 / h as f32;
            let shape = formant_gain(freq, 700.0, 4.0) + 0.6 * formant_gain(freq, 1200.0, 5.0);
            sample += weight * shape * phase.sin();
        }

        let envelope = syllable * gate * (1.0 + burst * (shout_gain - 1.0));
        out.push(sample * 0.06 * envelope);
    }

    // Normalise to the requested peak. Every row below is measured from here.
    let peak = out.iter().fold(0.0_f32, |m, s| m.max(s.abs())).max(1e-9);
    let target = 10f32.powf(peak_dbfs / 20.0) / peak;
    out.iter_mut().for_each(|s| *s *= target);
    out
}

fn to_i16(samples: &[f32]) -> Vec<i16> {
    samples
        .iter()
        .map(|&s| (s * FULL_SCALE).clamp(-32767.0, 32767.0) as i16)
        .collect()
}

/// What a `x2` / `x10` voice module does: multiply, then let the ceiling clamp.
fn gain_and_clip(samples: &[f32], gain: f32) -> Vec<i16> {
    to_i16(&samples.iter().map(|s| s * gain).collect::<Vec<_>>())
}

fn through_chain(samples: &[f32], settings: Settings) -> Vec<i16> {
    let mut chain = VoiceChain::new(48_000, settings).expect("48 kHz");
    let mut pcm = to_i16(samples);
    chain.process_all(&mut pcm, FRAME_SAMPLES);
    pcm
}

// The metric helpers live in the library, because the offline renderer and
// this example have to compute the same numbers. Two implementations of a
// metric is one implementation that will eventually disagree with itself,
// and the table below is only a description of the chain if it is measured
// by the same code that measures a user's own recording.
use nukevoice_core::metrics::{edge_energy_db, rail_pct, spread_lu};

struct Row {
    name: &'static str,
    pcm: Vec<i16>,
    file: String,
}

/// The numbers the summary line reasons about, so the call site cannot drift.
#[derive(Clone, Copy, Default)]
struct Case {
    lufs_nuke: f32,
    lufs_flat: f32,
    lufs_x10: f32,
    spread_nuke: f32,
    spread_flat: f32,
    spread_x10: f32,
    rail_nuke: f32,
    rail_flat: f32,
    rail_x10: f32,
}

fn run_case(prefix: &str, source: Vec<f32>, write_files: bool) -> Case {
    let baseline = to_i16(&source);
    let base_lufs = measure_lufs(&baseline);
    let base_peak = peak_of(&baseline);

    println!();
    println!(
        "source: 6 s speech-shaped, mic peak {:.1} dBFS, short-term {:.1} LUFS, spread {:.1} LU",
        20.0 * base_peak.max(1e-9).log10(),
        base_lufs,
        spread_lu(&baseline)
    );
    println!();

    let mut rows: Vec<Row> = Vec::new();

    rows.push(Row {
        name: "untouched",
        pcm: baseline.clone(),
        file: format!("samples/{prefix}-00-untouched.wav"),
    });

    for (gain, label) in [(2.0_f32, "x2 module"), (10.0_f32, "x10 module")] {
        rows.push(Row {
            name: label,
            pcm: gain_and_clip(&source, gain),
            file: format!("samples/{prefix}-0{}-{}.wav", rows.len(), label.replace(' ', "-")),
        });
    }

    // Flat gain tuned so the loudest sample just touches the ceiling: the
    // fairest possible version of "just turn it up".
    let flat_gain = 0.9825 / base_peak.max(1e-6);
    rows.push(Row {
        name: "flat gain to ceiling",
        pcm: gain_and_clip(&source, flat_gain),
        file: format!("samples/{prefix}-03-flat-gain.wav"),
    });

    let mut chain_settings = Settings::default();
    chain_settings.gain = 1.0;
    rows.push(Row {
        name: "nukevoice",
        pcm: through_chain(&source, chain_settings.clone()),
        file: format!("samples/{prefix}-04-nukevoice.wav"),
    });

    chain_settings.ride = false;
    chain_settings.gain = flat_gain;
    rows.push(Row {
        name: "nukevoice, no rider",
        pcm: through_chain(&source, chain_settings),
        file: format!("samples/{prefix}-05-limiter-only.wav"),
    });

    if write_files {
        std::fs::create_dir_all("samples").ok();
        for row in &rows {
            std::fs::write(&row.file, Wav::write_mono(&row.pcm, 48_000)).expect("write wav");
        }
    }

    println!(
        "{:<22} {:>9} {:>8} {:>8} {:>8} {:>8} {:>8}",
        "processor", "peak dBFS", "LUFS", "vs src", "spread", "rail %", "edges dB"
    );
    println!("{}", "-".repeat(78));
    for row in &rows {
        let peak = peak_of(&row.pcm);
        let lufs = measure_lufs(&row.pcm);
        println!(
            "{:<22} {:>9.2} {:>8.1} {:>+8.1} {:>8.1} {:>8.2} {:>8.1}",
            row.name,
            20.0 * peak.max(1e-6).log10(),
            lufs,
            lufs - base_lufs,
            spread_lu(&row.pcm),
            rail_pct(&row.pcm),
            edge_energy_db(&row.pcm)
        );
    }
    println!();

    let index = |name: &str| rows.iter().position(|r| r.name == name).expect("row");
    let nuke = &rows[index("nukevoice")].pcm;
    let flat = &rows[index("flat gain to ceiling")].pcm;
    let x10 = &rows[index("x10 module")].pcm;

    Case {
        lufs_nuke: measure_lufs(nuke),
        lufs_flat: measure_lufs(flat),
        lufs_x10: measure_lufs(x10),
        spread_nuke: spread_lu(nuke),
        spread_flat: spread_lu(flat),
        spread_x10: spread_lu(x10),
        rail_nuke: rail_pct(nuke),
        rail_flat: rail_pct(flat),
        rail_x10: rail_pct(x10),
    }
}

fn main() {
    println!();
    println!("nukevoice - same ceiling, a different use of it");
    println!("{}", "=".repeat(78));

    println!("\n### case A: a healthy mic, peaking at -12 dBFS");
    let a = run_case("a", speech_like(6.0, 48_000.0, -12.0, 0.0), true);

    println!("\n### case B: a quiet mic, peaking at -30 dBFS");
    let b = run_case("b", speech_like(6.0, 48_000.0, -30.0, 0.0), false);

    println!("\n### case C: a -20 dBFS mic that laughs and coughs 14 dB over itself");
    let c = run_case("c", speech_like(6.0, 48_000.0, -6.0, 14.0), false);

    println!("{}", "=".repeat(78));
    println!("what the numbers say");
    println!("{}", "-".repeat(78));
    for (label, c) in [("healthy mic", a), ("quiet mic", b), ("shouty mic", c)] {
        println!("{label}:");
        println!(
            "  loudness   nukevoice {:+.1} LU against flat gain, {:+.1} LU against x10",
            c.lufs_nuke - c.lufs_flat,
            c.lufs_nuke - c.lufs_x10
        );
        println!(
            "  spread     nukevoice {:.1} LU, flat {:.1}, x10 {:.1} (lower keeps words equal)",
            c.spread_nuke, c.spread_flat, c.spread_x10
        );
        println!(
            "  on the rail nukevoice {:.2}%, flat {:.2}%, x10 {:.2}% (this is the clipping)",
            c.rail_nuke, c.rail_flat, c.rail_x10
        );
        println!();
    }
    println!("WAVs written to samples/ - listen to the flat-gain and nukevoice pair back to back.");
}
