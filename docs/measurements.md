# How the numbers were produced

Everything in the top-level README comes from one command:

```
cargo run --release -p nukevoice-core --example measure
```

It prints three tables and writes WAVs to `crates/core/samples/`. No number in
the README was typed by hand from a different run.

## The test signal

Not a recording — a recording would be better, and you should listen to the WAVs
rather than trusting the table. But the synthetic signal is built to have the
properties that matter and to flatter nobody:

- a **voiced harmonic stack** (24 harmonics, falling 1/h spectrum) rather than a
  sine. A pure sine flatters every limiter, because a sine has no transients.
- **two formant resonances** at 700 Hz and 1200 Hz evaluated per harmonic, so it
  has something resembling vowel structure.
- **syllable-rate amplitude modulation** at ~4 Hz, squared so the gaps are real
  gaps.
- **a pause every 1.5 s**, so the gate and the rider both get exercised.
- **slight pitch drift**, so nothing resonates sympathetically by accident.
- for case C only, **a train of 150 ms bursts 14 dB over the body**, with soft
  edges (a raised-sine envelope, not a step) so the burst itself is not a
  discontinuity that would count as clipping on its own.

It is then normalised to an exact stated peak, because "how loud is the mic" is
the single biggest variable in this comparison and leaving it implicit is how
these tables usually end up misleading.

## The processors

| row | what it does |
|---|---|
| untouched | normalised, split to i16, nothing else |
| x2 | `sample * 2`, clamp |
| x10 | `sample * 10`, clamp |
| flat gain to ceiling | `sample * (0.9825 / peak)`, clamp — the fairest possible "just turn it up" |
| nukevoice | the full chain, input gain 1.0 |
| nukevoice, no rider | the chain with the rider disabled, flat gain to ceiling — isolates what the limiter alone buys |

The "flat gain to ceiling" row exists so the comparison is not a rigged one
against a deliberately-stupid strawman. It is the best a static gain can do, and
it is what nukevoice has to beat.

## The metrics

**peak dBFS** — straightforward. Every row had to end near the same place or the
comparison would be a lie about who had more headroom to spend.

**LUFS** — BS.1770-4 K-weighted loudness over the whole file. The thing the ear
actually calls volume. `kweight.rs` is tested against the standard's own
reference cases (a full-scale 1 kHz sine reads −3.01 LUFS; halving it reads
exactly 6 LU lower).

**spread** — the 90th minus the 10th percentile of 400 ms short-term loudness
windows, hopping 100 ms, with windows below −50 LUFS dropped so pause length does
not dominate. This is the loud-to-quiet gap: how uneven the utterance is. Lower
is more even. **The first second is skipped**, because every row starts from a
cold rider and a cold filter, and measuring the fade-in is measuring the start of
a file rather than the behaviour of a processor. (Skipping the first second is
what moved the healthy-mic spread from 13.4 to 4.6 in an earlier run — that 13.4
was the warm-up being measured as if it were the material.)

**rail %** — the percentage of samples within half a dB of full scale (±30850).
This is the honest distortion number, and it is the one to trust. It is literally
"how much of this output is wall".

**edges dB** — energy in the sample-to-sample difference relative to the signal's
own energy. Kept as a *secondary* reading only. It rises when a waveform gets
corners, but it is dominated by whatever high-frequency content the source
already had, so on a bright signal it under-reports clipping. Across every row in
every case it moves by less than 0.6 dB, which tells you it is not a sensitive
clipping proxy here — the rail figure is.

## What the caveats are

- **Spread alone cannot distinguish "lifted" from "squashed".** A compressor that
  flattens everything into a wall would also lower spread and sound awful. The
  rail figure is what separates them: nukevoice's spread is low *while its rail
  is 0.12%*, which means the quiet parts moved up rather than the loud parts
  being maimed.
- **Case C's LKFS is 1.3 LU lower than `x10`.** That is real and it is in the
  README. `x10` is louder on that case and spends 1.45% of the file flat against
  the rail, with the spread still at 8.6 LU. nukevoice lands 1.3 LU under it,
  with 12× less clipping and the spread at 4.1. If raw LKFS on a shouty source is
  the only thing that matters, `x10` wins that one column.
- **A synthetic signal is a synthetic signal.** It has no plosives, no room, no
  proximity effect, no breath noise. The WAVs are 16-bit mono 48 kHz, the same
  format Discord's encoder is fed — listen to them, especially case A
  `03-flat-gain.wav` against `04-nukevoice.wav`, and case C's `04` against `02`.

## Regenerating

```
cargo run --release -p nukevoice-core --example measure
```

3 cases × 6 processors, ~13 s of compile plus ~2 s of run on a warm target dir.
Sample WAVs are git-ignored; the command creates them.
