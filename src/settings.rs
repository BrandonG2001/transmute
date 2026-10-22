//! Turning a profile plus user choices into concrete encoder settings.
//!
//! The process has two stages:
//!
//! 1. [`Selection::resolve`] mirrors the GUI's property grid. It starts from
//!    each setting's default, applies an optional "High/Low quality" preset,
//!    applies user overrides (checked against the same rules the GUI enforces:
//!    `readonly`, `editable`, `validchar`, `maxchar`), and finally applies the
//!    profile's `<limits>`.
//! 2. [`EncodeSettings::from_selection`] converts the string values into typed
//!    values (numbers, sizes, enums) that the command-line builder uses.

use std::collections::BTreeMap;

use anyhow::{Result, bail};

use crate::profile::{Param, Profile, QualityLevel, Section};

/// The chosen string value for every setting of one profile.
#[derive(Debug, Clone)]
pub struct Selection {
    values: BTreeMap<(Section, String), String>,
    /// Non-fatal notes, e.g. "Video Size capped to 640x480 by a profile limit".
    pub warnings: Vec<String>,
}

impl Selection {
    /// Resolve the final value of every setting. See the module docs for the order.
    ///
    /// `overrides` are `(setting, value)` pairs. A setting may be written as
    /// `video.bitrate` or as its label, `Video Bitrate`.
    pub fn resolve(
        profile: &Profile,
        quality: Option<QualityLevel>,
        overrides: &[(String, String)],
    ) -> Result<Selection> {
        let mut sel = Selection {
            values: profile
                .params
                .iter()
                .map(|p| ((p.section, p.key.clone()), p.default_value().to_string()))
                .collect(),
            warnings: Vec::new(),
        };

        // Step 2: the quick quality preset (only sets keys the profile defines).
        if let Some(level) = quality {
            match profile.qualities.iter().find(|q| q.level == level) {
                Some(preset) => {
                    for (section, key, value) in &preset.values {
                        if let Some(slot) = sel.values.get_mut(&(*section, key.clone())) {
                            *slot = value.clone();
                        }
                    }
                }
                None => sel.warnings.push(format!(
                    "profile '{}' has no {:?} quality preset; using defaults",
                    profile.name, level
                )),
            }
        }

        // Step 3: user overrides, checked like the GUI's edit box would check them.
        for (name, value) in overrides {
            let Some(param) = profile.find_param(name) else {
                bail!(
                    "profile '{}' has no setting '{}'. Available: {}",
                    profile.name,
                    name,
                    profile
                        .params
                        .iter()
                        .map(Param::qualified_key)
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            };
            validate_override(param, value)?;
            sel.values
                .insert((param.section, param.key.clone()), value.clone());
        }

        // Step 4: dependent caps from <limits>.
        sel.apply_limits(profile);
        Ok(sel)
    }

    /// Current value of a setting, if the profile defines it.
    pub fn get(&self, section: Section, key: &str) -> Option<&str> {
        self.values
            .get(&(section, key.to_string()))
            .map(String::as_str)
    }

    /// Apply `<limit depend="Video Codec" value="mpeg4">` style caps.
    ///
    /// Two kinds of `<max>` values appear in the shipped file:
    /// * `WxH` for sizes: the value is capped when either side is larger;
    /// * a plain number for bitrates: capped numerically.
    ///
    /// RE NOTE: the profile comments explain the purpose ("Select video size,
    /// 720x405 only valid for mpeg4 video codec"). The exact clamping code in
    /// AVCFree.exe was not decompiled, so this clamping is a reasonable
    /// interpretation, not a byte-exact copy.
    fn apply_limits(&mut self, profile: &Profile) {
        for limit in &profile.limits {
            let Some(controller) = profile.param_by_label(&limit.depends_on) else {
                continue;
            };
            let current = self.get(controller.section, &controller.key).unwrap_or("");
            if !current.eq_ignore_ascii_case(&limit.when_value) {
                continue;
            }
            for max in &limit.maxima {
                let key = (max.section, max.key.clone());
                let Some(value) = self.values.get(&key).cloned() else {
                    continue;
                };
                let capped = match (parse_size(&value), parse_size(&max.max)) {
                    (Some((w, h)), Some((mw, mh))) if w > mw || h > mh => Some(max.max.clone()),
                    (Some(_), Some(_)) => None,
                    _ => match (value.parse::<u32>(), max.max.parse::<u32>()) {
                        (Ok(v), Ok(m)) if v > m => Some(max.max.clone()),
                        _ => None,
                    },
                };
                if let Some(new_value) = capped {
                    self.warnings.push(format!(
                        "{}.{} = {} exceeds the limit for {} = {}; capped to {}",
                        max.section, max.key, value, limit.depends_on, limit.when_value, new_value
                    ));
                    self.values.insert(key, new_value);
                }
            }
        }
    }
}

/// Reject overrides the GUI would not allow (same rules as AVC's property grid).
pub fn validate_override(param: &Param, value: &str) -> Result<()> {
    let in_list = param.values.iter().any(|v| v.eq_ignore_ascii_case(value));
    if param.readonly && !in_list {
        bail!(
            "'{}' is read-only in this profile (fixed to {})",
            param.label,
            param.default_value()
        );
    }
    if in_list {
        return Ok(());
    }
    if !param.editable {
        bail!(
            "'{}' does not accept '{}'. Choose one of: {}",
            param.label,
            value,
            param.values.join(", ")
        );
    }
    // Free-typed value: apply the edit box rules.
    if let Some(valid) = &param.valid_chars
        && let Some(bad) = value.chars().find(|c| !valid.contains(*c))
    {
        bail!(
            "'{}' only accepts the characters \"{valid}\" (got '{bad}')",
            param.label
        );
    }
    if let Some(max) = param.max_chars
        && value.chars().count() > max
    {
        bail!("'{}' accepts at most {max} characters", param.label);
    }
    Ok(())
}

/// Parse `"1280x720"` into `(1280, 720)`.
pub fn parse_size(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.trim().split_once(['x', 'X'])?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

/// The placeholder values AVC uses to mean "not set / keep the source value".
/// Returns `None` for those and `Some(value)` for real values.
pub fn meaningful(v: &str) -> Option<&str> {
    let t = v.trim();
    let placeholder = ["", "n/a", "auto", "original", "default"]
        .iter()
        .any(|p| t.eq_ignore_ascii_case(p));
    if placeholder { None } else { Some(t) }
}

// ---------------------------------------------------------------------------
// Typed settings
// ---------------------------------------------------------------------------

/// Display aspect ratio setting ("Video Aspect").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AspectRatio {
    Auto,
    FourThree,
    SixteenNine,
}

/// H.264 profile from the `h264_profile` attribute on the video codec.
///
/// RE NOTE: profiles.xml says "h264 profile supported, 66 : baseline, 77 : main,
/// 100 : high". FUN_1006b6d0 in avctranscode.dll maps a virtual getter result
/// of 0/1/2 to `-profile:v baseline|main|high`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264Profile {
    Baseline,
    Main,
    High,
}

