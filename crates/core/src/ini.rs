//! A small INI reader, written to fail closed.
//!
//! The hook runs inside somebody else's process, so a config file is untrusted
//! input in the most literal sense: a half-parsed value would become a wrong
//! volume or a wrong cap inside a live voice engine. Three rules follow from
//! that, and they are the whole design:
//!
//! 1. **A malformed file is refused whole.** [`Ini::parse`] returns the first
//!    problem with the line number, and the caller applies defaults instead of
//!    whatever it managed to read before the error.
//! 2. **A duplicated key is an error, not a last-wins.** Two lines setting the
//!    same thing means somebody meant one of them and lost track. Guessing which
//!    is how a config silently stops doing what it says.
//! 3. **Typed reads never coerce silently.** `get_bool` accepts `true` / `false`
//!    / `yes` / `no` / `on` / `off` / `1` / `0` case-insensitively and rejects
//!    everything else; `get_u32` rejects signs, spaces and overflow.
//!
//! Syntax accepted: `[section]`, `key = value`, blank lines, and full-line
//! comments starting with `;` or `#`. Values are taken literally after trimming,
//! so a path containing `#` survives. Trailing `; comment` on a value line is
//! *not* stripped, because silently cutting a value in half is worse than
//! rejecting it — `get_bool("true ; because")` fails loudly instead.
//!
//! Section and key lookups are ASCII case-insensitive; values are not.

use std::collections::BTreeMap;

/// Why a file was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IniError {
    /// 1-based line number the problem was found on.
    pub line: usize,
    pub kind: IniErrorKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IniErrorKind {
    /// A line that is neither blank, a comment, a section header, nor `key = value`.
    NotAKeyValue,
    /// `[section` with no closing bracket.
    UnterminatedSection,
    /// The first thing in the file is a key, before any `[section]`.
    KeyBeforeSection,
    /// The same section appears twice.
    DuplicateSection(String),
    /// The same key appears twice in one section.
    DuplicateKey(String),
    /// A key with nothing before the `=`.
    EmptyKey,
}

impl std::fmt::Display for IniError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.kind {
            IniErrorKind::NotAKeyValue => {
                write!(f, "line {}: expected [section] or key = value", self.line)
            }
            IniErrorKind::UnterminatedSection => {
                write!(f, "line {}: [section is missing its closing bracket", self.line)
            }
            IniErrorKind::KeyBeforeSection => {
                write!(f, "line {}: key before any [section]", self.line)
            }
            IniErrorKind::DuplicateSection(name) => {
                write!(f, "line {}: [{name}] appears more than once", self.line)
            }
            IniErrorKind::DuplicateKey(name) => {
                write!(f, "line {}: {name} is set more than once", self.line)
            }
            IniErrorKind::EmptyKey => write!(f, "line {}: key is empty", self.line),
        }
    }
}

impl std::error::Error for IniError {}

/// A parsed file. Sections and keys keep the spelling they were written with, so
/// errors can name them exactly; lookups fold case.
#[derive(Clone, Debug, Default)]
pub struct Ini {
    sections: Vec<Section>,
}

#[derive(Clone, Debug)]
struct Section {
    name: String,
    keys: BTreeMap<String, String>,
}

impl Ini {
    pub fn parse(text: &str) -> Result<Self, IniError> {
        let mut sections: Vec<Section> = Vec::new();
        let mut current: Option<usize> = None;

        for (index, raw) in text.lines().enumerate() {
            let line = index + 1;
            let trimmed = raw.trim();

            if trimmed.is_empty() || trimmed.starts_with(';') || trimmed.starts_with('#') {
                continue;
            }

            if trimmed.starts_with('[') {
                let Some(close) = trimmed.find(']') else {
                    return Err(IniError {
                        line,
                        kind: IniErrorKind::UnterminatedSection,
                    });
                };
                let name = trimmed[1..close].trim().to_string();
                if sections.iter().any(|s| s.name.eq_ignore_ascii_case(&name)) {
                    return Err(IniError {
                        line,
                        kind: IniErrorKind::DuplicateSection(name),
                    });
                }
                sections.push(Section {
                    name,
                    keys: BTreeMap::new(),
                });
                current = Some(sections.len() - 1);
                continue;
            }

            let Some((key, value)) = trimmed.split_once('=') else {
                return Err(IniError {
                    line,
                    kind: IniErrorKind::NotAKeyValue,
                });
            };
            let key = key.trim();
            if key.is_empty() {
                return Err(IniError {
                    line,
                    kind: IniErrorKind::EmptyKey,
                });
            }
            let Some(at) = current else {
                return Err(IniError {
                    line,
                    kind: IniErrorKind::KeyBeforeSection,
                });
            };
            let folded = key.to_ascii_lowercase();
            if sections[at].keys.contains_key(&folded) {
                return Err(IniError {
                    line,
                    kind: IniErrorKind::DuplicateKey(key.to_string()),
                });
            }
            sections[at]
                .keys
                .insert(folded, value.trim().to_string());
        }

        Ok(Self { sections })
    }

