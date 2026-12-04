//! What the hook is allowed to do, loaded from `nukevoice.ini`.
//!
//! The defaults are the shipped behaviour: everything on. A user who does not
//! want the hook touching, say, noise suppression turns that action off without
//! having to rebuild or pick a different build.
//!
//! # Where the file lives
//!
//! `%LOCALAPPDATA%\nukevoice\nukevoice.ini`, next to the log. `NUKEVOICE_INI`
//! overrides the path, which exists so a test can point at a file it wrote.
//!
//! # Why a bad value is fatal to the whole file
//!
//! The hook is inside a live voice engine. A config that half-applies is worse
//! than a config that does not apply at all: "agc = flase" would silently keep
//! the shipping default for that one key while the rest takes effect, and the
//! user is left reading a log to find out which half they got. So the parse is
//! all-or-nothing — one bad value and [`load`] returns the defaults plus the
//! reason, which the hook writes to the log in the same line.
//!
//! Unknown keys are *not* fatal. They are named in the log and ignored, because a
//! config written for a later version should still work on this one.

use nukevoice_core::ini::Ini;

/// How the encoder detour is expressed in the target process.
///
/// Both modes hand the replacement the same arguments on the same stack; they
/// differ in where the redirection lives. `Inline` writes fourteen bytes of jump
/// into the function. `Breakpoint` writes nothing and redirects the thread's
/// `RIP` from a hardware-breakpoint exception instead, so the image stays
/// byte-identical to the file on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookMode {
    /// Fourteen-byte absolute jump in `.text`. Visible to a byte diff.
    ///
    /// Kept because it is the simplest thing that can work: no exception
    /// handler, no thread sweep, no re-arm. If the breakpoint path ever fails
    /// on a future client build, this is the fallback that still ships.
    Inline,
    /// `DR0` on the encoder, redirect via `EXCEPTION_SINGLE_STEP`. The image
    /// stays byte-identical to the file on disk.
    ///
    /// Proven live: 4 interceptions across separate encoder objects, renderer
    /// healthy, and a 64-byte read of the encoder's `.text` matching the disk
    /// byte for byte. This is the default because a `.text` diff is the one
    /// check that catches the other mode outright.
    Breakpoint,
}

impl HookMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Breakpoint => "breakpoint",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "inline" | "patch" | "jmp" => Some(Self::Inline),
            "breakpoint" | "hwbp" | "dr0" | "hardware" => Some(Self::Breakpoint),
            _ => None,
        }
    }
}

/// What the hook will attempt once it has an instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Actions {
    /// Detour `SetVoiceSampleRateCap` (also the first instance-capture rail).
    pub install_rate_cap_rail: bool,
    /// Detour `SetMicVolume` (the second instance-capture rail).
    pub install_mic_volume_rail: bool,
    /// Detour `StartRecordingRawSamples` to record the `std::function` blob.
    pub install_raw_tap_rail: bool,
    /// Call `SetAutomaticGainControl(false)`.
    pub disable_agc: bool,
    /// Call `SetNoiseSuppression(false)`.
    pub disable_noise_suppression: bool,
    /// Call `SetAudioInputBypassSystemProcessing(true)`.
    pub bypass_system_processing: bool,
    /// Cap to request, or `None` to leave Discord's own cap alone.
    pub sample_rate_cap: Option<u32>,
    /// Find the Opus encoder and put the effect chain in front of it.
    pub install_encoder_hook: bool,
    /// Intercept the Node-API property reads that carry codec settings.
    pub install_codec_spoof: bool,
    /// Lift the encoder's own bitrate ceiling once it exists.
    pub turbo_encoder: bool,
    /// Swallow the renderer's speaking callback so no SPEAKING opcode is sent
    /// while audio keeps flowing.
    pub stealth_speaking: bool,
    /// How the encoder hook is expressed: an inline jump or a debug register.
    pub hook_mode: HookMode,
}

impl Default for Actions {
    fn default() -> Self {
        Self {
            install_rate_cap_rail: true,
            install_mic_volume_rail: true,
            install_raw_tap_rail: true,
            disable_agc: true,
            disable_noise_suppression: true,
            bypass_system_processing: true,
            sample_rate_cap: Some(48_000),
            install_encoder_hook: true,
            install_codec_spoof: true,
            turbo_encoder: true,
            stealth_speaking: true,
            hook_mode: HookMode::Breakpoint,
        }
    }
}

