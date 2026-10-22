//! Data model and parser for AVC's `data\profiles.xml`.
//!
//! The file is the core of AVC. Every entry in the GUI's "Output Profile" list
//! comes from it. The structure (observed directly in the shipped file) is:
//!
//! ```xml
//! <root>
//!   <categories>  <category name="apple" id="1" icon=".." desc="Apple Products"/> ...
//!   <groups>      <group name="iphone" id="0" desc="Apple iPhone" in_category="all, apple"/> ...
//!   <profiles>
//!     <profile name="iphonexr" groups="iphone" target_device=".." file_ext="mp4" desc=".." folder="iPhone XR">
//!       <params>
//!         <video>                       <!-- one child element per GUI setting -->
//!           <codec name="Video Codec" visible="1" h264_profile="100">
//!             <value default="1">x264</value>
//!             <value>mpeg4</value>
//!           </codec>
//!           <size .../> <aspect .../> <constant_quality .../> <bitrate .../> <framerate .../> <encode_pass .../>
//!         </video>
//!         <audio> <codec/> <bitrate/> <samplerate/> <channel/> <disable_stream/> <av_sync/> </audio>
//!         <pic>   <duration/> <interval/> </pic>             <!-- GIF profile only -->
//!         <qualities>                                      <!-- "High quality" / "Low quality" presets -->
//!           <quality_high name=".." desc=".."><video><codec>x264</codec>...</video></quality_high>
//!         </qualities>
//!         <limits>                                         <!-- caps that depend on another setting -->
//!           <limit depend="Video Codec" value="mpeg4"><video><size name="Video Size"><max>640x480</max></size></video></limit>
//!         </limits>
//!       </params>
//!       <commands><command type="transcode" name="ffmpeg" output="mpeg4"/></commands>
//!     </profile>
//! ```
//!
//! The shipped file has 14 categories, 35 groups and 216 profiles.
//! The parser below is written for that structure only.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use roxmltree::Node;

/// Which `<params>` sub-section a setting lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Section {
    Video,
    Audio,
    /// Only the GIF profile uses this ("pic" = picture sequence settings).
    Pic,
}

impl Section {
    /// The XML tag name of this section.
    pub fn tag(self) -> &'static str {
        match self {
            Section::Video => "video",
            Section::Audio => "audio",
            Section::Pic => "pic",
        }
    }

    /// Inverse of [`Section::tag`].
    pub fn from_tag(tag: &str) -> Option<Section> {
        match tag {
            "video" => Some(Section::Video),
            "audio" => Some(Section::Audio),
            "pic" => Some(Section::Pic),
            _ => None,
        }
    }
}

impl fmt::Display for Section {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.tag())
    }
}

/// A top-level category tab in the profile picker (Apple, Android, Audio, ...).
/// (Some fields are not used by the CLI yet; they are kept so the model mirrors the XML completely.)
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Category {
    pub name: String,
    pub id: u32,
    pub icon: String,
    pub desc: String,
}

/// A device family inside one or more categories (iPhone, PS4, "Common Video Formats", ...).
/// (Some fields are not used by the CLI yet; they are kept so the model mirrors the XML completely.)
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Group {
    pub name: String,
    pub id: u32,
    pub icon: String,
    pub desc: String,
    /// Parsed from the comma-separated `in_category` attribute.
    pub categories: Vec<String>,
    /// `audio="1"`: audio-only output.
    pub audio_only: bool,
    /// `html5="1"`: AVC also writes an HTML embed page (see data\html5_embed_video.htpl).
    pub html5: bool,
    /// `burn="1"`: the output goes to the DVD/AVCHD burner.
    pub burn: bool,
}

