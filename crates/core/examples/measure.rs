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

/// Short-term loudness across 400 ms windows, hopping 100 ms. Pauses are
/// included on purpose: the spread is about the material, not about the meter.
fn windows_lufs(pcm: &[i16]) -> Vec<f32> {
    let window = 48_000 * 400 / 1000;
    let hop = 48_000 * 100 / 1000;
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

/// Loud-to-quiet gap in LU: the 90th minus the 10th percentile. A gate that is
/// closed half the time will dominate this, so windows below the silence floor
/// are dropped first - this measures syllable spread, not pause length.
///
/// The first second is skipped: every row starts from a cold rider and a cold
/// filter, and measuring the fade-in is measuring the start of the file rather
/// than the behaviour of the processor.
fn spread_lu(pcm: &[i16]) -> f32 {
    let first = 48_000; // one second
    if pcm.len() <= first + 48_000 {
        return 0.0;
    }
    let mut v: Vec<f32> = windows_lufs(&pcm[first..])
        .into_iter()
        .filter(|&l| l > -50.0)
        .collect();
    if v.len() < 4 {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    percentile(&v, 0.9) - percentile(&v, 0.1)
}

/// Samples sitting within half a dB of the rail, as a percentage of the file.
/// This is the honest distortion proxy for a fixed-ceiling comparison: it is
/// literally "how much of the output is wall".
fn rail_pct(pcm: &[i16]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    // The rail is 32767; half a dB down from full scale is about 30850.
    let near = pcm.iter().filter(|&&s| s.abs() >= 30_850).count();
    100.0 * near as f32 / pcm.len() as f32
}

/// Energy in the sample-to-sample difference, relative to the signal, in dB.
///
/// Kept as a secondary reading. It rises when a waveform gets corners, but it
/// is dominated by whatever high-frequency content the source already had, so
/// on a bright signal it under-reports clipping. `rail_pct` is the number to
/// trust; this one catches gross splatter that never reaches the rail.
fn edge_energy_db(pcm: &[i16]) -> f32 {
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

fn write_wav(path: &str, pcm: &[i16]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;
    let data_bytes = (pcm.len() * 2) as u32;
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data_bytes).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?; // fmt chunk size
    f.write_all(&1u16.to_le_bytes())?; // PCM
    f.write_all(&1u16.to_le_bytes())?; // mono
    f.write_all(&48_000u32.to_le_bytes())?;
    f.write_all(&(48_000u32 * 2).to_le_bytes())?; // byte rate
    f.write_all(&2u16.to_le_bytes())?; // block align
    f.write_all(&16u16.to_le_bytes())?; // bits
    f.write_all(b"data")?;
    f.write_all(&data_bytes.to_le_bytes())?;
    for &s in pcm {
        f.write_all(&s.to_le_bytes())?;
    }
    Ok(())
}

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
            write_wav(&row.file, &row.pcm).expect("write wav");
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
