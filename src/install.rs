//! Finding the profile catalog and the external tools.
//!
//! Two kinds of files are needed:
//!
//! * **Data:** `profiles.xml`, the catalog of conversion presets from Any Video Converter.
//! * **Tools:** `ffmpeg`, `ffprobe`, `yt-dlp` (downloads) and `mac` (Monkey's Audio,
//!   because FFmpeg cannot write `.ape`).
//!
//! The program works in two layouts.
//!
//! **Portable (standalone)**, built by `scripts\package.ps1`; no AVC needed:
//! ```text
//! transmute\
//!   transmute.exe, transmute_gui.exe
//!   data\profiles.xml
//!   tools\ffmpeg.exe, ffprobe.exe, yt-dlp.exe, mac.exe
//! ```
//!
//! **Installed AVC**, used as a fallback (e.g. when running from `target\debug`):
//! ```text
//! C:\Program Files (x86)\Anvsoft\Any Video Converter\
//!   data\profiles.xml
//!   gnu\ffmpeg.exe (FFmpeg 4.2.1, 32-bit), ffprobe.exe, yt-dlp.exe, mac.exe
//! ```
//!
//! Each tool is looked up separately, in this order. The first match wins:
//!
//! | # | Location | Notes |
//! |---|----------|-------|
//! | 1 | explicit choice | CLI `--ffmpeg`, GUI "FFmpeg: Choose..." ([`Install::with_ffmpeg`]) |
//! | 2 | `<exe folder>\tools\`, then `<exe folder>\` | portable layout |
//! | 3 | standalone FFmpeg folders ([`STANDALONE_FFMPEG_DIRS`]) | FFmpeg/FFprobe only |
//! | 4 | `%APPDATA%\Anvsoft\Common\` | yt-dlp only (AVC keeps an updated copy here) |
//! | 5 | directories on `PATH` | |
//! | 6 | `<AVC install>\gnu\` | last resort; FFmpeg there is the old 4.2.1 |
//!
//! RE NOTE: the AVC paths come from the install directory listing plus strings
//! inside the DLLs, e.g. AVCBurnFree.dll contains `cmd.exe /c ""%s\gnu\ffmpeg.exe"`,
//! and avc.log shows every conversion launching `"...\Any Video Converter\gnu\ffmpeg.exe"`.
//!
//! DEVIATION: AVC always uses its own `gnu\ffmpeg.exe`. Here a newer standalone
//! FFmpeg is preferred, and AVC's copy is only used when nothing else is found.

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

/// AVC installation folders that are checked when no explicit path or `AVC_HOME` is given.
/// The first one is the default target of the official installer.
pub const DEFAULT_INSTALL_DIRS: &[&str] = &[
    r"C:\Program Files (x86)\Anvsoft\Any Video Converter",
    r"C:\Program Files\Anvsoft\Any Video Converter",
];

/// Common places to unpack a standalone FFmpeg build (e.g. from gyan.dev or BtbN).
pub const STANDALONE_FFMPEG_DIRS: &[&str] = &[
    r"C:\Program Files (x86)\ffmpeg",
    r"C:\Program Files (x86)\ffmpeg\bin",
    r"C:\Program Files\ffmpeg",
    r"C:\Program Files\ffmpeg\bin",
    r"C:\ffmpeg",
    r"C:\ffmpeg\bin",
];

/// Sub-folder of the portable layout that holds the tools.
pub const TOOLS_DIR: &str = "tools";

/// Where a tool was found. Shown by `transmute info` and in the GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolSource {
    /// Chosen explicitly by the user.
    Override,
    /// Next to the executable (portable layout).
    Portable,
    /// A standalone FFmpeg folder from [`STANDALONE_FFMPEG_DIRS`].
    Standalone,
    /// AVC's auto-updated yt-dlp in `%APPDATA%\Anvsoft\Common`.
    AvcUpdates,
    /// Found on `PATH`.
    SystemPath,
    /// The AVC installation's `gnu` folder.
    Avc,
    /// Not found anywhere; the bare program name is used, which will fail when run.
    Missing,
}

impl fmt::Display for ToolSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ToolSource::Override => "user choice",
            ToolSource::Portable => "portable (next to the program)",
            ToolSource::Standalone => "standalone FFmpeg folder",
            ToolSource::AvcUpdates => "AVC auto-update folder",
            ToolSource::SystemPath => "PATH",
            ToolSource::Avc => "Any Video Converter install",
            ToolSource::Missing => "NOT FOUND",
        })
    }
}