/// One user-adjustable setting, e.g. "Video Bitrate".
/// (Some fields are not used by the CLI yet; they are kept so the model mirrors the XML completely.)
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Param {
    pub section: Section,
    /// XML element name, e.g. `bitrate`. Together with `section` this is unique.
    pub key: String,
    /// Human-readable label from the `name` attribute, e.g. "Video Bitrate".
    /// `<limit depend="...">` refers to settings by this label.
    pub label: String,
    /// Tooltip text (`desc`), if any. Some values are i18n keys such as `A_V_SYNC_DESC`.
    pub desc: Option<String>,
    /// The choices offered in the drop-down, in file order.
    pub values: Vec<String>,
    /// Index into `values` of the default choice (see [`Param::default_value`]).
    pub default_index: usize,
    /// `visible="1"`: shown in the GUI's property grid.
    pub visible: bool,
    /// `editable="1"`: the user may type a value that is not in the list.
    pub editable: bool,
    /// `readonly="1"`: the value cannot be changed.
    pub readonly: bool,
    /// `validchar`: characters allowed when typing a custom value.
    pub valid_chars: Option<String>,
    /// `maxchar`: maximum length of a typed value.
    pub max_chars: Option<usize>,
    /// Any other attributes, e.g. `h264_profile="100"` on the video codec.
    pub extra: BTreeMap<String, String>,
}

impl Param {
    /// The value the GUI pre-selects.
    ///
    /// The file marks it with `default="1"`. When nothing is marked, this code
    /// assumes the first entry, the way a Win32 combo box shows index 0.
    /// (This rule is an assumption; it was not taken from decompiled code.)
    pub fn default_value(&self) -> &str {
        self.values
            .get(self.default_index)
            .map(String::as_str)
            .unwrap_or("")
    }

    /// `"video.bitrate"`-style identifier, used on the command line.
    pub fn qualified_key(&self) -> String {
        format!("{}.{}", self.section, self.key)
    }
}

/// "High quality" / "Low quality" quick presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityLevel {
    High,
    Low,
}

/// A quality preset: a set of values to apply on top of the defaults.
#[derive(Debug, Clone)]
pub struct QualityPreset {
    pub level: QualityLevel,
    pub label: String,
    pub desc: String,
    /// `(section, key, value)` triples, e.g. `(Video, "constant_quality", "20")`.
    pub values: Vec<(Section, String, String)>,
}

/// A cap that applies when another setting has a particular value.
///
/// Example from the iPhone profiles: when "Video Codec" is `mpeg4`, the
/// video size may not exceed 640x480 and the bitrate may not exceed 2500 kbps.
#[derive(Debug, Clone)]
pub struct Limit {
    /// Label of the controlling setting (matches [`Param::label`]).
    pub depends_on: String,
    /// Value of the controlling setting that activates this limit.
    pub when_value: String,
    pub maxima: Vec<LimitMax>,
}

/// One capped setting inside a [`Limit`].
#[derive(Debug, Clone)]
pub struct LimitMax {
    pub section: Section,
    pub key: String,
    /// Either a number (bitrates) or `WxH` (sizes).
    pub max: String,
}

/// `<command type="transcode" name="ffmpeg" output="mpeg4"/>`
///
/// Every shipped profile has exactly one command with `name="ffmpeg"`.
/// `output` names the output flavor (`mpeg4`, `avi`, `avc_ps3`, `mp3`, ...),
/// which is close to, but not always equal to, an FFmpeg muxer name.
/// See `cmdline::muxer_for_output`.
/// (Some fields are not used by the CLI yet; they are kept so the model mirrors the XML completely.)
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Command {
    pub kind: String,
    pub tool: String,
    pub output: String,
}

/// One entry in the output profile list.
#[derive(Debug, Clone)]
pub struct Profile {
    /// Unique id, e.g. `iphonexr`, `mp3_audio`.
    pub name: String,
    /// Groups this profile appears in (comma-separated in the XML).
    pub groups: Vec<String>,
    pub target_device: String,
    /// Output file extension without the dot.
    pub file_ext: String,
    /// Description shown in the profile picker.
    pub desc: String,
    /// Sub-folder name under the default output directory.
    pub folder: String,
    /// `NTSC` / `PAL` / `avchd` for disc profiles.
    pub tv_system: Option<String>,
    pub params: Vec<Param>,
    pub qualities: Vec<QualityPreset>,
    pub limits: Vec<Limit>,
    pub commands: Vec<Command>,
}

impl Profile {
    /// Exact lookup by section and element name.
    pub fn param(&self, section: Section, key: &str) -> Option<&Param> {
        self.params
            .iter()
            .find(|p| p.section == section && p.key == key)
    }

