# nukevoice

Your mic, on a chain that uses Discord's ceiling instead of bumping against it.

Three crates, one idea: **the ceiling is not the interesting part, what you do
under it is.**

| crate | what it is | tests |
|---|---|---|
| `nukevoice-core` | the audio chain - K-weighting, loudness rider, lookahead limiter - the ini reader, the WAV reader and the offline renderer | 62 |
| `nukevoice-scan` | a read-only PE reader - find Discord's voice symbols **by name**, and the name table itself | 19 |
| `nukevoice-hook` | a fail-closed inline x64 detour engine, the Discord DLL and injector, a control-panel window, and a reader for the raw-tap `std::function` blob | 28 |

111 tests, zero warnings, `cargo test --workspace --release`.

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

The WAVs are written to `samples/` at the repo root by the same command. Listen to
case A files `03-flat-gain.wav` and `04-nukevoice.wav` back to back.

## Your own recording

The table above is synthetic material, because that is the only way to compare
`x2`, `x10` and this chain on identical input. The question a user actually has
is about their own mic, and that is answerable offline — before anything is
injected into Discord:

```
nukevoice-render in.wav out.wav
nukevoice-render in.wav out.wav --gain-db 12 --target-lufs -17
```

```
                before       after     delta
lufs            -33.98       -7.68    +26.30
peak            -24.44       -0.38    +24.06
spread            1.99        2.30     +0.31
rail             0.00%       2.66%    +2.66%

chain   gain +0.00 dB, rider on, seed -17.0 LUFS, ceiling -0.15 dBFS
        limiter peak reduction 5.28 dB, rider moved +0.00 .. +29.98 dB
```

That output is a synthetic 220 Hz tone with a 3 Hz amplitude envelope, kept
because it shows the mechanics clearly: 26 dB of lift, and the cost of it printed
next to it as a rail figure. On speech the rail stays near zero and the loudness
gain is smaller — run it on a real recording and read both lines together, because
a big number on the `lufs` row with a big number on the `rail` row is a trade,
not a win.

Input must be 16-bit PCM at 48 kHz. That is not laziness — resampling inside the
renderer would make every number a measurement of the resampler. It refuses with
the ffmpeg line to convert with, once:

```
nukevoice-render: bad.wav: sample rate 44100 Hz; nukevoice runs at 48000 only.
  Convert first (ffmpeg -i in.wav -ar 48000 -ac 1 out.wav)
```

