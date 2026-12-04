//! The decorated names this project resolves in `discord_voice.node`.
//!
//! # Why a table of strings is its own module
//!
//! Every consumer of these names is a *reader*: the hook resolves them at
//! runtime, the exporter in `examples/list_exports` filters by them, and
//! `nukevoice-doctor` checks that they land on real functions. None of those
//! should have to link the detour engine to get a string, and none of them may
//! hold a second copy of it — a name that drifts between the thing that hooks
//! and the thing that checks the hook is the exact failure this project exists
//! to avoid.
//!
//! # Where they come from
//!
//! These are the mangled names as MSVC emitted them for the current build. They
//! are stable in the only sense that matters: Discord cannot rename a member
//! function without breaking their own compile, and the demangled form
//! (`Discord::SetMicVolume(float)`) is what appears in their headers.
//!
//! `SetVoiceChannelCountCap` is listed even though no rail hooks it: it is the
//! third of the voice-setup setters and its absence would mean the module is
//! not the shape this project was written against.

/// Hard cap on the capture sample rate, in Hz. Rail 1.
pub const SAMPLE_RATE_CAP: &[u8] = b"?SetVoiceSampleRateCap@Discord@@QEAAXI@Z\0";

/// Hard cap on the channel count. Not hooked; the voice module is stereo.
pub const CHANNEL_CAP: &[u8] = b"?SetVoiceChannelCountCap@Discord@@QEAAXI@Z\0";

/// The mic gain slider. Rail 2, and the one that fires most often.
pub const MIC_VOLUME: &[u8] = b"?SetMicVolume@Discord@@QEAAXM@Z\0";

/// Discord's automatic gain control. Switched off so it cannot fight the rider.
pub const AGC_OFF: &[u8] = b"?SetAutomaticGainControl@Discord@@QEAAX_N@Z\0";

/// Discord's noise suppression. Switched off so a quiet syllable is not gated.
pub const NOISE_SUPPRESSION: &[u8] = b"?SetNoiseSuppression@Discord@@QEAAX_N@Z\0";

/// The raw capture registration. Rail 3; takes an MSVC `std::function`.
pub const RAW_TAP: &[u8] =
    b"?StartRecordingRawSamples@Discord@@QEAAXV?$function@$$A6AXV?$vector@FV?$allocator@F@std@@@std@@_KH@Z@std@@@Z\0";

/// Discord's own input processing chain. Bypassed so the chain here is the
/// only one touching the samples.
pub const BYPASS_SYSTEM_PROCESSING: &[u8] =
    b"?SetAudioInputBypassSystemProcessing@Discord@@QEAAX_N@Z\0";

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> [(&'static str, &'static [u8]); 7] {
        [
            ("SAMPLE_RATE_CAP", SAMPLE_RATE_CAP),
            ("CHANNEL_CAP", CHANNEL_CAP),
            ("MIC_VOLUME", MIC_VOLUME),
            ("AGC_OFF", AGC_OFF),
            ("NOISE_SUPPRESSION", NOISE_SUPPRESSION),
            ("RAW_TAP", RAW_TAP),
            ("BYPASS_SYSTEM_PROCESSING", BYPASS_SYSTEM_PROCESSING),
        ]
    }

    #[test]
    fn every_name_is_nul_terminated() {
        for (label, bytes) in all() {
            assert_eq!(bytes.last(), Some(&0), "{label} is not a C string");
        }
    }

    #[test]
    fn every_name_carries_the_msvc_decoration() {
        for (label, bytes) in all() {
            let text = std::str::from_utf8(bytes).expect("names are ASCII");
            assert!(text.starts_with('?'), "{label} is not decorated");
            assert!(text.contains("@Discord@@"), "{label} is not a Discord member");
            assert!(text.ends_with("Z\0"), "{label} is not a complete mangled name");
        }
    }

    #[test]
    fn no_two_names_are_the_same() {
        let names = all();
        for (index, (label, bytes)) in names.iter().enumerate() {
            for (other_label, other) in &names[index + 1..] {
                assert_ne!(bytes, other, "{label} and {other_label} are identical");
            }
        }
    }
}