impl H264Profile {
    pub fn from_profile_idc(idc: &str) -> Option<H264Profile> {
        match idc.trim() {
            "66" => Some(H264Profile::Baseline),
            "77" => Some(H264Profile::Main),
            "100" => Some(H264Profile::High),
            _ => None,
        }
    }

    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            H264Profile::Baseline => "baseline",
            H264Profile::Main => "main",
            H264Profile::High => "high",
        }
    }
}

/// Typed video settings.
#[derive(Debug, Clone)]
pub struct VideoSettings {
    /// Codec name exactly as written in profiles.xml (`x264`, `xvid`, `WMV2`, `Original`, ...).
    pub codec: String,
    /// Output frame size. `None` keeps the source size ("Original").
    pub size: Option<(u32, u32)>,
    pub aspect: AspectRatio,
    /// "Constant Quality" (CRF/CQ). `None` when the value is `n/a`.
    pub quality: Option<u32>,
    /// "Video Bitrate" in kbps. `None` when the value is `n/a`.
    pub bitrate_kbps: Option<u32>,
    /// "Video Framerate". `None` when the value is `Auto`; otherwise kept as text (e.g. `29.97`).
    pub framerate: Option<String>,
    /// 1 or 2 ("Encode Pass").
    pub passes: u8,
    pub h264_profile: Option<H264Profile>,
}

/// Typed audio settings.
#[derive(Debug, Clone)]
pub struct AudioSettings {
    /// Codec name exactly as written in profiles.xml (`aac`, `mp3`, `WMA 9.2`, ...).
    pub codec: String,
    pub bitrate_kbps: Option<u32>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    /// "Disable Audio" = Yes.
    pub disabled: bool,
}