Stereo is averaged to mono, which is what a stereo mic capture reduces to before
it reaches the chain. Averaging is a choice: an artificially upmixed file (mono
duplicated with ffmpeg's pan law) reads 3 dB quieter than its source because each
channel holds 1/√2. Real stereo recordings do not have that problem, and a
downmix by summing would clip instead.

Options: `--gain <x>`, `--gain-db <db>` (−60..60), `--target-lufs <L>` (−60..−5),
`--max-ride <db>` (0..48), `--ceiling <db>` (−12..<0), `--lookahead <ms>` (1..20),
`--no-rider` for plain gain plus the limiter. The seed is where the rider starts
on the first speech, not a clamp — after that it follows limiter reduction, which
is why a synthetic steady tone overshoots it and a sentence does not.

The measurement helpers live in the library (`crates/core/src/metrics.rs`) rather
than in the example, so the renderer and the published table are computed by the
same code. A metric with two implementations is a metric that will disagree with
itself eventually.

## Recording what actually ships

`Ctrl+Shift+R` starts and stops a WAV capture. It records the PCM buffer that is
one instruction away from `opus_encode`, which is the only recording that answers
"what did the other side hear": post-DSP, pre-encode, at the encoder's own rate
and channel count. With the chain bypassed it is the untouched mic frame, so the
same key is also the A/B.

```
%LOCALAPPDATA%\nukevoice\recordings\nukevoice-20261204-183012.wav
```

16-bit PCM, 48 kHz, channels as the encoder is being handed them. The Status tab
grows a `recording` row - elapsed seconds, the file name, and a dropped-frame
count that should be zero.

Why it taps there instead of `StartRecordingRawSamples`: that export takes an
MSVC `std::function`, 64 bytes of implementation-defined layout that Discord
calls later. Synthesising one from Rust is a guess, and a wrong guess inside a
live voice engine drops somebody's call. The PCM buffer the encoder is about to
read has no ABI in question at all.

The audio thread never touches the disk. `push` is one atomic load when idle;
while recording it `try_lock`s a fixed-capacity ring, copies, and returns. A
contended lock costs one frame and increments the dropped count rather than
blocking the audio thread. A writer thread drains the ring every 20 ms, does all
the allocation, and patches the two RIFF sizes on stop - which is why the file is
playable while it is still being written, and complete if the renderer is killed.

The ring refuses a chunk whole rather than truncating it. A partial frame would
shear the channel interleave for the rest of the file, and a recording that is
subtly wrong is worse than one with a visible gap.

Ceilings: 2 s of ring, 30 minutes per file (~345 MB at 48 kHz stereo), and a
write error stops the capture instead of spinning. The log gets one line at start
and one at stop with the sample count, the dropped count and the path.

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

Against 1.0.9270 this reports all seven required symbols resolved, at real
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

## The panel

The DLL creates a window when it loads. Not a tray icon, not a log tail — a window
inside Discord's process, reading the same atomics the detours write.

```
┌──────────────────────────────────────────────────┐
│ nukevoice                                        │
│ pid 11584  ·  waiting for discord_voice.node     │
│                                                  │
│ rails            0 of 3 installed                │
│ instance         waiting for the first voice call│
│ raw tap blob     none yet - start a call         │
│ rate cap seen    not called yet                  │
│ mic volume       not called yet                  │
│ uptime           00:33                           │
│                                                  │
│ [Re-apply settings] [Copy report] [Open log] [Close] │
└──────────────────────────────────────────────────┘
```

It opens **before** the install, not after, because the install blocks until
`discord_voice.node` exists — up to half an hour — and a window that appears half
an hour after the injection is a window nobody connects to the injection. So the
first frame says "waiting", the uptime ticks from the moment the DLL attached, and
each row turns green as the thing it describes actually happens.

Why a window and not a log: a second process reading a file has a poll interval, a
stale read, and a copy of the truth that can disagree with the hook. This is the
hook talking about itself with nothing in between.

Why hand-painted and not a toolkit: a toolkit is a dependency tree inside somebody
else's audio process. This is `user32` + `gdi32`, one window, two fonts, four
rectangles that behave like buttons, and a 250 ms timer that asks for a repaint.
Nothing allocates on the paint path.

| row | what it means |
|---|---|
| rails | how many of the three detours have a live trampoline — what installed, not what was asked for |
| instance | the live `Discord*`, captured from the first hooked call |
| raw tap blob | bytes captured from `StartRecordingRawSamples`; the input to the sample tap |
| rate cap seen | the cap Discord itself passed in, which is the client's own idea of the ceiling |
| mic volume | the last value Discord pushed through `SetMicVolume` |
| uptime | since `DllMain`, so the first frame proves the timer is running |

`Apply to Discord` runs the Voice tab's settings against the captured instance —
the hook applies them once, on first capture, so an ini edit otherwise needs a
restart.
`Copy report` puts the same line the log ends with on the clipboard. `Open log`
opens `%LOCALAPPDATA%\nukevoice\nukevoice.log`. `Close` closes the window; the
detours stay installed, and the exported `nukevoice_panel` raises it again.

`[panel] show_panel = false` injects with no window.

The panel has four tabs: **Status** (what installed and what it is doing),
**Effects** (the DSP chain and the one-click presets), **Voice** (channel mode,
sample-rate cap, codec options, turbo, stealth) and **About** (the short version
of this file). The tab strip is clickable; the active tab is remembered for the
life of the window.

`Ctrl+Shift+N` summons the panel from anywhere, with `Ctrl+Alt+N` as the fallback
when the first combination belongs to another overlay. `Ctrl+Shift+R` starts and
stops a recording - a separate registration, so losing one key never costs the
other. Both are registered on a dedicated thread with a null window, so neither
needs the panel to exist and both work after the window was closed. A renderer
process is never allowed to call
`SetForegroundWindow` for itself, so the panel is raised with a topmost round trip
instead: visible, but not pinned above everything.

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

Discord runs five processes with the same image name and **only the renderer that
owns a call has `discord_voice.node`**. Picking the first match works exactly once
out of five, and the failure is quiet: the hook installs, finds no module, and
waits out its budget. So:

```
nukevoice-inject --list
```

```
pid     voice   process
11584   yes     Discord.exe
2232    -       Discord.exe
...
```

and `--voice` targets the one that has the module, waiting for it if no call has
started yet:

```
nukevoice-inject --voice --wait-module 600 target\release\nukevoice_hook.dll
```

`--wait-module` defaults to 300 s and is separate from `--wait`: the first is how
long to look for the process that owns the call, the second is how long to follow
the log afterwards. `--voice` with no `--name` means `Discord.exe`; with `--name`
it works for any client.

Three threads, and each one is there for a different reason. The first remote
thread calls `LoadLibraryW` — doing that in `DllMain` would run under the loader
lock. The second calls the exported `nukevoice_start`, whose address is not
guessed: the DLL is parsed on disk for its export RVA, the module base is read
out of the target with `EnumProcessModules`, and the two are added. The third is
spawned by `nukevoice_start` itself, because the install has to poll for
`discord_voice.node` — up to `module_wait_ms`, half an hour by default, since the
voice module only loads on the first voice-channel join. `nukevoice_start`
therefore returns in milliseconds and the injector exits instead of hanging on a
wait that is measured in minutes. If spawning that worker fails, `nukevoice_start`
logs it, clears its started flag and returns `1`, so a later injection is not
silently treated as already running.

That plumbing is checkable without Discord, which is worth doing before trusting
it with a call. Start any 64-bit process that will never load a voice module and
inject into it:

```
notepad
nukevoice-inject --pid <its pid> --wait 3 nukevoice_hook.dll
```

```
loaded nukevoice_hook.dll into pid 13228 at 0x7fffe1670000; nukevoice_start at 0x7fffe1676e20 returned and its worker is watching for the voice module
  (no report line yet - the voice module may not be loaded; join a call and run with --wait 120)
```

`0x7fffe1676e20` minus `0x7fffe1670000` is `0x6e20`, which is exactly the export
RVA the PE parser found on disk — the address arithmetic, the remote loads, the
export lookup and the log all proven in one command, with nothing to break. With
`--no-wait` that whole thing takes 37 ms. The log then holds:

```
[13228] DLL attached
[13228] nukevoice_start
[13228] rails[rate_cap=true mic_volume=true raw_tap=true] actions[agc_off=true ns_off=true bypass=true cap=48000]
```

and the worker sits in its poll loop until the process closes, because
`discord_voice.node` is not going to appear in notepad. That is the shape of a
correct injection into a real client too: inject, get your prompt back, join a
call, and the hook installs the moment the module arrives.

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

Verified here: the chain and its offline renderer (62 tests, measured), the PE
reader against the real module (16 tests), the detour engine, the config loader
and the blob reader (24 tests), the DLL's exports (3 resolved at real function
starts), and the injector end to end against a live process — a remote
`LoadLibraryW`, a second remote thread, `nukevoice_start` reached through the
module base plus its export RVA, and a log line written from inside the target.
That last one used a process with no voice module, so it proves the plumbing
without touching anybody's call.

