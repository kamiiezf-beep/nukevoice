# nukevoice

Your mic, on a chain that uses Discord's ceiling instead of bumping against it.

Three crates, one idea: **the ceiling is not the interesting part, what you do
under it is.**

| crate | what it is | tests |
|---|---|---|
| `nukevoice-core` | the audio chain - K-weighting, loudness rider, lookahead limiter - and the fail-closed ini reader | 43 |
| `nukevoice-scan` | a read-only PE reader - find Discord's voice symbols **by name** | 16 |
| `nukevoice-hook` | a fail-closed inline x64 detour engine + the Discord DLL and injector | 15 |

74 tests, zero warnings, `cargo test --workspace --release`.

---

## The ceiling, stated honestly

Discord's voice path accepts 16-bit signed PCM. That means a hard limit of
**±32767** per sample, and no amount of cleverness gets a sample past it. Every
"you can be 10x louder" claim you have ever read about a voice module is a claim
about hitting that rail harder, not about passing it.

So this project does not claim to exceed the ceiling. It claims something
narrower and more useful:

> Two chains can both peak at 32767 and be nowhere near the same volume over a
> whole sentence, because loudness is the *average* of speech, not its peak.

A single loud syllable decides a peak. A whole sentence decides loudness. That
gap is the entire budget, and every existing tool spends it the same lazy way:
multiply, let the rail clip the overflow, call it louder.

The measured consequences are below.

## Why not just multiply

The `x2` and `x10` modules (and patches, and every "boost" toggle) are a static
gain followed by an implicit clamp. Three things follow from that, all of them
measurable:

1. **The gain is fixed, so it is right for one input level and wrong for every
   other one.** A quiet mic needs 30 dB; give it 6 and nothing happens. A loud
   mic needs 0; give it 20 and the peaks flatten.
2. **Clipping is not loudness.** Past the rail, more gain adds distortion, not
   amplitude. `x10` on a healthy mic spends 2.84% of the file against the rail
   to buy 17.5 LU — and a limiter on the same mic buys 12.7 LU at 0.13% rail.
3. **It has no idea what a syllable is.** Loud bursts clip, quiet syllables stay
   quiet, and the gap between them is untouched because a constant does not
   change a gap.

## Why a limiter plus a rider

The chain is four stages, in this order:

```
input → loudness rider (slow, on block RMS) → lookahead limiter → 16-bit, ceiling 0.9825
```

The **rider** lifts or lowers the whole signal so the limiter is doing a
consistent, small amount of work — it is driven by the limiter's *gain reduction
error*, not by the input level, which means it is correcting the thing that
actually matters (how hard the ceiling is being leaned on) rather than a proxy
for it.

The **limiter** has a 5 ms lookahead, so it sees a transient before it arrives
and rides it down with a smooth gain envelope instead of a corner. That is the
difference between a breath catching and a sample going flat.

Two details that took a rewrite to get right, both of them in `rider.rs`:

- **The rider seeds itself on first speech** instead of walking up from 0 dB. A
  controller that starts at a guess takes seconds to arrive, and for those
  seconds the first words of the call are quiet. It measures once (400 ms), places
  itself, then hands over to the controller.
- **The gate is block RMS at −50 dBFS, not the 400 ms LUFS meter.** The slow
  meter is the right measure of *level* and a terrible gate: after the last word
  it drifts down for a second or two, and a controller watching it keeps lifting
  through the pause, so the next word arrives already too hot. Block RMS is zero
  the instant the room goes quiet.

## Measured

`cargo run --release -p nukevoice-core --example measure` — 6 s of speech-shaped
test signal (harmonic stack through two formant resonances, syllable-rate
envelope, real pauses, and in case C a train of 14 dB-over-body bursts standing
in for the laugh / cough / kid in the next room), pushed through every processor,
all ending at the same ceiling.

`rail %` is the percentage of samples within half a dB of full scale. That is
the honest distortion number: it is literally "how much of this output is wall".

### A — healthy mic, −12 dBFS

| processor | peak | LUFS | vs source | spread | rail % |
|---|---|---|---|---|---|
| untouched | −12.00 | −32.8 | +0.0 | 3.6 | 0.00 |
| x2 | −5.98 | −26.8 | +6.0 | 4.6 | 0.00 |
| x10 | −0.00 | −15.3 | +17.5 | 4.5 | **2.84** |
| flat gain to ceiling | −0.15 | −21.0 | +11.8 | 4.6 | 0.10 |
| **nukevoice** | −0.38 | −20.1 | **+12.7** | 4.6 | **0.13** |

### B — quiet mic, −30 dBFS

| processor | peak | LUFS | vs source | spread | rail % |
|---|---|---|---|---|---|
| untouched | −30.00 | −50.8 | +0.0 | 1.6 | 0.00 |
| x2 | −23.98 | −44.8 | +6.0 | 3.6 | 0.00 |
| x10 | −10.00 | −30.8 | +20.0 | 3.6 | 0.00 |
| flat gain to ceiling | −0.15 | −21.0 | +29.9 | 4.6 | 0.10 |
| **nukevoice** | −0.38 | −20.1 | **+30.7** | 4.4 | 0.12 |