    /// Lenient lookup used for command-line overrides. Accepts either
    /// `video.bitrate` or the label `Video Bitrate` (case-insensitive).
    pub fn find_param(&self, query: &str) -> Option<&Param> {
        let q = query.trim();
        if let Some((sec, key)) = q.split_once('.')
            && let Some(section) = Section::from_tag(&sec.to_ascii_lowercase())
        {
            return self.param(section, &key.to_ascii_lowercase());
        }
        self.params.iter().find(|p| p.label.eq_ignore_ascii_case(q))
    }

    /// Lookup by label, as used by `<limit depend="Video Codec">`.
    pub fn param_by_label(&self, label: &str) -> Option<&Param> {
        self.params
            .iter()
            .find(|p| p.label.eq_ignore_ascii_case(label))
    }

    /// The `output` attribute of the ffmpeg transcode command.
    pub fn output_format(&self) -> &str {
        self.commands
            .iter()
            .find(|c| c.tool == "ffmpeg")
            .map(|c| c.output.as_str())
            .unwrap_or("")
    }
}

/// The whole parsed `profiles.xml`.
#[derive(Debug, Clone, Default)]
pub struct ProfileDb {
    pub categories: Vec<Category>,
    pub groups: Vec<Group>,
    pub profiles: Vec<Profile>,
}

impl ProfileDb {
    /// Read and parse a `profiles.xml` file.
    pub fn load(path: &Path) -> Result<ProfileDb> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Parse profile XML from a string.
    pub fn parse(text: &str) -> Result<ProfileDb> {
        // Some editors add a UTF-8 BOM, which roxmltree rejects.
        let text = text.trim_start_matches('\u{feff}');
        let doc = roxmltree::Document::parse(text)?;
        let root = doc.root_element();

        let mut db = ProfileDb::default();
        for section in elements(root) {
            match section.tag_name().name() {
                "categories" => {
                    db.categories = elements(section).map(parse_category).collect();
                }
                "groups" => {
                    db.groups = elements(section).map(parse_group).collect();
                }
                "profiles" => {
                    db.profiles = elements(section)
                        .map(parse_profile)
                        .collect::<Result<Vec<_>>>()?;
                }
                _ => {} // ignore anything unknown
            }
        }
        Ok(db)
    }

    /// Case-insensitive lookup by profile `name`.
    pub fn profile(&self, name: &str) -> Result<&Profile> {
        self.profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| anyhow!("unknown profile '{name}' (try the `profiles` command)"))
    }

    /// Groups listed under a category, in file order.
    pub fn groups_in_category<'a>(&'a self, category: &'a str) -> impl Iterator<Item = &'a Group> {
        self.groups.iter().filter(move |g| {
            g.categories
                .iter()
                .any(|c| c.eq_ignore_ascii_case(category))
        })
    }

    /// Profiles listed under a group, in file order.
    pub fn profiles_in_group<'a>(&'a self, group: &'a str) -> impl Iterator<Item = &'a Profile> {
        self.profiles
            .iter()
            .filter(move |p| p.groups.iter().any(|g| g.eq_ignore_ascii_case(group)))
    }
}

// ---------------------------------------------------------------------------
// XML helpers
// ---------------------------------------------------------------------------

/// Iterate element children only (skips text, whitespace and comments;
/// the shipped file contains many comments, some in Chinese).
fn elements<'a, 'input>(node: Node<'a, 'input>) -> impl Iterator<Item = Node<'a, 'input>> {
    node.children().filter(|c| c.is_element())
}

/// Attribute value or empty string.
fn attr(node: Node, name: &str) -> String {
    node.attribute(name).unwrap_or("").trim().to_string()
}

/// `"1"` means true. Anything else, or a missing attribute, means false.
fn flag(node: Node, name: &str) -> bool {
    node.attribute(name).map(str::trim) == Some("1")
}