Not verified here: anything that requires Discord's voice module to be loaded.
The hook cannot be end-to-end tested from this machine without joining a voice
channel in a live client, so `apply_settings` calling `SetNoiseSuppression(false)`
and `SetAudioInputBypassSystemProcessing(true)` is untested against a live
process, and the raw-tap blob report has only ever run on synthetic blobs.
The log at `%LOCALAPPDATA%\nukevoice\nukevoice.log` says exactly which rail
installed, which was refused, and which the config turned off — read it first.

**The sample tap is not implemented.** `StartRecordingRawSamples` takes an MSVC
`std::function`, 64 bytes of implementation-defined layout. Building one from
Rust would be a guess dressed as code. The rail records the exact blob Discord
passes in, which is the one piece of ground truth needed to finish it properly.
This repo ships the capture; it does not ship a fabricated callback.

### Reading the raw tap blob

The log does not stop at a hex dump, because a hex dump is 64 bytes of nobody's
problem. When the tap registers, the hook logs the object's address and the whole
blob, then classifies every 8-byte word against the loaded module's real extent:

```
module image size 0x15A6000
raw tap registered at 0x000001A27B3F1C40, std::function blob (64 bytes): 4C8B...
raw tap blob: 64 bytes, module 0x00007FF7A2B40000 + 0x15A6000
  blob  0.. 7: 0x00007FF7A2B5C1F0  in module, rva 0x1C1F0
  blob  8..15: 0x000001A27B3F1C40  outside the module
  ...
  layout if this is an MSVC x64 std::function (a claim, not a reading): storage 0..47, target 48..55, space 56..63
  target 0x00007FF7A2B5C220, space 0x0000000000000000; a target inside the storage means the callable is inline, a target in the module means its _Do_call is too
```