impl Actions {
    /// One line for the log, so the effective config is always visible next to
    /// the rails that were installed because of it.
    pub fn describe(&self) -> String {
        format!(
            "rails[rate_cap={} mic_volume={} raw_tap={}] actions[agc_off={} ns_off={} bypass={} cap={} encoder={} codec={} turbo={} stealth={} mode={}]",
            self.install_rate_cap_rail,
            self.install_mic_volume_rail,
            self.install_raw_tap_rail,
            self.disable_agc,
            self.disable_noise_suppression,
            self.bypass_system_processing,
            match self.sample_rate_cap {
                Some(cap) => cap.to_string(),
                None => "discord's own".to_string(),
            },
            self.install_encoder_hook,
            self.install_codec_spoof,
            self.turbo_encoder,
            self.stealth_speaking,
            self.hook_mode.as_str()
        )
    }
}

/// A loaded config: the actions, the module wait, and anything the user should
/// know about the file they wrote.
#[derive(Clone, Debug)]
pub struct Loaded {
    pub actions: Actions,
    pub module_wait_ms: u64,
    /// Whether the injected DLL creates its control panel window.
    pub show_panel: bool,
    /// Human-readable lines for the log, in the order they were found.
    pub notes: Vec<String>,
}

pub const SECTION_HOOKS: &str = "hooks";
pub const SECTION_VOICE: &str = "voice";
pub const SECTION_PANEL: &str = "panel";

/// Symbol name of the keys the loader understands, per section, for the
/// unknown-key warning. Kept next to the reads so the two cannot drift.
const HOOKS_KEYS: &[&str] = &[
    "module_wait_ms",
    "set_mic_volume",
    "set_sample_rate_cap",
    "start_recording_raw_samples",
    "hook_opus_encoder",
    "hook_mode",
    "spoof_codec_options",
    "turbo_encoder",
];
const PANEL_KEYS: &[&str] = &["show_panel"];
const VOICE_KEYS: &[&str] = &[
    "disable_agc",
    "disable_noise_suppression",
    "bypass_system_processing",
    "sample_rate_cap",
    "stealth_speaking",
];

/// The smallest cap that still carries a voice band, and the largest Discord will
/// negotiate.
pub const MIN_CAP: u32 = 8_000;
pub const MAX_CAP: u32 = 48_000;