    /// The raw value, if the section and key both exist.
    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.sections
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(section))
            .and_then(|s| s.keys.get(&key.to_ascii_lowercase()))
            .map(String::as_str)
    }

    /// Every key in a section, in insertion-independent (alphabetical) order.
    /// Used by the caller to warn about keys it does not recognise.
    pub fn keys(&self, section: &str) -> Vec<&str> {
        self.sections
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(section))
            .map(|s| s.keys.keys().map(String::as_str).collect())
            .unwrap_or_default()
    }

    pub fn has_section(&self, section: &str) -> bool {
        self.sections
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(section))
    }

    pub fn sections(&self) -> impl Iterator<Item = &str> {
        self.sections.iter().map(|s| s.name.as_str())
    }

    /// `true` / `false` / `yes` / `no` / `on` / `off` / `1` / `0`, case
    /// insensitive. Anything else is `None`, including `true-ish`.
    pub fn get_bool(&self, section: &str, key: &str) -> Result<Option<bool>, String> {
        let Some(raw) = self.get(section, key) else {
            return Ok(None);
        };
        let lowered = raw.to_ascii_lowercase();
        match lowered.as_str() {
            "true" | "yes" | "on" | "1" => Ok(Some(true)),
            "false" | "no" | "off" | "0" => Ok(Some(false)),
            _ => Err(format!(
                "[{section}] {key} = {raw:?} is not a boolean (true/false/yes/no/on/off/1/0)"
            )),
        }
    }

    /// An unsigned integer, no sign, no whitespace inside, no overflow.
    ///
    /// `u32::from_str` accepts a leading `+`, which is a sign written by someone
    /// who probably meant something; the leading character is checked here rather
    /// than trusting the parser's leniency.
    pub fn get_u32(&self, section: &str, key: &str) -> Result<Option<u32>, String> {
        let Some(raw) = self.get(section, key) else {
            return Ok(None);
        };
        if raw.starts_with(['+', '-', ' ']) || raw.is_empty() {
            return Err(format!(
                "[{section}] {key} = {raw:?} is not a non-negative integer"
            ));
        }
        raw.parse::<u32>().map(Some).map_err(|_| {
            format!("[{section}] {key} = {raw:?} is not a non-negative integer")
        })
    }

    /// A finite float. `1e5` is accepted because `f32` accepts it; `inf` and
    /// `nan` are not, because they would reach a gain stage.
    pub fn get_f32(&self, section: &str, key: &str) -> Result<Option<f32>, String> {
        let Some(raw) = self.get(section, key) else {
            return Ok(None);
        };
        match raw.parse::<f32>() {
            Ok(value) if value.is_finite() => Ok(Some(value)),
            _ => Err(format!(
                "[{section}] {key} = {raw:?} is not a finite number"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
; nukevoice
[voice]
disable_agc = true
sample_rate_cap = 48000

[Hooks]
Module_Wait_Ms = 600000
";

    #[test]
    fn reads_what_it_wrote() {
        let ini = Ini::parse(SAMPLE).unwrap();
        assert_eq!(ini.get("voice", "disable_agc"), Some("true"));
        assert_eq!(ini.get_u32("voice", "sample_rate_cap").unwrap(), Some(48_000));
        assert_eq!(ini.get_u32("hooks", "module_wait_ms").unwrap(), Some(600_000));
        assert!(ini.has_section("VOICE"));
        assert!(!ini.has_section("missing"));
    }

    #[test]
    fn lookups_fold_case_but_values_do_not() {
        let ini = Ini::parse("[A]\nKey = Yes\n").unwrap();
        assert_eq!(ini.get("a", "KEY"), Some("Yes"));
        assert_eq!(ini.get_bool("a", "key").unwrap(), Some(true));
    }

    #[test]
    fn a_bad_line_is_refused_with_its_number() {
        let err = Ini::parse("[x]\nthis is not a pair\n").unwrap_err();
        assert_eq!(err.line, 2);
        assert_eq!(err.kind, IniErrorKind::NotAKeyValue);
    }

    #[test]
    fn keys_before_a_section_are_refused() {
        let err = Ini::parse("key = 1\n[x]\n").unwrap_err();
        assert_eq!(err.kind, IniErrorKind::KeyBeforeSection);
    }

    #[test]
    fn a_duplicated_key_is_refused() {
        let err = Ini::parse("[x]\nk = 1\nk = 2\n").unwrap_err();
        assert_eq!(err.kind, IniErrorKind::DuplicateKey("k".into()));
    }

    #[test]
    fn a_duplicated_section_is_refused() {
        let err = Ini::parse("[x]\n[x]\n").unwrap_err();
        assert_eq!(err.kind, IniErrorKind::DuplicateSection("x".into()));
    }

    #[test]
    fn an_unterminated_section_is_refused() {
        let err = Ini::parse("[voice\n").unwrap_err();
        assert_eq!(err.kind, IniErrorKind::UnterminatedSection);
    }

    #[test]
    fn values_keep_everything_after_the_first_equals() {
        let ini = Ini::parse("[x]\npath = C:\\a=b\\c\n").unwrap();
        assert_eq!(ini.get("x", "path"), Some("C:\\a=b\\c"));
    }

    #[test]
    fn a_trailing_comment_is_part_of_the_value_and_fails_typed_reads() {
        // Silently cutting "true ; because" down to "true" would mean a config
        // does something other than what is written in it.
        let ini = Ini::parse("[x]\nk = true ; because\n").unwrap();
        assert!(ini.get_bool("x", "k").is_err());
    }

    #[test]
    fn booleans_are_the_documented_set() {
        let ini = Ini::parse(
            "[b]\na = ON\nb = No\nc = 1\nd = 0\ne = TRUE\nf = maybe\n",
        )
        .unwrap();
        assert_eq!(ini.get_bool("b", "a").unwrap(), Some(true));
        assert_eq!(ini.get_bool("b", "b").unwrap(), Some(false));
        assert_eq!(ini.get_bool("b", "c").unwrap(), Some(true));
        assert_eq!(ini.get_bool("b", "d").unwrap(), Some(false));
        assert_eq!(ini.get_bool("b", "e").unwrap(), Some(true));
        assert!(ini.get_bool("b", "f").is_err());
        assert_eq!(ini.get_bool("b", "missing").unwrap(), None);
    }

    #[test]
    fn numbers_refuse_signs_and_overflow() {
        let ini = Ini::parse("[n]\nneg = -1\nplus = +1\nbig = 4294967296\nok = 48000\n").unwrap();
        assert!(ini.get_u32("n", "neg").is_err());
        assert!(ini.get_u32("n", "plus").is_err());
        assert!(ini.get_u32("n", "big").is_err());
        assert_eq!(ini.get_u32("n", "ok").unwrap(), Some(48_000));
    }

    #[test]
    fn floats_refuse_infinity_and_nan() {
        let ini = Ini::parse("[f]\ninf = inf\nnan = NaN\nok = -17.5\n").unwrap();
        assert!(ini.get_f32("f", "inf").is_err());
        assert!(ini.get_f32("f", "nan").is_err());
        assert_eq!(ini.get_f32("f", "ok").unwrap(), Some(-17.5));
    }

    #[test]
    fn keys_lists_what_is_there() {
        let ini = Ini::parse("[x]\nb = 1\na = 2\n").unwrap();
        assert_eq!(ini.keys("x"), vec!["a", "b"]);
        assert!(ini.keys("nope").is_empty());
    }

    #[test]
    fn crlf_and_blank_lines_are_fine() {
        let ini = Ini::parse("[x]\r\n\r\nk = v\r\n").unwrap();
        assert_eq!(ini.get("x", "k"), Some("v"));
    }

    #[test]
    fn an_empty_file_is_a_valid_empty_config() {
        let ini = Ini::parse("").unwrap();
        assert!(ini.get("x", "k").is_none());
        assert!(ini.get_bool("x", "k").unwrap().is_none());
    }
}