Three things fall out of that, and they are exactly the three things needed to
finish the tap honestly:

- **whether the callable is inline or heap-allocated** — a `target` equal to the
  blob's own address means the small-object buffer is in use;
- **where `_Do_call` lives**, as an RVA into `discord_voice.node`, which is a
  five-line disassembly away from its signature;
- **whether the layout claim above is even true for this build**, because a
  pointer landing in the storage region would falsify it immediately.

The image extent is read from the module's own `PE32+` header (`SizeOfImage`), not
from the file on disk, and if the header cannot be read the report says so and
skips the classification rather than inventing a range. The reader itself
(`crates/hook/src/blob.rs`) is pure, tested against synthetic blobs, and refuses
to dereference anything: it never reads through a word it classified, so a bogus
pointer produces a printed value rather than a crash inside somebody's call.

## Will it install?

The hook refuses any rail whose symbol it cannot resolve, which is correct and
also means a Discord update can leave you with a hook that quietly does less than
you asked. `nukevoice-doctor` answers that before you inject anything:

```
nukevoice-doctor
```

```
found 1 install
  Discord            1.0.9270   C:\Users\…\app-1.0.9270\modules\discord_voice-1\discord_voice\discord_voice.node

C:\Users\…\discord_voice.node
  PE32+ x64, image base 0x180000000, 22627768 B, 275 exports, 26151 functions

  role   symbol                                       rva    size  verdict
  rail   SetVoiceSampleRateCap                 0x000ADEE0     777  real code
  rail   SetMicVolume                          0x000AD570     796  real code
  rail   StartRecordingRawSamples              0x000B4B50    1393  real code
  action SetAutomaticGainControl               0x00097A90     772  real code
  action SetNoiseSuppression                   0x000973E0     765  real code
  action SetAudioInputBypassSystemProcessing   0x000A9F40     776  real code

  ready. the hook resolves all six names in this build.
```

`real code` means the symbol's RVA is the beginning of an entry in the module's
exception directory — a function the detour engine can decode and patch. A symbol
that lands *inside* a larger function is reported as such and counted as unusable,
because that is not what the hook expects and it is better to say so here than to
find out from a refused detour at runtime. `--all` checks every app directory
Discord left behind (it keeps several), and `--node <path>` points it at a dump or
another client.

Exit code 0 is ready, 1 is a symbol it cannot use, 2 is nothing found. It reads a
file, opens no process, and writes nothing.

## Stealth speaking

Discord sends a `SPEAKING` opcode when the voice engine tells the renderer that
the local user started talking, and the green ring is the server echoing it back.
The source of that transition is the addon's `setOnSpeakingCallback`.

The addon registers its `VoiceConnection` class inside `napi_register_module_v1`,
which runs when the renderer first requires `discord_voice.node` — before any
injector can attach. By then V8 has copied the method pointers into its function
templates, so detouring the registration afterwards is a hook on a call that has
already happened. nukevoice therefore does two things:

- `nukevoice-inject --patch-voice` rewrites the voice engine's JavaScript wrapper
  once, before Discord starts. It is idempotent, keeps
  `index.js.nukevoice-orig`, and gates both speaking bindings on a marker file.
- The DLL mirrors the panel's `Stealth speak` switch into
  `%LOCALAPPDATA%\nukevoice\stealth.off`: absent means stealth, present means the
  callback goes through untouched. The wrapper reads it on every call, so the
  switch takes effect on the next voice connection.

The first withheld registration writes one line to
`%LOCALAPPDATA%\nukevoice\stealth.log` as evidence. Audio is untouched: the
encoder keeps producing frames at the same rate, the packets keep flowing, and
only the self-report is missing.

The DLL still detours `napi_define_class` and `napi_define_properties` for the
case where it is loaded before the voice module, and it still tries to replace
the two method bodies by following the addon's descriptor data. Both are logged;
on the current Stable build the class is already registered and the wrapper patch
is the path that bites.

## The userscript port