/// A resolved tool: its path and where it came from.
#[derive(Debug, Clone)]
pub struct Tool {
    pub path: PathBuf,
    pub source: ToolSource,
}

/// Resolved paths to the data and tools.
#[derive(Debug, Clone)]
pub struct Install {
    /// `profiles.xml`, the catalog of conversion presets.
    pub profiles_xml: PathBuf,
    /// True when `profiles.xml` came from the portable `data\` folder.
    pub portable: bool,
    /// The Any Video Converter installation, if one was found (even in portable mode).
    pub avc_root: Option<PathBuf>,
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub yt_dlp: PathBuf,
    pub mac: PathBuf,
    /// Where each tool came from, in the order ffmpeg, ffprobe, yt-dlp, mac (for display).
    pub sources: [ToolSource; 4],
}

impl Install {
    /// Find the profile catalog and all tools.
    ///
    /// `explicit_avc` is the `--avc-dir` flag / the GUI's "Locate AVC folder".
    /// When given, it must be a valid AVC folder, and its `profiles.xml` is used
    /// even if a portable `data\` folder exists.
    pub fn locate(explicit_avc: Option<&Path>) -> Result<Install> {
        let exe_dir = exe_dir();
        let avc_root = match explicit_avc {
            Some(dir) => {
                if !has_profiles(dir) {
                    bail!("{} does not contain data\\profiles.xml", dir.display());
                }
                Some(dir.to_path_buf())
            }
            None => find_avc_root(),
        };

        // profiles.xml: explicit AVC folder > portable data\ > installed AVC.
        let portable_xml = exe_dir
            .as_ref()
            .map(|d| d.join("data").join("profiles.xml"));
        let (profiles_xml, portable) = match (explicit_avc, &portable_xml, &avc_root) {
            (Some(dir), _, _) => (profiles_in(dir), false),
            (None, Some(p), _) if p.is_file() => (p.clone(), true),
            (None, _, Some(root)) => (profiles_in(root), false),
            _ => bail!(
                "could not find profiles.xml. Put it in a \"data\" folder next to the program \
                 (see scripts\\package.ps1), install Any Video Converter, or pass --avc-dir / set AVC_HOME."
            ),
        };

        // Tool search lists, in priority order (see the module docs).
        let portable_dirs: Vec<PathBuf> = exe_dir
            .iter()
            .flat_map(|d| [d.join(TOOLS_DIR), d.clone()])
            .collect();
        let standalone: Vec<PathBuf> = STANDALONE_FFMPEG_DIRS.iter().map(PathBuf::from).collect();
        let avc_gnu: Vec<PathBuf> = avc_root.iter().map(|r| r.join("gnu")).collect();
        let avc_updates: Vec<PathBuf> = std::env::var_os("APPDATA")
            .map(|a| PathBuf::from(a).join("Anvsoft").join("Common"))
            .into_iter()
            .collect();
        let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();

        let ffmpeg_search = [
            (ToolSource::Portable, &portable_dirs),
            (ToolSource::Standalone, &standalone),
            (ToolSource::SystemPath, &path_dirs),
            (ToolSource::Avc, &avc_gnu),
        ];
        let ffmpeg = find_tool("ffmpeg", &ffmpeg_search);
        // Prefer the ffprobe that sits next to the chosen ffmpeg, so both are the same version.
        let ffprobe = sibling(&ffmpeg.path, "ffprobe")
            .map(|path| Tool {
                path,
                source: ffmpeg.source,
            })
            .unwrap_or_else(|| find_tool("ffprobe", &ffmpeg_search));
        let yt_dlp = find_tool(
            "yt-dlp",
            &[
                (ToolSource::Portable, &portable_dirs),
                (ToolSource::AvcUpdates, &avc_updates),
                (ToolSource::SystemPath, &path_dirs),
                (ToolSource::Avc, &avc_gnu),
            ],
        );
        let mac = find_tool(
            "mac",
            &[
                (ToolSource::Portable, &portable_dirs),
                (ToolSource::SystemPath, &path_dirs),
                (ToolSource::Avc, &avc_gnu),
            ],
        );

        Ok(Install {
            profiles_xml,
            portable,
            avc_root,
            sources: [ffmpeg.source, ffprobe.source, yt_dlp.source, mac.source],
            ffmpeg: ffmpeg.path,
            ffprobe: ffprobe.path,
            yt_dlp: yt_dlp.path,
            mac: mac.path,
        })
    }

