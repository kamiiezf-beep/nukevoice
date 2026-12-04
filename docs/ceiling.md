# The ceiling

Everything below follows from one fact about Discord's voice path, so it is worth
stating before anything else:

> The voice encoder is fed **16-bit signed PCM**. That is a hard limit of
> **±32767** per sample. No modification of any kind — hook, patch, module,
> driver, kernel, prayer — gets a sample past it.

Any claim to the contrary is measuring something else (usually input gain into a
clamp) and calling it headroom. The three classes of modification people ship all
live under the same ceiling, and they differ only in convenience and blast
radius.

## The three classes

**Hooks.** A library that attaches to the live client process and modifies the
voice path while it runs. Pros: no files on disk get modified, the change is live
and can be reverted by unloading, and it can reach things a patch cannot (a
callback, an instance, a running state machine). Cons: it exists only for that
process — close Discord and it is gone, and it must be re-attached on every
launch. It also needs code injection, which means the hook has to earn its
stability: it is running inside somebody else's allocator, in somebody else's
thread.

**Patchers.** A program that edits bytes on disk in the shipped module. Pros: the
edit persists across launches and needs no live process. Cons: `discord_voice.node`
is replaced wholesale on update, so the patch is invalidated every time Discord
updates, and running a patcher against a build it does not recognise is how you
get a client that crashes on join. A patcher is a hardcoded assumption with a UI.

**Modules.** A pre-patched `discord_voice.node` that replaces the shipped file.
Pros: it is just a file swap, so once it is in place it survives restarts and
needs no process for the modification itself — the most convenient of the three
by a wide margin. Cons: exactly the same update problem as a patcher, plus you
are trusting whoever built the binary, because you cannot see what else they
changed.

Convenience ranking, as a user experiences it: **modules > patchers > hooks.**
That is real, and it is why the `x2`/`x10` modules are popular. It is not a
statement about audio quality — that is a separate axis and it is the one this
repo is about.

## What all three do with the budget

All three classes, in practically every implementation available, implement
"louder" as **a constant multiply followed by the implicit clamp**. `x2`
multiplies by 2. `x10` multiplies by 10. The rail does the rest.

This is not a strawman — it is why the modules are named after constants. There
is no target level, no measurement, no feedback, and no notion of a syllable. It
is `sample * k`, and past `32767 / k` the output is a flat line.

Three consequences, each of them measurable and measured in
[measurements.md](measurements.md):

1. **A constant is right for one input level.** A mic peaking at −30 dBFS needs
   roughly 30 dB of lift to sit at the rail. `x10` provides 20 dB of it and stops.
   A mic already peaking at −6 dBFS needs none, and `x10` spends the entire file
   clipped.
2. **Clipping is not loudness.** Once a sample is at 32767, more gain adds
   harmonics, not amplitude. The perceived result is "harsh", not "loud" — this is
   the single most common complaint about boost modules, and it is not a bug in
   their implementation, it is what a constant multiply does.
3. **A constant cannot change a gap.** The distance between a loud syllable and a
   quiet one survives multiplication unchanged. If your room is echoey, or you
   turn away from the mic, or you laugh, the *ratio* stays exactly as bad as it
   was. Multiplying by 10 makes both 20 dB louder and equally uneven.

## The budget, restated

A peak is decided by one sample. Loudness is decided by the whole utterance. The
space between those two numbers is the only room to work in, and it is large:

- A signal with a peak at 0 dBFS can sit anywhere from −40 LUFS to −8 LUFS
  depending on its crest factor.
- Speech has a crest factor typically between 10 and 18 dB. That is 10 to 18 dB
  of quiet-to-loud difference available to redistribute without ever touching the
  rail.

Redistributing it is what a loudness rider plus a limiter does: lift the quiet
parts, catch the transients *before* they arrive so they never need clamping, and
keep the peak under the rail while the average comes up. Same ceiling, different
use of it.

This is also why the interesting comparison is not "how far above 0 dBFS does it
read" — nothing can read above 0 dBFS at 16 bits — but "how loud is the average
at the same peak, and how much of the file is stuck against the rail while
getting there."

## What this means for picky listeners

Discord re-encodes voice with Opus at a low bitrate. Loudness that comes from
genuine amplitude survives that encoding well. Loudness that comes from a clipped
waveform does not: the harmonics a clamp generates are exactly the high-frequency
energy Opus is most willing to throw away, so a clipped signal can end up measurably
*duller* on the far end than the same signal delivered clean. Another reason the
rail figure matters more than the peak figure.