### C — shouty: −6 dBFS peak, 14 dB bursts over the body

| processor | peak | LUFS | vs source | spread | rail % |
|---|---|---|---|---|---|
| untouched | −6.00 | −35.6 | +0.0 | 13.0 | 0.00 |
| x2 | −0.00 | −29.6 | +6.0 | 13.2 | 0.02 |
| x10 | −0.00 | −18.9 | +16.7 | 8.6 | **1.45** |
| flat gain to ceiling | −0.15 | −29.8 | +5.8 | 13.2 | 0.01 |
| **nukevoice** | −0.38 | −20.2 | **+15.4** | **4.1** | 0.12 |

### Reading it

- **Healthy mic**: +0.9 LU over the best possible static gain, +12.7 LU over
  untouched, at 0.13% rail — cheaper than `x10`'s 17.5 LU at 2.84%.
- **Quiet mic**: +0.9 LU over static gain and **+10.7 LU over x10**, because a
  fixed ×10 cannot invent the 20 dB the mic never sent. This is the case every
  boost toggle fails completely.
- **Shouty mic**: the case that matters. `x10` reads 1.3 LU higher and spends
  **1.45% of the file flat against the rail** to get there. nukevoice lands at
  0.12% rail with the loud-to-quiet spread cut from **13.0 LU to 4.1 LU** — the
  quiet syllables got lifted instead of the loud ones getting crushed.

One honest caveat on spread: a compressor that squashes *everything* into a flat
wall would also lower spread and sound terrible. What separates "lifted" from
"squashed" is the rail figure. nukevoice's spread is low while its rail is 0.12%,
which means the quiet parts moved up, not that the loud parts got maimed.

The WAVs are written to `crates/core/samples/` by the same command. Listen to
case A files `03-flat-gain.wav` and `04-nukevoice.wav` back to back.

## Symbol resolution, not offsets

Every Discord voice hook you can find carries a hardcoded offset. They work
until the next update, and then they are wrong in the worst way: the offset still
points somewhere, it just points at the wrong function, and the hook calls it.

`discord_voice.node` exports **275 decorated C++ symbols by name** — in build
1.0.9270, `?SetMicVolume@Discord@@QEAAXM@Z` and its friends. Discord cannot
rename those without breaking their own build. So `nukevoice-scan` reads the
export table, and the hook resolves what it needs by name at runtime.

```
cargo run --release -p nukevoice-scan --example scan_node -- <path to discord_voice.node>
```

Against 1.0.9270 this reports all six required symbols resolved, at real
function starts, zero thunks:

| symbol | RVA | size |
|---|---|---|
| `SetMicVolume` | `0x000AD570` | 796 B |
| `SetVoiceSampleRateCap` | `0x000ADEE0` | 777 B |
| `SetVoiceChannelCountCap` | `0x000AE1F0` | 777 B |
| `StartRecordingRawSamples` | `0x000B4B50` | 1393 B |
| `SetAutomaticGainControl` | `0x00097A90` | 772 B |
| `ApplyMediaFilterSettings` | `0x000B8750` | 1785 B |

Those RVAs are what the scanner *found*, not what it was told. Run the command
on a new build and it either resolves everything or names what it could not — a
refusal, not a guess.

The scanner also reads `.pdata`, which is a complete authoritative map of every
function boundary in the image (26,151 functions covering 12.3 MB of a 14.6 MB
`.text`), so it can say whether a symbol is a thunk and which function an address
is really inside.

## The hook

```
nukevoice-inject --name Discord.exe target\release\nukevoice_hook.dll
```

`--wait <seconds>` (default 15) follows `%LOCALAPPDATA%\nukevoice\nukevoice.log`
after injecting and prints what the hook writes, stopping at the report line.
That closes the loop a silent inject leaves open: the call returning only means a
remote thread was created, not that the hook found its symbols. Join a call first
— `discord_voice.node` loads with the voice engine, and `--wait 120` gives it
time — and the log says which rail installed, which was refused, and which the
config turned off. `--no-wait` is the old behaviour.

Two remote threads on purpose: the first calls `LoadLibraryW`, the second calls
the DLL's exported `nukevoice_start`. Doing the work in `DllMain` would run it
under the loader lock. The address of `nukevoice_start` is not guessed either —
the DLL is parsed on disk for its export RVA, the module base is read out of the
target with `EnumProcessModules`, and the two are added.

What it installs, and they are all pass-through — capture, then call the
original through the trampoline:

- `SetVoiceSampleRateCap` and `SetMicVolume` — to capture the live `Discord*`
  instance. Two rails because either might be the first one called.
