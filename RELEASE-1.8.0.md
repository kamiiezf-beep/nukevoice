# nukevoice v1.8.0

The encoder hook now leaves the module byte-identical to the file on disk.

## The change

`hook_mode` in `[hooks]` selects how the encoder detour is expressed:

| mode | mechanism | `.text` diff |
|---|---|---|
| `breakpoint` (default) | `DR0` + `EXCEPTION_SINGLE_STEP` vectored handler | **0 bytes** |
| `inline` | 14-byte `FF 25 00000000 <abs64>` jump | 14 bytes |

Aliases: `patch` / `jmp` → inline, `hwbp` / `dr0` / `hardware` → breakpoint. An
unknown value refuses the config and names both valid modes.

`inline` is not removed. It is the simplest thing that can work and the fallback
if a future client build breaks the breakpoint path.

## What was verified on a live renderer

```
encoder armed (breakpoint): libopus opus_encode at 0x7FFFCC8D6F30
  (rva 0xAC6F30, 732 bytes); image untouched - hardware breakpoint:
  dr0=0x7FFFCC8D6F30 intercepts=0 threads=225
```

Four interceptions followed, across four separate encoder objects, each requiring
a fresh redirect after a re-arm. The renderer stayed alive throughout. Turbo still
applied (`fields 5000/510000 -> requested max`).

Then the image itself:

```
section .text: rva 0x1000 size 0xDE72D9 raw 0x400
file   : 55 41 57 41 56 41 55 41 54 56 57 53 48 83 EC 18 ...
memory : 55 41 57 41 56 41 55 41 54 56 57 53 48 83 EC 18 ...
diff   : 0 byte(s) different in the first 64 bytes
inline detour would have changed 14 of the first 14 bytes
```

That is `tools/verify-text-image.ps1` in the companion repo, run against the live
process while the hook was installed.

## The mechanism, briefly

- The handler checks `EXCEPTION_SINGLE_STEP`, then `DR6.B0`, then
  `RIP == target`. Anything else returns `EXCEPTION_CONTINUE_SEARCH`, so the
  handler cannot interfere with unrelated exceptions.
- It clears `DR6`, clears `DR7.L0`, and rewrites `RIP` to the replacement.
- The replacement calls the real function directly — nothing was overwritten, so
  there is no trampoline.
- Before returning it re-arms via `SetThreadContext(GetCurrentThread())`. A return
  path that skips this silently loses the hook on that thread; `panic = "abort"`
  means no unwinding can save it, which is why the wrapper and the body are split.
- A sweeper arms new threads every 500 ms for the first minute, then every 5 s.
  Threads already pointing at the target are skipped so the loop does not fight
  the handler mid-interception.

## Two constants worth knowing

1. `CONTEXT_DEBUG_REGISTERS` **must** be `0x00100013`. The `0x10` bit is what
   makes `SetThreadContext` apply `DR0`..`DR7`. Without it the call succeeds and
   silently drops them.
2. The x64 `CONTEXT` record must be 16-byte aligned. A marshalled struct is not
   guaranteed to be, and when it is not `GetThreadContext` fails with a last-error
   of `2` that points nowhere near the cause.

## Panel

The Status tab's encoder row now reads `libopus opus_encode via breakpoint @ rva
0x...`, so the active mode is visible without opening the log.

## Tests

166 pass, zero warnings. The hardware-breakpoint module carries 7 of them,
including an end-to-end redirect: a second thread is armed, calls a real function,
and the replacement returns the original's value with the intercept counted.

## Everything else

Unchanged from 1.7.1: rails, DSP chain, codec spoof, turbo, stealth speaking,
cloak, panel.