Hiding the green speaking ring now lives in this project — see
[Stealth speaking](#stealth-speaking). The separate
[`stealth-speaking`](https://github.com/kamiiezf-beep/stealth-speaking) build is the
Vencord / BetterDiscord port for clients where a native hook is not an option. It
does not care where the audio comes from.

## Detection surface

The honest version of "will this be detected": here is every change nukevoice makes
to a running client, and what a scanner comparing the live image against the file
on disk will see.

Two encoder modes, selected with `hook_mode` in `[hooks]`:

- `breakpoint` (default) — a `DR0` hardware breakpoint plus a vectored exception
  handler. **Nothing is written to the image.** A `.text` diff returns zero
  differing bytes, because there is nothing to differ.
- `inline` — a 14-byte absolute jump written over the function. Caught by a
  `.text` diff, by design. Kept because it is the simplest thing that can work
  and the fallback if a future client build breaks the breakpoint path.

| change | where | visible as |
|---|---|---|
| `opus_encode` hardware breakpoint (`hook_mode = breakpoint`) | `DR0` on every thread that calls it | **nothing** - the image is byte-identical to the file |
| `opus_encode` inline jump (`hook_mode = inline`) | `discord_voice.node!opus_encode` | inline patch - caught by a `.text` diff |
| Node-API export detours | `Discord.exe!napi_*` | nothing - `Discord.exe` is not diffed by the common scanners |
| Turbo encoder field writes | encoder heap object, `+0xA4` | nothing - data, not code |
| Cloak DLL (PEB unlink + header wipe) | own module | nothing - no module list entry to walk |
| Stealth speaking wrapper patch | `discord_voice/index.js` on disk | nothing at runtime - the file on disk is the reference |

### What the breakpoint mode actually costs

It is not free, and the costs are the reason `inline` still exists:

- A debug exception per encoded frame. Measured here at four interceptions across
  four separate encoder objects in one call, with the renderer healthy throughout.
  The exception is a few microseconds against a 20 ms frame.
- Every thread needs arming, and threads are created after install. A sweeper
  thread arms new ones: every 500 ms for the first minute, then every 5 s.
- The replacement must re-arm its own thread before returning. A return path that
  skips it silently loses the hook on that thread for the life of the process -
  no error, no crash, just audio that stops being processed. `panic = "abort"`
  means no unwinding can save it, which is why the wrapper and the body are
  separate functions.

### What was verified, and how

The claim is a number, not a sentence. On a live renderer:

```
section .text: rva 0x1000 size 0xDE72D9 raw 0x400
file   : 55 41 57 41 56 41 55 41 54 56 57 53 48 83 EC 18 ...
memory : 55 41 57 41 56 41 55 41 54 56 57 53 48 83 EC 18 ...
diff   : 0 byte(s) different in the first 64 bytes
inline detour would have changed 14 of the first 14 bytes
```

That is `tools/verify-text-image.ps1` against a real process, while the hook was
live and had already intercepted. The same read under `hook_mode = inline` differs
in all 14 of the first 14 bytes.

### What nukevoice does not do, and will not claim

1. It does not keep a pristine copy and restore it on a schedule. A scanner
   invoked at the wrong moment sees the original bytes and misses a live hook -
   an accident, not a technique.
2. It does not hide the breakpoint from a scanner that reads `DR0`..`DR7` for
   every thread. Nothing in user mode can. It removes the *image* difference, not
   every possible observation.
3. It does not claim the cloak hides anything but the module. The cloak hides the
   *instrument*; the breakpoint mode removes the *mark*. The JS patch is still on
   disk and is still a file-integrity finding if anyone compares it.

The relevant scanner to read is
[`LOOF-sys/Discord-Hooks-Detector`](https://github.com/LOOF-sys/Discord-Hooks-Detector),
and it has its own review in
[`loof-detector-review`](https://github.com/kamiiezf-beep/loof-detector-review) -
the allowlist check is inverted, the `LoadLibrary` prologue check compares a signed
`char`, and the `.text` diff is the one check that works exactly as advertised.
That last one is why the default changed.

## Build

```
cargo build --workspace --release
cargo test  --workspace --release
```

That produces `nukevoice_hook.dll`, `nukevoice-inject.exe`, `nukevoice-doctor.exe`
and `nukevoice-render.exe` in `target\release`.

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
