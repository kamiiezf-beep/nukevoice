# nukevoice v1.9.0

You can now record exactly what your encoder is about to encode, and listen to it.

## Why this exists

Every "does my voice sound right" question so far was answered by trusting the DSP
chain's own arithmetic. That is a claim, not evidence. `Ctrl+Shift+R` now captures
the PCM buffer one instruction before `opus_encode`, which is the only point where
the answer is unambiguous: post-DSP, pre-encode, at the encoder's own rate and
channel count. With the chain bypassed, the same file is the untouched microphone
frame, so one key is both the recording and the A/B.

```
%LOCALAPPDATA%\nukevoice\recordings\nukevoice-20261204-183012.wav
```

16-bit PCM, 48 kHz, channels as the encoder is being handed them. The RIFF sizes
are patched on stop, so the file is playable while it is still being written and
complete if the renderer is killed mid-recording.

## Why the tap is here and not at `StartRecordingRawSamples`

That export takes an MSVC `std::function` - 64 bytes of implementation-defined
layout that Discord calls later. Building one from Rust is a guess, and a wrong
guess inside a live voice engine drops somebody's call. The PCM buffer the encoder
is about to read has no ABI in question at all. `blob` still reports what Discord
passes to the raw tap; it is not used to carry audio.

## The audio thread never touches the disk

- Idle: `push` is one relaxed atomic load. Nothing else happens.
- Armed: `try_lock` a fixed-capacity ring, copy, return. A contended lock costs one
  frame and increments the dropped count. It never blocks the audio thread.
- A writer thread drains the ring every 20 ms, owns all allocation and all I/O, and
  patches the header on stop.

The ring refuses a chunk whole rather than truncating it. A partial frame would
shear the channel interleave for the rest of the file, and a recording that is
subtly wrong is worse than one with a visible gap.

Ceilings: 2 s of ring, 30 minutes per file (~345 MB at 48 kHz stereo), and a write
error stops the capture instead of spinning.

## Panel

- Status grows a `recording` row: elapsed seconds, the file name, dropped count.
- The encoder row no longer clips. It reads `libopus via breakpoint @ 0x...` - the
  short library name carries the identification and the log and Copy report carry
  the full symbol. A clipped value was reading as a different answer.
- `Ctrl+Shift+R` is registered on its own id, so losing the panel key never costs
  the record key. If the combination is taken, the log says so once at startup
  instead of failing silently at the press.

## One log line that was lying

The startup summary is printed before the first call into Discord, so its
`instance=0x0` was honest about the moment and useless about the session. It is now
printed again the moment the instance pointer is real, which is the state a support
question is actually about.

## Tests

169 pass, zero warnings. The recorder carries its own: ring arithmetic including
the whole-chunk refusal at the boundary, the silent path when disarmed, header
patching, and the dropped-frame counter under a contended lock.

## Everything else

Unchanged from 1.8.0: rails, DSP chain, codec spoof, turbo, stealth speaking,
cloak, hardware-breakpoint encoder hook.

## Still open, stated plainly

Live `encoder: N frames` under a real voice call is proven only as far as a
renderer with four encoder objects - no human has spoken into a recorded call on
this box yet. The native `install_speaking_hooks` never matches live Stable; the JS
wrapper patch is the working path. `raw_tap_blob` stays 0 bytes by design.