    /// Use a specific `ffmpeg.exe` (CLI `--ffmpeg`, GUI "Choose...").
    /// An `ffprobe.exe` in the same folder replaces the probe tool too, so
    /// probing and encoding use the same FFmpeg version.
    pub fn with_ffmpeg(mut self, ffmpeg: &Path) -> Install {
        self.ffmpeg = ffmpeg.to_path_buf();
        self.sources[0] = ToolSource::Override;
        if let Some(probe) = sibling(ffmpeg, "ffprobe") {
            self.ffprobe = probe;
            self.sources[1] = ToolSource::Override;
        }
        self
    }

    /// Folder containing ffmpeg (passed to yt-dlp's `--ffmpeg-location`).
    pub fn ffmpeg_dir(&self) -> Option<PathBuf> {
        self.ffmpeg
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
    }

    /// The program's own `data` folder (portable layout), if it exists.
    /// Holds `profiles.xml` and, optionally, `profile_defaults.ini`.
    pub fn program_data_dir(&self) -> Option<PathBuf> {
        exe_dir().map(|d| d.join("data")).filter(|d| d.is_dir())
    }

    /// Load profiles.xml and apply your profile defaults (see [`crate::defaults`]).
    /// Returns the catalog, where the defaults came from, and any warnings.
    pub fn load_catalog(
        &self,
    ) -> Result<(
        crate::profile::ProfileDb,
        crate::defaults::DefaultsSource,
        Vec<String>,
    )> {
        crate::defaults::load_catalog(&self.profiles_xml, self.program_data_dir().as_deref())
    }

    /// `(name, path, source)` for every tool, for display.
    pub fn tools(&self) -> [(&'static str, &Path, ToolSource); 4] {
        [
            ("ffmpeg", &self.ffmpeg, self.sources[0]),
            ("ffprobe", &self.ffprobe, self.sources[1]),
            ("yt-dlp", &self.yt_dlp, self.sources[2]),
            ("mac", &self.mac, self.sources[3]),
        ]
    }
}

/// Folder of the running executable.
fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

fn profiles_in(dir: &Path) -> PathBuf {
    dir.join("data").join("profiles.xml")
}

fn has_profiles(dir: &Path) -> bool {
    profiles_in(dir).is_file()
}

/// `AVC_HOME`, then [`DEFAULT_INSTALL_DIRS`].
fn find_avc_root() -> Option<PathBuf> {
    std::env::var_os("AVC_HOME")
        .map(PathBuf::from)
        .into_iter()
        .chain(DEFAULT_INSTALL_DIRS.iter().map(PathBuf::from))
        .find(|d| has_profiles(d))
}

/// `name` + the platform's executable suffix (`ffmpeg` -> `ffmpeg.exe` on Windows).
fn exe_name(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// `<folder of other>\<name>.exe`, if it exists.
fn sibling(other: &Path, name: &str) -> Option<PathBuf> {
    let p = other.parent()?.join(exe_name(name));
    p.is_file().then_some(p)
}

/// First folder (in priority order) that contains the tool.
fn find_tool(name: &str, search: &[(ToolSource, &Vec<PathBuf>)]) -> Tool {
    let file = exe_name(name);
    let file = file.as_str();
    search
        .iter()
        .flat_map(|(source, dirs)| dirs.iter().map(move |d| (*source, d.join(file))))
        .find(|(_, p)| p.is_file())
        .map(|(source, path)| Tool { path, source })
        // Nothing found: a bare name gives a clear "program not found" error when run.
        .unwrap_or_else(|| Tool {
            path: PathBuf::from(name),
            source: ToolSource::Missing,
        })
}

/// Default output folder used by AVC: `%USERPROFILE%\Videos\Any Video Converter\<profile folder>`.
///
/// RE NOTE: observed in avc.log, e.g.
/// `"C:\Users\<you>\Videos\Any Video Converter\MP3\<name>.mp3"`, where `MP3` is the
/// `folder="..."` attribute of the selected profile in profiles.xml.
pub fn default_output_root() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("Videos").join("Any Video Converter")
}
