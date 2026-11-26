//! User-chosen profile defaults (`profile_defaults.ini`).
//!
//! profiles.xml marks each setting's default with `default="1"`. Changing
//! defaults by editing that file would mean modifying Any Video Converter's
//! data, and the change would be lost whenever the portable package is rebuilt.
//! Instead, a small INI file lists replacement defaults, which are applied right
//! after profiles.xml is parsed:
//!
//! ```ini
//! [mp3_audio]
//! audio.bitrate = 256
//! audio.samplerate = 48000
//! ```
//!
//! Where the file comes from:
//! 1. `<program folder>\data\profile_defaults.ini`, if present (editable without rebuilding);
//! 2. otherwise the copy of `config/profile_defaults.ini` built into the program.
//!
//! The changes only move the "default" marker (`Param::default_index`), so the
//! profile's other choices stay available and quality presets and user
//! overrides still apply on top, as before.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::profile::ProfileDb;
use crate::settings::validate_override;

/// The defaults built into the program (from `config/profile_defaults.ini` at compile time).
pub const BUILTIN: &str = include_str!("../config/profile_defaults.ini");

/// File name looked for in the program's `data` folder.
pub const FILE_NAME: &str = "profile_defaults.ini";

/// One `setting = value` line inside a `[profile]` section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultChange {
    pub profile: String,
    pub setting: String,
    pub value: String,
    /// 1-based line number, for error messages.
    pub line: usize,
}

/// Where the active defaults came from.
#[derive(Debug, Clone)]
pub enum DefaultsSource {
    /// `data\profile_defaults.ini` next to the program.
    File(PathBuf),
    /// The copy built into the executable.
    Builtin,
}

impl std::fmt::Display for DefaultsSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DefaultsSource::File(p) => write!(f, "{}", p.display()),
            DefaultsSource::Builtin => f.write_str("built-in (config/profile_defaults.ini)"),
        }
    }
}

/// Parse the INI text. `#` and `;` start comments; blank lines are ignored.
pub fn parse(text: &str) -> Result<Vec<DefaultChange>> {
    let mut changes = Vec::new();
    let mut profile: Option<String> = None;
    for (i, raw) in text.lines().enumerate() {
        let line_no = i + 1;
        let line = raw.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            profile = Some(name.trim().to_string());
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            bail!("line {line_no}: expected `setting = value` or `[profile]`, got '{line}'");
        };
        let Some(profile) = &profile else {
            bail!("line {line_no}: '{line}' is not inside a [profile] section");
        };
        changes.push(DefaultChange {
            profile: profile.clone(),
            setting: key.trim().to_string(),
            value: value.trim().to_string(),
            line: line_no,
        });
    }
    Ok(changes)
}

/// Apply the changes to the parsed catalog. Problems (unknown profile or
/// setting, value not allowed) skip that line and are returned as warnings,
/// so one typo does not stop the program from starting.
pub fn apply(db: &mut ProfileDb, changes: &[DefaultChange]) -> Vec<String> {
    let mut warnings = Vec::new();
    for c in changes {
        let Some(profile) = db
            .profiles
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(&c.profile))
        else {
            warnings.push(format!("line {}: unknown profile [{}]", c.line, c.profile));
            continue;
        };
        let Some(param) = profile.find_param(&c.setting).cloned() else {
            warnings.push(format!(
                "line {}: profile '{}' has no setting '{}'",
                c.line, profile.name, c.setting
            ));
            continue;
        };
        // Same rules as a user override (read-only, list, editable characters).
        if let Err(e) = validate_override(&param, &c.value) {
            warnings.push(format!("line {}: {}: {e:#}", c.line, profile.name));
            continue;
        }
        let target = profile
            .params
            .iter_mut()
            .find(|p| p.section == param.section && p.key == param.key)
            .expect("found above");
        match target
            .values
            .iter()
            .position(|v| v.eq_ignore_ascii_case(&c.value))
        {
            Some(index) => target.default_index = index,
            None => {
                // An allowed free-typed value (editable setting): add it to the choices.
                target.values.push(c.value.clone());
                target.default_index = target.values.len() - 1;
            }
        }
    }
    warnings
}

/// Load profiles.xml and apply the active defaults file.
///
/// `program_data_dir` is the program's `data` folder (portable layout), checked for
/// [`FILE_NAME`]. Returns the catalog, where the defaults came from, and any warnings.
pub fn load_catalog(
    profiles_xml: &Path,
    program_data_dir: Option<&Path>,
) -> Result<(ProfileDb, DefaultsSource, Vec<String>)> {
    let mut db = ProfileDb::load(profiles_xml)?;
    let file = program_data_dir
        .map(|d| d.join(FILE_NAME))
        .filter(|p| p.is_file());
    let (text, source) = match file {
        Some(path) => (
            std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?,
            DefaultsSource::File(path),
        ),
        None => (BUILTIN.to_string(), DefaultsSource::Builtin),
    };
    let changes = parse(&text).with_context(|| format!("in profile defaults ({source})"))?;
    let warnings = apply(&mut db, &changes)
        .into_iter()
        .map(|w| format!("profile defaults ({source}), {w}"))
        .collect();
    Ok((db, source, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Section;
    use crate::profile::tests::SAMPLE;

    #[test]
    fn builtin_file_parses() {
        let changes = parse(BUILTIN).unwrap();
        assert!(
            changes.iter().any(|c| c.profile == "mp3_audio"
                && c.setting == "audio.bitrate"
                && c.value == "256")
        );
        assert!(changes.iter().any(|c| c.profile == "mp3_audio"
            && c.setting == "audio.samplerate"
            && c.value == "48000"));
    }

    #[test]
    fn applies_and_reports_problems() {
        let mut db = ProfileDb::parse(SAMPLE).unwrap();
        let text = "# comment\n[iphonexr]\nAudio Bitrate = 64\nvideo.bitrate = 1234\nvideo.size = 1x1\nnope = 1\n[missing]\naudio.bitrate = 1\n";
        let warnings = apply(&mut db, &parse(text).unwrap());
        let p = db.profile("iphonexr").unwrap();
        assert_eq!(
            p.param(Section::Audio, "bitrate").unwrap().default_value(),
            "64"
        );
        // editable setting: a new allowed value is added and becomes the default
        assert_eq!(
            p.param(Section::Video, "bitrate").unwrap().default_value(),
            "1234"
        );
        // not editable and not in the list: unchanged, warned
        assert_eq!(
            p.param(Section::Video, "size").unwrap().default_value(),
            "1792x828"
        );
        assert_eq!(warnings.len(), 3, "{warnings:?}");
    }

    #[test]
    fn rejects_lines_outside_sections() {
        assert!(parse("audio.bitrate = 1").is_err());
        assert!(parse("[x]\njust text").is_err());
    }
}