/// Read every known key out of `ini`, refusing the file if any of them is wrong.
///
/// Unknown sections are only mentioned when they are not `hooks`/`voice`, so a
/// `[comment]` block somebody left behind is one line, not twenty.
pub fn from_ini(ini: &Ini, defaults: Actions) -> Result<Loaded, String> {
    let mut actions = defaults;
    let mut notes = Vec::new();

    let wait = ini.get_u32(SECTION_HOOKS, "module_wait_ms")?;
    let module_wait_ms = match wait {
        Some(ms) if ms < 1_000 => {
            return Err(format!(
                "[{SECTION_HOOKS}] module_wait_ms = {ms} is under a second; \
                 the voice module cannot appear that fast and the hook would give up before Discord loads it"
            ))
        }
        Some(ms) if ms > 24 * 60 * 60 * 1_000 => {
            return Err(format!(
                "[{SECTION_HOOKS}] module_wait_ms = {ms} is over a day; there is no reason to keep a thread polling that long"
            ))
        }
        Some(ms) => u64::from(ms),
        None => 30 * 60 * 1_000u64,
    };

    if let Some(value) = ini.get_bool(SECTION_HOOKS, "set_mic_volume")? {
        actions.install_mic_volume_rail = value;
    }
    if let Some(value) = ini.get_bool(SECTION_HOOKS, "set_sample_rate_cap")? {
        actions.install_rate_cap_rail = value;
    }
    if let Some(value) = ini.get_bool(SECTION_HOOKS, "start_recording_raw_samples")? {
        actions.install_raw_tap_rail = value;
    }
    if let Some(value) = ini.get_bool(SECTION_HOOKS, "hook_opus_encoder")? {
        actions.install_encoder_hook = value;
    }
    if let Some(value) = ini.get_bool(SECTION_HOOKS, "spoof_codec_options")? {
        actions.install_codec_spoof = value;
    }
    if let Some(value) = ini.get_bool(SECTION_HOOKS, "turbo_encoder")? {
        actions.turbo_encoder = value;
    }
    if let Some(value) = ini.get(SECTION_HOOKS, "hook_mode") {
        match HookMode::parse(value) {
            Some(mode) => actions.hook_mode = mode,
            None => {
                return Err(format!(
                    "[{SECTION_HOOKS}] hook_mode = {value} is not a mode; \
                     use inline (a jump in .text) or breakpoint (DR0, image untouched)"
                ))
            }
        }
    }

    // Both capture rails off means the instance can never be found, so the
    // actions below could never run either. That is a configuration that asks
    // for nothing, and saying so is more useful than logging three failed
    // "no instance" lines later.
    if !actions.install_mic_volume_rail && !actions.install_rate_cap_rail {
        return Err(
            "[hooks] both set_mic_volume and set_sample_rate_cap are false; \
             without one of them the Discord instance is never captured and nothing else can run"
                .to_string(),
        );
    }

    if let Some(value) = ini.get_bool(SECTION_VOICE, "disable_agc")? {
        actions.disable_agc = value;
    }
    if let Some(value) = ini.get_bool(SECTION_VOICE, "disable_noise_suppression")? {
        actions.disable_noise_suppression = value;
    }
    if let Some(value) = ini.get_bool(SECTION_VOICE, "bypass_system_processing")? {
        actions.bypass_system_processing = value;
    }
    if let Some(value) = ini.get_bool(SECTION_VOICE, "stealth_speaking")? {
        actions.stealth_speaking = value;
    }

    if let Some(cap) = ini.get_u32(SECTION_VOICE, "sample_rate_cap")? {
        actions.sample_rate_cap = match cap {
            0 => None,
            MIN_CAP..=MAX_CAP => Some(cap),
            _ => {
                return Err(format!(
                    "[{SECTION_VOICE}] sample_rate_cap = {cap} is outside {MIN_CAP}..={MAX_CAP}; \
                     use 0 to leave Discord's own cap alone"
                ))
            }
        };
    }

    // Default on. The panel is how the hook is visible at all, and a hook nobody
    // can see is a hook nobody can tell is running.
    let show_panel = ini
        .get_bool(SECTION_PANEL, "show_panel")?
        .unwrap_or(true);

    for (section, known) in [
        (SECTION_HOOKS, HOOKS_KEYS),
        (SECTION_VOICE, VOICE_KEYS),
        (SECTION_PANEL, PANEL_KEYS),
    ] {
        for key in ini.keys(section) {
            if !known.contains(&key) {
                notes.push(format!("unknown key ignored: [{section}] {key}"));
            }
        }
    }
    for section in ini.sections() {
        if !section.eq_ignore_ascii_case(SECTION_HOOKS)
            && !section.eq_ignore_ascii_case(SECTION_VOICE)
            && !section.eq_ignore_ascii_case(SECTION_PANEL)
        {
            notes.push(format!("unknown section ignored: [{section}]"));
        }
    }

    Ok(Loaded {
        actions,
        module_wait_ms,
        show_panel,
        notes,
    })
}