/// Typed `<pic>` settings (GIF profile).
#[derive(Debug, Clone)]
pub struct GifSettings {
    /// "Duration(second)". `None` = whole clip.
    pub duration_secs: Option<u32>,
    /// "Screenshot interval(millisecond)". `None` = keep the source frame rate.
    pub interval_ms: Option<u32>,
}

/// Everything the command-line builder needs from the profile.
#[derive(Debug, Clone)]
pub struct EncodeSettings {
    pub video: Option<VideoSettings>,
    pub audio: Option<AudioSettings>,
    pub gif: Option<GifSettings>,
}

impl EncodeSettings {
    /// Convert the resolved strings to typed values.
    pub fn from_selection(profile: &Profile, sel: &Selection) -> EncodeSettings {
        let v = |key: &str| sel.get(Section::Video, key).unwrap_or("");
        let a = |key: &str| sel.get(Section::Audio, key).unwrap_or("");
        let num = |s: &str| meaningful(s).and_then(|s| s.parse::<u32>().ok());

        let video = profile
            .param(Section::Video, "codec")
            .map(|codec_param| VideoSettings {
                codec: v("codec").to_string(),
                size: meaningful(v("size")).and_then(parse_size),
                aspect: match v("aspect") {
                    "4/3" | "4:3" => AspectRatio::FourThree,
                    "16/9" | "16:9" => AspectRatio::SixteenNine,
                    _ => AspectRatio::Auto,
                },
                quality: num(v("constant_quality")),
                bitrate_kbps: num(v("bitrate")),
                framerate: meaningful(v("framerate")).map(str::to_string),
                passes: if v("encode_pass").trim() == "2" { 2 } else { 1 },
                h264_profile: codec_param
                    .extra
                    .get("h264_profile")
                    .and_then(|s| H264Profile::from_profile_idc(s)),
            });

        let audio = profile
            .param(Section::Audio, "codec")
            .map(|_| AudioSettings {
                codec: a("codec").to_string(),
                bitrate_kbps: num(a("bitrate")),
                sample_rate: num(a("samplerate")),
                channels: num(a("channel")),
                disabled: a("disable_stream").eq_ignore_ascii_case("yes"),
            });

        let gif = profile
            .params
            .iter()
            .any(|p| p.section == Section::Pic)
            .then(|| GifSettings {
                duration_secs: num(sel.get(Section::Pic, "duration").unwrap_or("")),
                interval_ms: num(sel.get(Section::Pic, "interval").unwrap_or("")),
            });

        EncodeSettings { video, audio, gif }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::ProfileDb;
    use crate::profile::tests::SAMPLE;

    fn profile() -> Profile {
        ProfileDb::parse(SAMPLE).unwrap().profiles.remove(0)
    }

    #[test]
    fn defaults_are_used() {
        let p = profile();
        let sel = Selection::resolve(&p, None, &[]).unwrap();
        let s = EncodeSettings::from_selection(&p, &sel);
        let v = s.video.unwrap();
        assert_eq!(v.codec, "x264");
        assert_eq!(v.size, Some((1792, 828)));
        assert_eq!(v.quality, Some(22));
        assert_eq!(v.bitrate_kbps, None);
        assert_eq!(v.h264_profile, Some(H264Profile::High));
        assert_eq!(s.audio.unwrap().bitrate_kbps, Some(160));
    }

    #[test]
    fn low_quality_preset_then_limits() {
        let p = profile();
        // The low preset switches to mpeg4, which activates the 640x480 limit.
        let sel = Selection::resolve(&p, Some(QualityLevel::Low), &[]).unwrap();
        assert_eq!(sel.get(Section::Video, "codec"), Some("mpeg4"));
        assert_eq!(sel.get(Section::Video, "size"), Some("640x480"));
        assert!(!sel.warnings.is_empty());
    }

    #[test]
    fn override_rules() {
        let p = profile();
        // editable + valid characters: accepted even though 1234 is not in the list
        assert!(Selection::resolve(&p, None, &[("Video Bitrate".into(), "1234".into())]).is_ok());
        // invalid character
        assert!(Selection::resolve(&p, None, &[("video.bitrate".into(), "12a".into())]).is_err());
        // readonly
        assert!(Selection::resolve(&p, None, &[("audio.codec".into(), "mp3".into())]).is_err());
        // not editable and not in the list
        assert!(Selection::resolve(&p, None, &[("video.size".into(), "100x100".into())]).is_err());
    }
}