- `StartRecordingRawSamples` — records the MSVC `std::function` blob Discord
  registers, which is the missing ground truth for the sample tap.

Then, once an instance is known: AGC **off** (so nothing fights the rider),
noise suppression **off** (a gate on a quiet syllable is the exact thing the
rider exists to prevent), system input processing **bypassed**, sample rate cap
**48000**. Every one of those is a config key, not a build-time choice — see
[Configuration](#configuration).

The detour engine refuses anything it cannot fully decode, refuses a function
too short to hold the 14-byte absolute jump, and re-encodes relocated
instructions at the trampoline address so RIP-relative operands stay correct.
Every failure path leaves the target untouched — five tests cover that, including
"the target was written to anyway" as an explicit assertion.

### Configuration

`%LOCALAPPDATA%\nukevoice\nukevoice.ini`, next to the log. Missing is normal and
means the defaults, which are the ones this README describes. There is a
commented copy in `nukevoice.ini.example`; copy it only when something needs to
be turned off.

```ini
[hooks]
module_wait_ms = 1800000
set_mic_volume = true
set_sample_rate_cap = true
start_recording_raw_samples = true

[voice]
disable_agc = true
disable_noise_suppression = true
bypass_system_processing = true
sample_rate_cap = 48000
```

Why it is shaped like this:

- **A malformed file is refused whole, not half-applied.** The hook runs inside a
  live voice engine; a config where one key silently fell back to its default and
  the rest took effect is a config the user has to read the log to understand. One
  bad value, one line in the log, all defaults.
- **A duplicated key is an error, not a last-wins.** Two lines setting the same
  thing means somebody lost track of one of them.
- **Typed reads never coerce.** `sample_rate_cap = 48k` fails; `disable_agc =
  maybe` fails. Values are taken literally after trimming, so a trailing
  `; comment` is part of the value and fails loudly rather than being cut off
  mid-value.
- **Unknown keys are named and ignored**, because a file written for a later
  build should still run on this one.
- **Both capture rails off is refused**, because then the instance is never found
  and every other key in the file is a no-op.
- `sample_rate_cap = 0` means "leave Discord's own cap alone", which is a
  different statement from omitting the key and worth being able to say.

The loader is 10 tests in `crates/hook/src/settings.rs` plus 15 in
`crates/core/src/ini.rs`, all offline, all against the parser rather than against
the running client.

### What is verified and what is not

Verified here: the chain (43 tests, measured), the PE reader against the real
module (16 tests), the detour engine and the config loader (15 tests), the DLL's
exports (3 resolved at real function starts), the injector (builds clean, resolves
the entry point from the export table).

Not verified here: anything that requires running inside Discord. The hook
cannot be end-to-end tested from this machine without joining a voice channel in
a live client, so `apply_settings` calling `SetNoiseSuppression(false)` and
`SetAudioInputBypassSystemProcessing(true)` is untested against a live process.
The log at `%LOCALAPPDATA%\nukevoice\nukevoice.log` says exactly which rail
installed, which was refused, and which the config turned off — read it first.

**The sample tap is not implemented.** `StartRecordingRawSamples` takes an MSVC
`std::function`, 64 bytes of implementation-defined layout. Building one from
Rust would be a guess dressed as code. The rail records the exact blob Discord
passes in, which is the one piece of ground truth needed to finish it properly.
This repo ships the capture; it does not ship a fabricated callback.

## Cloak voice

Hiding the green speaking ring has nothing to do with the audio chain. It is the
JavaScript half, shipped separately as
[`stealth-speaking`](https://github.com/kamiiezf-beep/stealth-speaking) — a Vencord /
BetterDiscord port that stops the local client from reporting `SPEAKING` for your
own user. Install it alongside whichever of these you use. It does not care where
the audio comes from.

## Build

```
cargo build --workspace --release
cargo test  --workspace --release
```

One cargo wart worth knowing: `cargo build -p nukevoice-hook --bins` builds the
library as an rlib dependency of the injector and never uplifts the cdylib, so
`target\release\nukevoice_hook.dll` silently stays at its previous build. Build
`nukevoice-hook` without `--bins` (or the whole workspace) and it appears. The
check script does it the right way and asserts the export afterwards.

Pre-flight against the installed module (gated, skips cleanly when unset):

```
set NUKEVOICE_NODE=%LOCALAPPDATA%\Discord\app-1.0.9270\modules\discord_voice-1\discord_voice\discord_voice.node
cargo test -p nukevoice-scan -- --nocapture
```

Requires the `x86_64-pc-windows-gnu` target (mingw-w64). No MSVC toolchain
needed.

## Where the ceiling argument lives

[docs/ceiling.md](docs/ceiling.md) — the fact sheet, the three classes of
modification (hooks, patchers, modules), and why none of them exceeds ±32767.
[docs/measurements.md](docs/measurements.md) — the full method behind the tables
above, including how the test signal is built and what each metric is a proxy for.