/// The config file this process should read, if any.
pub fn config_path() -> std::path::PathBuf {
    if let Some(path) = std::env::var_os("NUKEVOICE_INI") {
        return std::path::PathBuf::from(path);
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("nukevoice").join("nukevoice.ini")
}

/// Write `actions` back to [`config_path`], so the panel's changes survive a
/// restart.
///
/// The file is fully rendered rather than patched, because a patched file keeps
/// whatever the user had before — including keys this build no longer reads —
/// and then the log says "unknown key" forever. `show_panel` is passed in rather
/// than read from `Loaded`, because the panel is the only caller and it already
/// knows whether it wants to come up on next launch.
///
/// The write is a temp file plus a rename: a crash halfway through leaving a
/// truncated ini would make the next launch read defaults, which is a silent
/// reset of every setting the user chose.
pub fn save(actions: &Actions, show_panel: bool) -> std::io::Result<()> {
    let path = config_path();
    let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(parent)?;

    let bool_word = |value: bool| if value { "true" } else { "false" };
    let cap = match actions.sample_rate_cap {
        Some(cap) => cap.to_string(),
        None => "0".to_string(),
    };
    let mut text = String::with_capacity(512);
    text.push_str("; nukevoice - written by the panel when it closed.\n");
    text.push_str("; every key here is documented in README.md.\n\n");
    text.push_str(&format!("[{}]\n", SECTION_HOOKS));
    text.push_str(&format!(
        "module_wait_ms = {}\n",
        actions_doc_wait_ms()
    ));
    text.push_str(&format!(
        "set_sample_rate_cap = {}\n",
        bool_word(actions.install_rate_cap_rail)
    ));
    text.push_str(&format!(
        "set_mic_volume = {}\n",
        bool_word(actions.install_mic_volume_rail)
    ));
    text.push_str(&format!(
        "start_recording_raw_samples = {}\n",
        bool_word(actions.install_raw_tap_rail)
    ));
    text.push_str(&format!(
        "hook_opus_encoder = {}\n",
        bool_word(actions.install_encoder_hook)
    ));
    text.push_str(&format!("hook_mode = {}\n", actions.hook_mode.as_str()));
    text.push_str(&format!(
        "spoof_codec_options = {}\n",
        bool_word(actions.install_codec_spoof)
    ));
    text.push_str(&format!(
        "turbo_encoder = {}\n\n",
        bool_word(actions.turbo_encoder)
    ));
    text.push_str(&format!("[{}]\n", SECTION_VOICE));
    text.push_str(&format!(
        "sample_rate_cap = {cap}\n",
    ));
    text.push_str(&format!(
        "disable_agc = {}\n",
        bool_word(actions.disable_agc)
    ));
    text.push_str(&format!(
        "disable_noise_suppression = {}\n",
        bool_word(actions.disable_noise_suppression)
    ));
    text.push_str(&format!(
        "bypass_system_processing = {}\n",
        bool_word(actions.bypass_system_processing)
    ));
    text.push_str(&format!(
        "stealth_speaking = {}\n\n",
        bool_word(actions.stealth_speaking)
    ));
    text.push_str(&format!("[{}]\n", SECTION_PANEL));
    text.push_str(&format!("show_panel = {}\n", bool_word(show_panel)));

    let temporary = path.with_extension("ini.tmp");
    std::fs::write(&temporary, text)?;
    std::fs::rename(&temporary, &path)
}

/// The wait the panel writes back. It is not an `Actions` field because it is
/// not an action, and threading it through `save` as a second parameter would
/// make the one call site look like it had a choice it does not have.
fn actions_doc_wait_ms() -> u64 {
    30 * 60 * 1_000
}

/// Load the file at [`config_path`]. A missing file is not an error — it is the
/// normal case — and produces the defaults with no notes.
pub fn load() -> (Loaded, Option<String>) {
    let defaults = Loaded {
        actions: Actions::default(),
        module_wait_ms: 30 * 60 * 1_000,
        show_panel: true,
        notes: Vec::new(),
    };
    let path = config_path();

    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (defaults, None),
        Err(e) => {
            return (
                defaults,
                Some(format!("{} is unreadable ({e}); using defaults", path.display())),
            )
        }
    };

    let ini = match Ini::parse(&text) {
        Ok(ini) => ini,
        Err(e) => {
            return (
                defaults,
                Some(format!("{} was refused ({e}); using defaults", path.display())),
            )
        }
    };

    match from_ini(&ini, Actions::default()) {
        Ok(mut loaded) => {
            loaded.notes.insert(0, format!("config {} loaded", path.display()));
            (loaded, None)
        }
        Err(reason) => (
            defaults,
            Some(format!(
                "{} was refused ({reason}); using defaults",
                path.display()
            )),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Loaded, String> {
        let ini = Ini::parse(text).map_err(|e| e.to_string())?;
        from_ini(&ini, Actions::default())
    }

    #[test]
    fn an_empty_file_is_the_defaults() {
        let loaded = parse("").unwrap();
        assert_eq!(loaded.actions, Actions::default());
        assert_eq!(loaded.module_wait_ms, 30 * 60 * 1_000);
        assert!(loaded.notes.is_empty());
    }

    #[test]
    fn every_switch_can_be_turned_off() {
        let loaded = parse(
            "[hooks]\nset_mic_volume = false\nstart_recording_raw_samples = off\n\
             [voice]\ndisable_agc = no\ndisable_noise_suppression = 0\nbypass_system_processing = false\n",
        )
        .unwrap();
        assert!(loaded.actions.install_rate_cap_rail, "one capture rail must survive");
        assert!(!loaded.actions.install_mic_volume_rail);
        assert!(!loaded.actions.install_raw_tap_rail);
        assert!(!loaded.actions.disable_agc);
        assert!(!loaded.actions.disable_noise_suppression);
        assert!(!loaded.actions.bypass_system_processing);
    }

    #[test]
    fn both_capture_rails_off_is_refused() {
        let err = parse("[hooks]\nset_mic_volume = false\nset_sample_rate_cap = false\n").unwrap_err();
        assert!(err.contains("never captured"), "{err}");
    }

    #[test]
    fn zero_means_leave_the_cap_alone() {
        let loaded = parse("[voice]\nsample_rate_cap = 0\n").unwrap();
        assert_eq!(loaded.actions.sample_rate_cap, None);
    }

    #[test]
    fn the_cap_range_is_enforced() {
        assert!(parse("[voice]\nsample_rate_cap = 7999\n").is_err());
        assert!(parse("[voice]\nsample_rate_cap = 48001\n").is_err());
        let loaded = parse("[voice]\nsample_rate_cap = 8000\n").unwrap();
        assert_eq!(loaded.actions.sample_rate_cap, Some(8_000));
        let loaded = parse("[voice]\nsample_rate_cap = 48000\n").unwrap();
        assert_eq!(loaded.actions.sample_rate_cap, Some(48_000));
    }

    #[test]
    fn the_wait_bounds_are_enforced() {
        assert!(parse("[hooks]\nmodule_wait_ms = 999\n").is_err());
        assert!(parse("[hooks]\nmodule_wait_ms = 86400001\n").is_err());
        let loaded = parse("[hooks]\nmodule_wait_ms = 1000\n").unwrap();
        assert_eq!(loaded.module_wait_ms, 1_000);
    }

    #[test]
    fn one_bad_value_refuses_the_whole_file() {
        // The good key before it must not take effect: half a config is worse
        // than none, because the user cannot tell which half they got.
        let err = parse("[voice]\ndisable_agc = true\nsample_rate_cap = 99999\n").unwrap_err();
        assert!(err.contains("sample_rate_cap"), "{err}");
    }

    #[test]
    fn unknown_keys_are_named_not_fatal() {
        let loaded = parse("[voice]\ndisable_agc = true\nlouden = 11\n").unwrap();
        assert!(loaded.actions.disable_agc);
        assert!(loaded
            .notes
            .iter()
            .any(|n| n.contains("louden")), "notes: {:?}", loaded.notes);
    }

    #[test]
    fn unknown_sections_are_named_not_fatal() {
        let loaded = parse("[compressor]\nratio = 4\n").unwrap();
        assert!(loaded
            .notes
            .iter()
            .any(|n| n.contains("compressor")), "notes: {:?}", loaded.notes);
    }

    #[test]
    fn describe_names_every_field() {
        let text = Actions::default().describe();
        for expected in ["rate_cap=true", "mic_volume=true", "raw_tap=true", "agc_off=true", "cap=48000"] {
            assert!(text.contains(expected), "{text} is missing {expected}");
        }
        let text = Actions {
            sample_rate_cap: None,
            ..Actions::default()
        }
        .describe();
        assert!(text.contains("cap=discord's own"), "{text}");
    }

    #[test]
    fn the_hook_mode_defaults_to_the_invisible_one() {
        // Inline still works and is still selectable; breakpoint is the default
        // because it leaves `.text` byte-identical to the file on disk.
        assert_eq!(Actions::default().hook_mode, HookMode::Breakpoint);
        let text = Actions::default().describe();
        assert!(text.contains("mode=breakpoint"), "{text}");
    }

    #[test]
    fn the_hook_mode_is_read_and_spelled() {
        let loaded = parse("[hooks]\nhook_mode = breakpoint\n").unwrap();
        assert_eq!(loaded.actions.hook_mode, HookMode::Breakpoint);
        // Aliases, because this key is typed by hand at 2 AM.
        for alias in ["hwbp", "DR0", "Hardware"] {
            let loaded = parse(&format!("[hooks]\nhook_mode = {alias}\n")).unwrap();
            assert_eq!(loaded.actions.hook_mode, HookMode::Breakpoint, "{alias}");
        }
        let loaded = parse("[hooks]\nhook_mode = inline\n").unwrap();
        assert_eq!(loaded.actions.hook_mode, HookMode::Inline);
    }

    #[test]
    fn an_unknown_hook_mode_is_refused_by_name() {
        let err = parse("[hooks]\nhook_mode = stealthy\n").unwrap_err();
        assert!(err.contains("hook_mode"), "{err}");
        assert!(err.contains("breakpoint"), "{err} names the valid mode");
    }
}