/// Split `"all, apple"` into `["all", "apple"]`.
fn split_list(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// Trimmed text content of an element.
fn text(node: Node) -> String {
    node.text().unwrap_or("").trim().to_string()
}

fn parse_category(n: Node) -> Category {
    Category {
        name: attr(n, "name"),
        id: attr(n, "id").parse().unwrap_or(0),
        icon: attr(n, "icon"),
        desc: attr(n, "desc"),
    }
}

fn parse_group(n: Node) -> Group {
    Group {
        name: attr(n, "name"),
        id: attr(n, "id").parse().unwrap_or(0),
        icon: attr(n, "icon"),
        desc: attr(n, "desc"),
        categories: split_list(&attr(n, "in_category")),
        audio_only: flag(n, "audio"),
        html5: flag(n, "html5"),
        burn: flag(n, "burn"),
    }
}

fn parse_profile(n: Node) -> Result<Profile> {
    let mut profile = Profile {
        name: attr(n, "name"),
        groups: split_list(&attr(n, "groups")),
        target_device: attr(n, "target_device"),
        file_ext: attr(n, "file_ext"),
        desc: attr(n, "desc"),
        folder: attr(n, "folder"),
        tv_system: n.attribute("tv_system").map(|s| s.trim().to_string()),
        params: Vec::new(),
        qualities: Vec::new(),
        limits: Vec::new(),
        commands: Vec::new(),
    };

    for child in elements(n) {
        match child.tag_name().name() {
            "params" => parse_params(child, &mut profile),
            "commands" => {
                profile.commands = elements(child)
                    .map(|c| Command {
                        kind: attr(c, "type"),
                        tool: attr(c, "name"),
                        output: attr(c, "output"),
                    })
                    .collect();
            }
            _ => {}
        }
    }

    if profile.name.is_empty() {
        return Err(anyhow!("a <profile> element has no name attribute"));
    }
    Ok(profile)
}

/// Fill `params`, `qualities` and `limits` from a `<params>` element.
fn parse_params(params: Node, profile: &mut Profile) {
    for child in elements(params) {
        let tag = child.tag_name().name();
        if let Some(section) = Section::from_tag(tag) {
            profile
                .params
                .extend(elements(child).map(|p| parse_param(section, p)));
        } else if tag == "qualities" {
            profile.qualities = elements(child).filter_map(parse_quality).collect();
        } else if tag == "limits" {
            profile.limits = elements(child).map(parse_limit).collect();
        }
    }
}

/// Parse one setting element such as `<bitrate name="Video Bitrate" ...>`.
fn parse_param(section: Section, n: Node) -> Param {
    let mut values = Vec::new();
    let mut default_index = 0;
    for v in elements(n).filter(|v| v.has_tag_name("value")) {
        if flag(v, "default") {
            default_index = values.len();
        }
        values.push(text(v));
    }

    // Keep any attributes the model does not cover (e.g. h264_profile) so that
    // later code can use them without changing the parser.
    const KNOWN: &[&str] = &[
        "name",
        "desc",
        "visible",
        "editable",
        "readonly",
        "validchar",
        "maxchar",
    ];
    let extra = n
        .attributes()
        .filter(|a| !KNOWN.contains(&a.name()))
        .map(|a| (a.name().to_string(), a.value().to_string()))
        .collect();

    Param {
        section,
        key: n.tag_name().name().to_string(),
        label: attr(n, "name"),
        desc: n.attribute("desc").map(str::to_string),
        values,
        default_index,
        visible: flag(n, "visible"),
        editable: flag(n, "editable"),
        readonly: flag(n, "readonly"),
        valid_chars: n.attribute("validchar").map(str::to_string),
        max_chars: n.attribute("maxchar").and_then(|s| s.parse().ok()),
        extra,
    }
}

/// Parse `<quality_high>` / `<quality_low>`.
fn parse_quality(n: Node) -> Option<QualityPreset> {
    let level = match n.tag_name().name() {
        "quality_high" => QualityLevel::High,
        "quality_low" => QualityLevel::Low,
        _ => return None,
    };
    let mut values = Vec::new();
    for sec in elements(n) {
        if let Some(section) = Section::from_tag(sec.tag_name().name()) {
            for v in elements(sec) {
                values.push((section, v.tag_name().name().to_string(), text(v)));
            }
        }
    }
    Some(QualityPreset {
        level,
        label: attr(n, "name"),
        desc: attr(n, "desc"),
        values,
    })
}

/// Parse `<limit depend=".." value="..">`.
fn parse_limit(n: Node) -> Limit {
    let mut maxima = Vec::new();
    for sec in elements(n) {
        if let Some(section) = Section::from_tag(sec.tag_name().name()) {
            for setting in elements(sec) {
                if let Some(max) = elements(setting).find(|m| m.has_tag_name("max")) {
                    maxima.push(LimitMax {
                        section,
                        key: setting.tag_name().name().to_string(),
                        max: text(max),
                    });
                }
            }
        }
    }
    Limit {
        depends_on: attr(n, "depend"),
        when_value: attr(n, "value"),
        maxima,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A trimmed-down copy of the real iPhone XR profile structure.
    pub(crate) const SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<root>
<categories><category name="apple" id="1" icon="cat_apple.png" desc="Apple Products"/></categories>
<groups><group name="iphone" id="0" icon="g.png" desc="Apple iPhone" in_category="all, apple"/></groups>
<profiles>
  <profile name="iphonexr" groups="iphone" target_device="Apple iPhone XR" file_ext="mp4" desc="XR" folder="iPhone XR">
    <params>
      <video>
        <codec name="Video Codec" visible="1" h264_profile="100">
          <!-- comment inside -->
          <value default="1">x264</value><value>mpeg4</value>
        </codec>
        <size name="Video Size" visible="1"><value>640x480</value><value default="1">1792x828</value></size>
        <constant_quality name="Constant Quality" editable="1" validchar="0123456789" maxchar="3">
          <value>n/a</value><value default="1">22</value></constant_quality>
        <bitrate name="Video Bitrate" editable="1" validchar="0123456789" maxchar="4">
          <value default="1">n/a</value><value>768</value><value>4000</value></bitrate>
        <encode_pass name="Encode Pass"><value>1</value><value>2</value></encode_pass>
      </video>
      <audio>
        <codec name="Audio Codec" readonly="1"><value>aac</value></codec>
        <bitrate name="Audio Bitrate"><value>64</value><value default="1">160</value></bitrate>
      </audio>
      <qualities>
        <quality_low name="Low quality" desc="Low">
          <video><codec>mpeg4</codec><bitrate>768</bitrate><constant_quality>n/a</constant_quality></video>
          <audio><bitrate>64</bitrate></audio>
        </quality_low>
      </qualities>
      <limits>
        <limit depend="Video Codec" value="mpeg4">
          <video><size name="Video Size"><max>640x480</max></size><bitrate name="Video Bitrate"><max>2500</max></bitrate></video>
        </limit>
      </limits>
    </params>
    <commands><command type="transcode" name="ffmpeg" output="mpeg4"/></commands>
  </profile>
</profiles>
</root>"#;

    #[test]
    fn parses_sample_profile() {
        let db = ProfileDb::parse(SAMPLE).unwrap();
        assert_eq!(db.categories.len(), 1);
        assert_eq!(db.groups[0].categories, vec!["all", "apple"]);

        let p = db.profile("IPHONEXR").unwrap();
        assert_eq!(p.output_format(), "mpeg4");
        assert_eq!(
            p.param(Section::Video, "codec").unwrap().default_value(),
            "x264"
        );
        assert_eq!(
            p.param(Section::Video, "size").unwrap().default_value(),
            "1792x828"
        );
        // No default="1" on encode_pass, so the first value is used.
        assert_eq!(
            p.param(Section::Video, "encode_pass")
                .unwrap()
                .default_value(),
            "1"
        );
        assert_eq!(
            p.param(Section::Video, "codec")
                .unwrap()
                .extra
                .get("h264_profile")
                .map(String::as_str),
            Some("100")
        );
        assert_eq!(p.find_param("Video Bitrate").unwrap().key, "bitrate");
        assert_eq!(
            p.find_param("audio.bitrate").unwrap().default_value(),
            "160"
        );
        assert_eq!(p.limits[0].maxima.len(), 2);
        assert_eq!(p.qualities[0].level, QualityLevel::Low);
    }
}
