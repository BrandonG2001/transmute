//! The main window: state ([`AvcApp`]) and layout.
//!
//! egui is an *immediate-mode* GUI: [`AvcApp::ui`] runs every frame and
//! describes the whole window from the current state. A widget returns a
//! `Response` that says whether it was clicked or changed in that frame, and
//! the code reacts on the spot. For example, `if ui.button("Clear").clicked() {
//! self.items.clear() }` is the complete button.
//!
//! Panels are added outside-in: toolbar (top), log (bottom), profile/settings
//! (right), edit panel (bottom of the remaining area), and finally the file list
//! (central), which takes whatever space is left.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};

use eframe::egui::{self, Align, Color32, Layout, RichText};

use transmute::cmdline::{Edits, GlobalOptions, Volume, format_timestamp, parse_timestamp};
use transmute::downloader::DownloadRequest;
use transmute::encoders::HwEncoder;
use transmute::filters::{AspectMode, Crop};
use transmute::install::{self, Install};
use transmute::media::MediaInfo;
use transmute::profile::{Param, Profile, ProfileDb, QualityLevel, Section};
use transmute::runner::format_hms;
use transmute::settings::{self, EncodeSettings, Selection};

use crate::worker::{self, ConvertBatch, ConvertItem, HwChoice, ItemId, Notifier, ToUi};

// Keys for values remembered between sessions (eframe "persistence" feature).
const KEY_AVC_DIR: &str = "avc_dir";
const KEY_PROFILE: &str = "profile";
const KEY_CATEGORY: &str = "category";
const KEY_OUT_DIR: &str = "out_dir";
const KEY_FFMPEG: &str = "ffmpeg_override";
const KEY_ZOOM: &str = "zoom";

/// File extensions offered in the "Add Files" dialog.
/// Dropping one of these attaches it to the selected file as burned-in subtitles.
const SUBTITLE_EXTENSIONS: &[&str] = &["srt", "ass", "ssa", "vtt"];

/// Media file extensions: the "Add Files" filter and the filter used when a folder is dropped.
const MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mkv", "avi", "mov", "wmv", "flv", "webm", "mpg", "mpeg", "ts", "m2ts", "mts",
    "3gp", "vob", "ogv", "rm", "rmvb", "asf", "mp3", "m4a", "aac", "wav", "flac", "ogg", "wma",
    "ac3", "ape", "aiff", "opus",
];

const GREEN: Color32 = Color32::from_rgb(80, 180, 90);
const RED: Color32 = Color32::from_rgb(220, 80, 70);
const YELLOW: Color32 = Color32::from_rgb(220, 180, 60);

/// Where a file-list row is in its life cycle.
enum Status {
    /// ffprobe is still running.
    Probing,
    /// Probed and ready to convert.
    Ready,
    /// ffprobe failed; the file cannot be converted.
    Unreadable(String),
    /// Waiting for its turn in the current batch.
    Queued,
    /// FFmpeg is working on it.
    Running {
        label: String,
        fraction: Option<f32>,
    },
    /// Converted successfully.
    Done(PathBuf),
    Failed(String),
}

/// One row of the file list.
struct Item {
    id: ItemId,
    path: PathBuf,
    media: Option<MediaInfo>,
    /// Per-file clip/effect settings (AVC's Clip and Effect dialogs).
    edits: Edits,
    status: Status,
    /// Included in "Convert" and "Merge".
    checked: bool,
}

impl Item {
    fn name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string())
    }

    fn convertible(&self) -> bool {
        self.media.is_some() && !matches!(self.status, Status::Probing | Status::Unreadable(_))
    }
}

/// What the background thread is doing, if anything.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Busy {
    Converting,
    Merging,
    Downloading,
}

/// GPU encoder choice in the UI. [`HwChoice`] is what the worker receives.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HwUi {
    Software,
    Auto,
    Nvenc,
    Amf,
    Qsv,
}

impl HwUi {
    const ALL: [HwUi; 5] = [
        HwUi::Software,
        HwUi::Auto,
        HwUi::Nvenc,
        HwUi::Amf,
        HwUi::Qsv,
    ];

    fn label(self) -> &'static str {
        match self {
            HwUi::Software => "Software (libx264/libx265)",
            HwUi::Auto => "Auto-detect (NVENC > AMF > QSV)",
            HwUi::Nvenc => "NVIDIA NVENC",
            HwUi::Amf => "AMD AMF",
            HwUi::Qsv => "Intel Quick Sync",
        }
    }

    fn to_choice(self) -> HwChoice {
        match self {
            HwUi::Software => HwChoice::Software,
            HwUi::Auto => HwChoice::Auto,
            HwUi::Nvenc => HwChoice::Fixed(HwEncoder::Nvenc),
            HwUi::Amf => HwChoice::Fixed(HwEncoder::Amf),
            HwUi::Qsv => HwChoice::Fixed(HwEncoder::Qsv),
        }
    }
}

/// State of the "Add URL" window.
#[derive(Default)]
struct DownloadDialog {
    open: bool,
    url: String,
    subtitles: bool,
    thumbnail: bool,
    audio_only: bool,
    audio_format: String,
    proxy: String,
}

/// The whole application state.
pub struct AvcApp {
    // --- installation & catalog ---------------------------------------------
    install: Option<Install>,
    db: ProfileDb,
    /// Shown instead of the main UI when no installation could be loaded.
    setup_error: Option<String>,
    /// AVC folder picked by hand on the setup screen (remembered between sessions).
    manual_avc_dir: Option<PathBuf>,
    /// User-chosen ffmpeg.exe. `None` means the automatic search in install.rs
    /// (portable tools folder, then standalone FFmpeg, PATH, then AVC's copy).
    ffmpeg_override: Option<PathBuf>,
    /// Version of the FFmpeg in use, for display ("checking..." while it is read).
    ffmpeg_version: String,

    // --- profile & settings -------------------------------------------------
    category: String,
    search: String,
    profile: String,
    quality: Option<QualityLevel>,
    /// User changes, keyed by `video.bitrate` style keys. Only valid values are stored.
    overrides: BTreeMap<String, String>,
    /// Text being typed into editable settings (may be invalid while typing).
    text_buffers: BTreeMap<String, String>,

    // --- output & encoding options ----------------------------------------
    options: GlobalOptions,
    hw: HwUi,
    detected_hw: Option<HwEncoder>,
    out_dir: Option<PathBuf>,
    overwrite: bool,

    // --- file list ----------------------------------------------------------
    items: Vec<Item>,
    selected: Option<ItemId>,
    next_id: ItemId,

    // --- background work ----------------------------------------------------
    notifier: Notifier,
    rx: Receiver<ToUi>,
    busy: Option<Busy>,
    cancel: Arc<AtomicBool>,

    // --- log & dialogs ------------------------------------------------------
    log: Vec<String>,
    status_line: String,
    download: DownloadDialog,
    /// Current UI zoom factor (1.0 = 100%), kept here so `save` can store it.
    zoom: f32,
}

impl AvcApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (tx, rx) = mpsc::channel();
        let stored = |key: &str| cc.storage.and_then(|s| s.get_string(key));

        let mut app = AvcApp {
            install: None,
            db: ProfileDb::default(),
            setup_error: None,
            manual_avc_dir: stored(KEY_AVC_DIR)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
            ffmpeg_override: stored(KEY_FFMPEG)
                .map(PathBuf::from)
                .filter(|p| p.is_file()),
            ffmpeg_version: String::new(),
            category: stored(KEY_CATEGORY).unwrap_or_else(|| "all".into()),
            search: String::new(),
            profile: stored(KEY_PROFILE).unwrap_or_default(),
            quality: None,
            overrides: BTreeMap::new(),
            text_buffers: BTreeMap::new(),
            options: GlobalOptions::default(),
            hw: HwUi::Software,
            detected_hw: None,
            // `save` writes "" for "use the default folder", so treat empty as unset.
            out_dir: stored(KEY_OUT_DIR)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
            overwrite: false,
            items: Vec::new(),
            selected: None,
            next_id: 1,
            notifier: Notifier::new(tx, cc.egui_ctx.clone()),
            rx,
            busy: None,
            cancel: Arc::new(AtomicBool::new(false)),
            log: Vec::new(),
            status_line: "Add files, pick a profile, then click Convert.".into(),
            download: DownloadDialog {
                audio_format: "mp3".into(),
                ..Default::default()
            },
            zoom: 1.0,
        };
        app.load_install(app.manual_avc_dir.clone());

        // Zoom: our own shortcuts replace egui's (see `handle_zoom_input`); restore the last zoom level.
        cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
        if let Some(zoom) = stored(KEY_ZOOM).and_then(|s| s.parse::<f32>().ok()) {
            set_zoom(&cc.egui_ctx, zoom);
        }

        // Files and folders passed on the command line (also what Explorer's "Open with" does).
        let mut args = Vec::new();
        for p in std::env::args_os().skip(1).map(PathBuf::from) {
            if p.is_dir() {
                collect_media_files(&p, &mut args);
            } else if p.is_file() {
                args.push(p);
            }
        }
        app.add_files(args);
        app
    }

    /// Find profiles.xml and the tools (see install.rs for the search order),
    /// then load the profile catalog.
    ///
    /// The automatic search always runs first, so a portable copy uses its own
    /// `data\` folder. `manual_dir` (an AVC folder picked on the setup screen)
    /// is only a fallback for when nothing is found automatically.
    fn load_install(&mut self, manual_dir: Option<PathBuf>) {
        let load = |dir: Option<&Path>| {
            Install::locate(dir).and_then(|install| {
                // profiles.xml plus your profile_defaults.ini (see transmute::defaults)
                let (db, source, warnings) = install.load_catalog()?;
                Ok((install, db, source, warnings))
            })
        };
        let result = load(None).or_else(|auto_err| match &manual_dir {
            Some(dir) => load(Some(dir)),
            None => Err(auto_err),
        });
        match result {
            Ok((install, db, defaults_source, warnings)) => {
                self.push_log(format!(
                    "Loaded {} profiles from {}{}",
                    db.profiles.len(),
                    install.profiles_xml.display(),
                    if install.portable { " (portable)" } else { "" }
                ));
                self.push_log(format!("  defaults {defaults_source}"));
                for w in warnings {
                    self.push_log(format!("  WARNING: {w}"));
                }
                for (name, path, source) in install.tools() {
                    self.push_log(format!("  {name:<8} {}  [{source}]", path.display()));
                }
                self.install = Some(install);
                self.refresh_ffmpeg_version();
                self.db = db;
                self.setup_error = None;
                if self.db.profile(&self.profile).is_err() {
                    self.profile = default_profile(&self.db);
                }
            }
            Err(e) => self.setup_error = Some(format!("{e:#}")),
        }
    }

    /// The tools to use right now: the located ones, with the user's FFmpeg
    /// choice (and its sibling ffprobe) applied on top.
    fn tools(&self) -> Option<Install> {
        let install = self.install.clone()?;
        Some(match &self.ffmpeg_override {
            Some(f) => install.with_ffmpeg(f),
            None => install,
        })
    }

    /// Re-read the FFmpeg version in the background (after start-up or a change).
    fn refresh_ffmpeg_version(&mut self) {
        if let Some(tools) = self.tools() {
            self.ffmpeg_version = "checking...".into();
            self.detected_hw = None;
            worker::ffmpeg_version(tools.ffmpeg, self.notifier.clone());
        }
    }

    fn current_profile(&self) -> Option<&Profile> {
        self.db.profile(&self.profile).ok()
    }

    /// Switch profiles. Overrides belong to a profile, so they are cleared.
    fn select_profile(&mut self, name: String) {
        if name != self.profile {
            self.profile = name;
            self.overrides.clear();
            self.text_buffers.clear();
            self.quality = None;
        }
    }

    /// Resolve the current profile's settings (defaults → preset → overrides → limits).
    fn resolve(&self) -> Result<(Profile, Selection), String> {
        let profile = self.current_profile().ok_or("No profile selected")?.clone();
        let overrides: Vec<(String, String)> = self
            .overrides
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let sel =
            Selection::resolve(&profile, self.quality, &overrides).map_err(|e| format!("{e:#}"))?;
        Ok((profile, sel))
    }

    /// Output folder: the chosen one, or AVC's default `Videos\Any Video Converter\<profile folder>`.
    fn output_dir_for(&self, profile: &Profile) -> PathBuf {
        self.out_dir
            .clone()
            .unwrap_or_else(|| install::default_output_root().join(&profile.folder))
    }

    fn push_log(&mut self, line: impl Into<String>) {
        self.log.push(line.into());
        // Keep memory bounded on very long batches.
        if self.log.len() > 5000 {
            self.log.drain(..1000);
        }
    }

    fn item_mut(&mut self, id: ItemId) -> Option<&mut Item> {
        self.items.iter_mut().find(|i| i.id == id)
    }

    // ------------------------------------------------------------------------
    // Actions
    // ------------------------------------------------------------------------

    /// Add files to the list and probe them in the background.
    /// Returns `(added, skipped)`; skipped files are duplicates or folders.
    fn add_files(&mut self, paths: Vec<PathBuf>) -> (usize, usize) {
        let Some(install) = self.tools() else {
            return (0, paths.len());
        };
        let mut to_probe = Vec::new();
        let mut skipped = 0;
        for path in paths {
            if path.is_dir() || self.items.iter().any(|i| i.path == path) {
                skipped += 1;
                continue;
            }
            let id = self.next_id;
            self.next_id += 1;
            to_probe.push((id, path.clone()));
            self.items.push(Item {
                id,
                path,
                media: None,
                edits: Edits::default(),
                status: Status::Probing,
                checked: true,
            });
        }
        let added = to_probe.len();
        if !to_probe.is_empty() {
            worker::probe_files(install.ffprobe.clone(), to_probe, self.notifier.clone());
        }
        (added, skipped)
    }

    fn start_convert(&mut self) {
        let Some(install) = self.tools() else { return };
        let (profile, selection) = match self.resolve() {
            Ok(x) => x,
            Err(e) => {
                self.status_line = e;
                return;
            }
        };
        let settings = EncodeSettings::from_selection(&profile, &selection);

        let mut items = Vec::new();
        for item in self
            .items
            .iter_mut()
            .filter(|i| i.checked && i.convertible())
        {
            item.status = Status::Queued;
            items.push(ConvertItem {
                id: item.id,
                input: item.path.clone(),
                media: item.media.clone().expect("convertible() checked media"),
                edits: item.edits.clone(),
            });
        }
        if items.is_empty() {
            self.status_line = "Nothing to convert: check at least one probed file.".into();
            return;
        }

        self.cancel = Arc::new(AtomicBool::new(false));
        self.status_line = format!("Converting {} file(s) to {} ...", items.len(), profile.desc);
        let batch = ConvertBatch {
            install,
            out_dir: self.output_dir_for(&profile),
            settings,
            options: self.options.clone(),
            hw: self.hw.to_choice(),
            overwrite: self.overwrite,
            profile,
            items,
        };
        worker::convert(batch, self.cancel.clone(), self.notifier.clone());
        self.busy = Some(Busy::Converting);
    }

    fn start_merge(&mut self) {
        let Some(install) = self.tools() else { return };
        let inputs: Vec<PathBuf> = self
            .items
            .iter()
            .filter(|i| i.checked && i.convertible())
            .map(|i| i.path.clone())
            .collect();
        if inputs.len() < 2 {
            self.status_line =
                "Check at least two files to merge (they should share the same format).".into();
            return;
        }
        let ext = inputs[0]
            .extension()
            .map(|e| e.to_string_lossy().into_owned())
            .unwrap_or("mp4".into());
        let Some(output) = rfd::FileDialog::new()
            .set_title("Save merged file as")
            .set_file_name(format!("merged.{ext}"))
            .save_file()
        else {
            return;
        };
        self.cancel = Arc::new(AtomicBool::new(false));
        self.status_line = format!("Merging {} files ...", inputs.len());
        worker::merge(
            install,
            inputs,
            output,
            self.cancel.clone(),
            self.notifier.clone(),
        );
        self.busy = Some(Busy::Merging);
    }

    fn start_download(&mut self) {
        let Some(install) = self.tools() else { return };
        let d = &self.download;
        let non_empty = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_string());
        let req = DownloadRequest {
            url: d.url.trim().to_string(),
            out_dir: install::default_output_root().join("Downloads"),
            proxy: non_empty(&d.proxy),
            username: None,
            password: None,
            subtitles: d.subtitles,
            thumbnail: d.thumbnail,
            audio_format: d.audio_only.then(|| d.audio_format.clone()),
        };
        self.cancel = Arc::new(AtomicBool::new(false));
        self.status_line = format!("Downloading {} ...", req.url);
        worker::download(install, req, self.cancel.clone(), self.notifier.clone());
        self.busy = Some(Busy::Downloading);
        self.download.open = false;
    }

    /// Apply messages from worker threads.
    fn drain_events(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                ToUi::Probed { id, result } => {
                    if let Some(item) = self.item_mut(id) {
                        match result {
                            Ok(media) => {
                                item.media = Some(media);
                                item.status = Status::Ready;
                            }
                            Err(e) => item.status = Status::Unreadable(e),
                        }
                    }
                }
                ToUi::ItemStarted { id } => {
                    if let Some(item) = self.item_mut(id) {
                        item.status = Status::Running {
                            label: "starting".into(),
                            fraction: Some(0.0),
                        };
                    }
                }
                ToUi::ItemProgress {
                    id,
                    label,
                    fraction,
                } => {
                    if let Some(item) = self.item_mut(id) {
                        item.status = Status::Running { label, fraction };
                    }
                }
                ToUi::ItemDone { id, result } => {
                    if let Some(item) = self.item_mut(id) {
                        item.status = match result {
                            Ok(path) => Status::Done(path),
                            Err(e) => Status::Failed(e),
                        };
                    }
                }
                ToUi::Log(line) => self.push_log(line),
                ToUi::BatchFinished { message } => {
                    self.busy = None;
                    self.status_line = message;
                }
                ToUi::HwDetected(hw) => self.detected_hw = Some(hw),
                ToUi::FfmpegVersion(v) => {
                    self.ffmpeg_version = v.unwrap_or_else(|| "could not run ffmpeg".into());
                }
                ToUi::DownloadDone(result) => {
                    self.busy = None;
                    match result {
                        Ok(files) if files.is_empty() => {
                            self.status_line =
                                "Download finished, but yt-dlp reported no file.".into()
                        }
                        Ok(files) => {
                            self.status_line =
                                format!("Downloaded {} file(s); added to the list.", files.len());
                            self.add_files(files);
                        }
                        Err(e) => self.status_line = format!("Download failed: {e}"),
                    }
                }
            }
        }
    }

    /// Files dragged from Explorer onto the window.
    ///
    /// * Folders are searched recursively for media files (by extension).
    /// * Subtitle files (.srt/.ass/.ssa/.vtt) are attached to the selected file
    ///   for burn-in instead of being added as media.
    /// * Drops are accepted while a batch is running. New rows are not part of
    ///   the running batch; convert them afterwards.
    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if dropped.is_empty() {
            return;
        }

        let mut media = Vec::new();
        let mut subtitles = Vec::new();
        for path in dropped {
            if path.is_dir() {
                collect_media_files(&path, &mut media);
            } else if has_extension(&path, SUBTITLE_EXTENSIONS) {
                subtitles.push(path);
            } else {
                // Unknown extensions are still tried: ffprobe decides, and the row shows "Unreadable" if needed.
                media.push(path);
            }
        }

        let mut notes = Vec::new();
        if !media.is_empty() {
            let (added, skipped) = self.add_files(media);
            match (added, skipped) {
                (0, s) => notes.push(format!("Nothing added: {s} file(s) already in the list")),
                (a, 0) => notes.push(format!("Added {a} file(s)")),
                (a, s) => notes.push(format!("Added {a} file(s), {s} already in the list")),
            }
        }
        if let Some(sub) = subtitles.pop() {
            match self
                .selected
                .and_then(|id| self.items.iter_mut().find(|i| i.id == id))
            {
                Some(item) => {
                    notes.push(format!(
                        "Subtitles {} will be burned into {}",
                        sub.file_name().unwrap_or_default().to_string_lossy(),
                        item.name()
                    ));
                    item.edits.subtitles = Some(sub);
                }
                None => notes.push(
                    "To burn in subtitles, select a file first, then drop the subtitle file".into(),
                ),
            }
        }
        if notes.is_empty() {
            notes.push("No media files found in the dropped folder(s)".into());
        }
        self.status_line = notes.join(" · ");
        if self.busy == Some(Busy::Converting) {
            self.status_line
                .push_str(" (they are not part of the running batch)");
        }
    }

    /// While files are dragged over the window, dim it and say what a drop will do.
    fn drop_overlay(&self, ctx: &egui::Context) {
        let hovered = ctx.input(|i| i.raw.hovered_files.len());
        if hovered == 0 {
            return;
        }
        let screen = ctx.content_rect();
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::unique("drop_overlay"),
        ));
        painter.rect_filled(screen, 0.0, Color32::from_black_alpha(170));
        painter.rect_stroke(
            screen.shrink(12.0),
            12.0,
            egui::Stroke::new(3.0, ctx.global_style().visuals.selection.bg_fill),
            egui::StrokeKind::Inside,
        );
        let text = if hovered == 1 {
            "Drop to add this file or folder".to_string()
        } else {
            format!("Drop to add {hovered} files / folders")
        };
        painter.text(
            screen.center(),
            egui::Align2::CENTER_CENTER,
            text,
            egui::FontId::proportional(28.0),
            Color32::WHITE,
        );
    }

    // ------------------------------------------------------------------------
    // Layout
    // ------------------------------------------------------------------------

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let idle = self.busy.is_none();
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            if ui
                .add_enabled(idle, egui::Button::new("Add Files..."))
                .clicked()
                && let Some(files) = rfd::FileDialog::new()
                    .set_title("Add media files")
                    .add_filter("Media files", MEDIA_EXTENSIONS)
                    .add_filter("All files", &["*"])
                    .pick_files()
            {
                self.add_files(files);
            }
            if ui
                .add_enabled(idle, egui::Button::new("Add URL..."))
                .clicked()
            {
                self.download.open = true;
            }
            if ui
                .add_enabled(idle, egui::Button::new("Merge Checked..."))
                .on_hover_text(
                    "Join the checked files into one, without re-encoding (FFmpeg concat).",
                )
                .clicked()
            {
                self.start_merge();
            }
            ui.separator();
            if ui
                .add_enabled(idle, egui::Button::new("Remove Finished"))
                .clicked()
            {
                self.items.retain(|i| !matches!(i.status, Status::Done(_)));
            }
            if ui
                .add_enabled(idle, egui::Button::new("Clear List"))
                .clicked()
            {
                self.items.clear();
                self.selected = None;
            }
            ui.separator();
            zoom_controls(ui);

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(4.0);
                if self.busy.is_some() {
                    if ui
                        .button(RichText::new("Stop").strong().color(RED))
                        .clicked()
                    {
                        self.cancel.store(true, Ordering::Relaxed);
                        self.status_line = "Stopping ...".into();
                    }
                    ui.spinner();
                } else {
                    let ready = self.items.iter().any(|i| i.checked && i.convertible());
                    let button =
                        egui::Button::new(RichText::new("Convert Now").strong().size(16.0))
                            .min_size(egui::vec2(140.0, 30.0));
                    if ui.add_enabled(ready, button).clicked() {
                        self.start_convert();
                    }
                }
                if let Some(p) = self.current_profile() {
                    // Truncated ("...") when the window is narrow or zoomed in, instead of overlapping.
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("{}  ->  .{}", p.desc, p.file_ext)).weak(),
                        )
                        .truncate(),
                    );
                }
            });
        });
    }

    fn log_panel(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(&self.status_line).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("Clear log").clicked() {
                    self.log.clear();
                }
                if ui.small_button("Copy log").clicked() {
                    ui.ctx().copy_text(self.log.join("\n"));
                }
            });
        });
        ui.separator();
        // show_rows only lays out the visible lines, so thousands of lines stay cheap.
        let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
        egui::ScrollArea::vertical()
            .id_salt("log_scroll")
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show_rows(ui, row_height, self.log.len(), |ui, range| {
                for line in &self.log[range] {
                    ui.label(RichText::new(line).monospace().size(11.5));
                }
            });
    }

    /// Right side: profile picker, settings, output options.
    fn side_panel(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("side_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.heading("Output Profile");
                self.profile_picker(ui);
                ui.add_space(6.0);
                egui::CollapsingHeader::new(RichText::new("Settings").heading())
                    .default_open(true)
                    .show(ui, |ui| self.settings_editor(ui));
                ui.add_space(6.0);
                egui::CollapsingHeader::new(RichText::new("Output & Encoding").heading())
                    .default_open(true)
                    .show(ui, |ui| self.output_options(ui));
            });
    }

    fn profile_picker(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let current = self
                .db
                .categories
                .iter()
                .find(|c| c.name == self.category)
                .map(|c| c.desc.clone())
                .unwrap_or_else(|| "All Profiles".into());
            egui::ComboBox::from_id_salt("category")
                .selected_text(current)
                .width(170.0)
                .show_ui(ui, |ui| {
                    for c in &self.db.categories {
                        ui.selectable_value(&mut self.category, c.name.clone(), &c.desc);
                    }
                });
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("Search all profiles")
                    .desired_width(f32::INFINITY),
            );
        });

        let mut clicked: Option<String> = None;
        let needle = self.search.trim().to_lowercase();
        egui::ScrollArea::vertical()
            .id_salt("profile_list")
            .max_height(230.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                // A search covers every category; otherwise list the category's groups.
                let groups: Vec<_> = if needle.is_empty() {
                    self.db.groups_in_category(&self.category).collect()
                } else {
                    self.db.groups.iter().collect()
                };
                let mut shown = std::collections::HashSet::new();
                for group in groups {
                    let profiles: Vec<&Profile> = self
                        .db
                        .profiles_in_group(&group.name)
                        .filter(|p| {
                            needle.is_empty()
                                || [&p.name, &p.desc, &p.target_device]
                                    .iter()
                                    .any(|s| s.to_lowercase().contains(&needle))
                        })
                        // while searching, list each profile only once
                        .filter(|p| needle.is_empty() || shown.insert(p.name.clone()))
                        .collect();
                    if profiles.is_empty() {
                        continue;
                    }
                    ui.label(
                        RichText::new(&group.desc)
                            .strong()
                            .color(ui.visuals().strong_text_color()),
                    );
                    for p in profiles {
                        let text = format!("   {}", p.desc);
                        if ui
                            .selectable_label(self.profile == p.name, text)
                            .on_hover_text(format!(
                                "{}  ·  .{}  ·  {}",
                                p.name, p.file_ext, p.target_device
                            ))
                            .clicked()
                        {
                            clicked = Some(p.name.clone());
                        }
                    }
                }
            });
        if let Some(name) = clicked {
            self.select_profile(name);
        }
    }

    /// Generated from the profile's `<params>`: a drop-down per setting, plus a
    /// text box for settings marked `editable` in profiles.xml.
    fn settings_editor(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Quality:");
            ui.radio_value(&mut self.quality, None, "Profile default");
            ui.radio_value(&mut self.quality, Some(QualityLevel::High), "High");
            ui.radio_value(&mut self.quality, Some(QualityLevel::Low), "Low");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .small_button("Reset")
                    .on_hover_text("Discard your changes to this profile")
                    .clicked()
                {
                    self.overrides.clear();
                    self.text_buffers.clear();
                    self.quality = None;
                }
            });
        });

        let (profile, selection) = match self.resolve() {
            Ok(x) => x,
            Err(e) => {
                ui.colored_label(RED, e);
                return;
            }
        };

        egui::Grid::new("params")
            .num_columns(2)
            .striped(true)
            .spacing([10.0, 4.0])
            .show(ui, |ui| {
                for section in [Section::Video, Section::Audio, Section::Pic] {
                    let params: Vec<&Param> = profile
                        .params
                        .iter()
                        .filter(|p| p.section == section && p.visible)
                        .collect();
                    if params.is_empty() {
                        continue;
                    }
                    ui.label(RichText::new(section_title(section)).strong());
                    ui.end_row();
                    for param in params {
                        let label = ui.label(&param.label);
                        if let Some(desc) = param.desc.as_deref().filter(|d| !d.contains('_')) {
                            label.on_hover_text(desc);
                        }
                        let current = selection
                            .get(param.section, &param.key)
                            .unwrap_or("")
                            .to_string();
                        param_widget(
                            ui,
                            param,
                            &current,
                            &mut self.overrides,
                            &mut self.text_buffers,
                        );
                        ui.end_row();
                    }
                }
            });
        for w in &selection.warnings {
            ui.colored_label(YELLOW, w);
        }
    }

    fn output_options(&mut self, ui: &mut egui::Ui) {
        // Output folder
        let default_dir = self.current_profile().map(|p| self.output_dir_for(p));
        ui.label("Output folder:");
        ui.horizontal(|ui| {
            let shown = default_dir
                .as_ref()
                .map(|d| d.display().to_string())
                .unwrap_or_default();
            ui.add(egui::Label::new(RichText::new(shown).monospace().size(11.5)).truncate());
        });
        ui.horizontal(|ui| {
            if ui.button("Browse...").clicked()
                && let Some(dir) = rfd::FileDialog::new()
                    .set_title("Output folder")
                    .pick_folder()
            {
                self.out_dir = Some(dir);
            }
            if ui
                .add_enabled(self.out_dir.is_some(), egui::Button::new("Use default"))
                .on_hover_text("Videos\\Any Video Converter\\<profile folder>, like AVC")
                .clicked()
            {
                self.out_dir = None;
            }
            if ui.button("Open").clicked()
                && let Some(dir) = &default_dir
            {
                let _ = std::fs::create_dir_all(dir);
                open_in_explorer(dir, false);
            }
        });
        ui.checkbox(&mut self.overwrite, "Overwrite existing files")
            .on_hover_text("Off: write \"name (1).ext\" instead of replacing a file");

        ui.add_space(6.0);
        egui::Grid::new("encoding_opts").num_columns(2).spacing([10.0, 4.0]).show(ui, |ui| {
            ui.label("GPU encoder:");
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt("hw")
                    .selected_text(self.hw.label())
                    .width(210.0)
                    .show_ui(ui, |ui| {
                        for h in HwUi::ALL {
                            ui.selectable_value(&mut self.hw, h, h.label());
                        }
                    });
                if ui.add_enabled(self.busy.is_none(), egui::Button::new("Test")).clicked()
                    && let Some(tools) = self.tools() {
                        worker::detect_hw(tools.ffmpeg, self.notifier.clone());
                    }
            });
            ui.end_row();
            if let Some(hw) = self.detected_hw {
                ui.label("");
                let text = match hw {
                    HwEncoder::None => "No working GPU encoder found with this FFmpeg".to_string(),
                    other => format!("Detected: {other:?}"),
                };
                ui.label(RichText::new(text).weak());
                ui.end_row();
            }

            ui.label("Picture fit:");
            egui::ComboBox::from_id_salt("fit")
                .selected_text(fit_label(self.options.fit.mode))
                .show_ui(ui, |ui| {
                    for m in [AspectMode::KeepWidth, AspectMode::KeepHeight, AspectMode::Stretch] {
                        ui.selectable_value(&mut self.options.fit.mode, m, fit_label(m));
                    }
                });
            ui.end_row();
            ui.label("");
            ui.checkbox(&mut self.options.fit.exact_frame, "Pad/crop to exact frame size");
            ui.end_row();
            ui.label("");
            ui.checkbox(&mut self.options.fit.align16, "Align size to multiples of 16");
            ui.end_row();
            ui.label("");
            ui.checkbox(&mut self.options.faststart, "Web-optimized MP4 (faststart)");
            ui.end_row();

            ui.label("Threads:");
            ui.add(egui::DragValue::new(&mut self.options.threads).range(0..=64).suffix(" (0 = auto)"));
            ui.end_row();

            ui.label("x264 options:");
            let mut opts = self.options.x264opts.clone().unwrap_or_default();
            if ui.add(egui::TextEdit::singleline(&mut opts).hint_text("e.g. keyint=240").desired_width(200.0)).changed() {
                self.options.x264opts = (!opts.trim().is_empty()).then(|| opts.trim().to_string());
            }
            ui.end_row();

            ui.label("FFmpeg:");
            let mut changed = false;
            ui.vertical(|ui| {
                if let Some(tools) = self.tools() {
                    let source = if self.ffmpeg_override.is_some() {
                        "your choice".to_string()
                    } else {
                        format!("automatic: {}", tools.sources[0])
                    };
                    ui.add(egui::Label::new(RichText::new(tools.ffmpeg.display().to_string()).monospace().size(11.0)).truncate())
                        .on_hover_text(format!("ffprobe: {}", tools.ffprobe.display()));
                    ui.label(RichText::new(format!("version {}", self.ffmpeg_version)).size(11.5));
                    ui.label(RichText::new(source).small().weak());
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(self.busy.is_none(), egui::Button::new("Choose..."))
                        .on_hover_text("Use a different ffmpeg.exe. An ffprobe.exe in the same folder is used too.")
                        .clicked()
                        && let Some(f) = rfd::FileDialog::new()
                            .set_title("Choose ffmpeg.exe")
                            .add_filter("ffmpeg", &["exe"])
                            .pick_file()
                    {
                        self.ffmpeg_override = Some(f);
                        changed = true;
                    }
                    if ui
                        .add_enabled(self.ffmpeg_override.is_some() && self.busy.is_none(), egui::Button::new("Automatic"))
                        .on_hover_text("Go back to the automatically found FFmpeg (portable tools folder first)")
                        .clicked()
                    {
                        self.ffmpeg_override = None;
                        changed = true;
                    }
                });
            });
            if changed {
                self.refresh_ffmpeg_version();
            }
            ui.end_row();
        });
    }

    /// Central area: the file list.
    fn file_list(&mut self, ui: &mut egui::Ui) {
        if self.items.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new(
                        "Drag and drop video or audio files here\nor click \"Add Files...\"",
                    )
                    .size(20.0)
                    .weak(),
                );
            });
            return;
        }

        let idle = self.busy.is_none();
        let mut remove: Option<ItemId> = None;
        let mut select: Option<ItemId> = None;
        ui.horizontal(|ui| {
            let all = self.items.iter().all(|i| i.checked);
            let mut toggle = all;
            if ui.checkbox(&mut toggle, "All").changed() {
                self.items.iter_mut().for_each(|i| i.checked = toggle);
            }
            ui.label(RichText::new(format!("{} file(s)", self.items.len())).weak());
        });
        ui.separator();

        egui::ScrollArea::vertical()
            .id_salt("files")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for item in &mut self.items {
                    let is_selected = self.selected == Some(item.id);
                    let fill = if is_selected {
                        ui.visuals().selection.bg_fill.gamma_multiply(0.35)
                    } else {
                        ui.visuals().faint_bg_color
                    };
                    egui::Frame::group(ui.style()).fill(fill).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.add_enabled(idle, egui::Checkbox::without_text(&mut item.checked));
                            ui.vertical(|ui| {
                                let name = ui
                                    .selectable_label(
                                        is_selected,
                                        RichText::new(item.name()).strong(),
                                    )
                                    .on_hover_text(format!(
                                        "{}\nClick to edit (trim, crop, effects)",
                                        item.path.display()
                                    ));
                                if name.clicked() {
                                    select = Some(item.id);
                                }
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(media_summary(item.media.as_ref()))
                                            .small()
                                            .weak(),
                                    );
                                    if let Some(trim) = trim_summary(&item.edits) {
                                        ui.label(RichText::new(trim).small().color(YELLOW));
                                    }
                                });
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add_enabled(idle, egui::Button::new("Remove").small())
                                    .clicked()
                                {
                                    remove = Some(item.id);
                                }
                                status_widget(ui, &item.status);
                            });
                        });
                    });
                }
            });

        if let Some(id) = remove {
            self.items.retain(|i| i.id != id);
            if self.selected == Some(id) {
                self.selected = None;
            }
        }
        if let Some(id) = select {
            self.selected = if self.selected == Some(id) {
                None
            } else {
                Some(id)
            };
        }
    }

    /// Per-file edits for the selected row (AVC's Clip and Effect dialogs).
    fn edit_panel(&mut self, ui: &mut egui::Ui) {
        let Some(id) = self.selected else { return };
        let Some(index) = self.items.iter().position(|i| i.id == id) else {
            self.selected = None;
            return;
        };
        let mut apply_to_checked = false;
        let mut close = false;

        {
            let item = &mut self.items[index];
            let (src_w, src_h) = item
                .media
                .as_ref()
                .and_then(|m| m.video())
                .map_or((0, 0), |v| (v.width, v.height));
            let duration = item.media.as_ref().and_then(|m| m.duration).unwrap_or(0.0);

            ui.horizontal(|ui| {
                ui.heading(format!("Edit: {}", item.name()));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Close").clicked() {
                        close = true;
                    }
                    if ui.button("Apply to all checked").clicked() {
                        apply_to_checked = true;
                    }
                    if ui.button("Reset").clicked() {
                        item.edits = Edits::default();
                    }
                });
            });
            ui.separator();

            let e = &mut item.edits;
            // The three columns need about 960 points. With a narrow window or
            // a high zoom level they get a scrollbar instead of overlapping.
            egui::ScrollArea::both()
                .id_salt("edit_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_min_width(960.0);
                    ui.columns(3, |cols| {
                        // --- Clip: trim, audio track, subtitles
                        let ui = &mut cols[0];
                        ui.label(RichText::new("Clip").strong());
                        trim_editor(ui, e, duration);
                        ui.add_space(4.0);
                        if let Some(media) = &item.media {
                            let tracks: Vec<_> = media.audio_streams().collect();
                            if tracks.len() > 1 {
                                ui.horizontal(|ui| {
                                    ui.label("Audio track:");
                                    let label = |idx: Option<usize>| match idx {
                                        None => "First".to_string(),
                                        Some(i) => tracks
                                            .iter()
                                            .find(|t| t.index == i)
                                            .map(|t| {
                                                format!(
                                                    "#{i} {} {}",
                                                    t.codec,
                                                    t.language.as_deref().unwrap_or("")
                                                )
                                            })
                                            .unwrap_or_default(),
                                    };
                                    egui::ComboBox::from_id_salt("audio_track")
                                        .selected_text(label(e.audio_stream))
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(
                                                &mut e.audio_stream,
                                                None,
                                                label(None),
                                            );
                                            for t in &tracks {
                                                ui.selectable_value(
                                                    &mut e.audio_stream,
                                                    Some(t.index),
                                                    label(Some(t.index)),
                                                );
                                            }
                                        });
                                });
                            }
                        }
                        ui.horizontal(|ui| {
                            ui.label("Subtitles:");
                            let name = e
                                .subtitles
                                .as_ref()
                                .and_then(|p| p.file_name())
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| "none".into());
                            ui.label(RichText::new(name).weak());
                        });
                        ui.horizontal(|ui| {
                            if ui.small_button("Burn in file...").clicked()
                                && let Some(f) = rfd::FileDialog::new()
                                    .add_filter("Subtitles", &["srt", "ass", "ssa", "vtt"])
                                    .pick_file()
                            {
                                e.subtitles = Some(f);
                            }
                            if ui
                                .add_enabled(
                                    e.subtitles.is_some(),
                                    egui::Button::new("Remove").small(),
                                )
                                .clicked()
                            {
                                e.subtitles = None;
                            }
                        });

                        // --- Picture: crop, rotate, flip
                        let ui = &mut cols[1];
                        ui.label(RichText::new("Picture").strong());
                        let mut crop_on = e.picture.crop.is_some();
                        ui.checkbox(&mut crop_on, "Crop");
                        if crop_on {
                            let c = e.picture.crop.get_or_insert(Crop {
                                width: src_w,
                                height: src_h,
                                x: 0,
                                y: 0,
                            });
                            ui.horizontal(|ui| {
                                ui.label("Size");
                                ui.add(egui::DragValue::new(&mut c.width).range(2..=src_w.max(2)));
                                ui.label("x");
                                ui.add(egui::DragValue::new(&mut c.height).range(2..=src_h.max(2)));
                            });
                            ui.horizontal(|ui| {
                                ui.label("Offset");
                                ui.add(
                                    egui::DragValue::new(&mut c.x)
                                        .range(0..=src_w.saturating_sub(c.width)),
                                );
                                ui.label(",");
                                ui.add(
                                    egui::DragValue::new(&mut c.y)
                                        .range(0..=src_h.saturating_sub(c.height)),
                                );
                            });
                        } else {
                            e.picture.crop = None;
                        }
                        ui.horizontal(|ui| {
                            ui.label("Rotate:");
                            for (turns, text) in [(0u8, "0°"), (1, "90°"), (2, "180°"), (3, "270°")]
                            {
                                ui.selectable_value(&mut e.picture.rotate90, turns, text);
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut e.picture.hflip, "Flip horizontal");
                            ui.checkbox(&mut e.picture.vflip, "Flip vertical");
                        });

                        // --- Effects: colour and volume
                        let ui = &mut cols[2];
                        ui.label(RichText::new("Effects").strong());
                        // Shorter sliders leave room for the value box and the label.
                        ui.spacing_mut().slider_width = 110.0;
                        ui.add(
                            egui::Slider::new(&mut e.picture.brightness, -100..=100)
                                .text("Brightness"),
                        );
                        ui.add(
                            egui::Slider::new(&mut e.picture.contrast, -100..=100).text("Contrast"),
                        );
                        ui.add(
                            egui::Slider::new(&mut e.picture.saturation, -100..=100)
                                .text("Saturation"),
                        );
                        volume_editor(ui, &mut e.volume);
                    });
                });
        }

        if apply_to_checked {
            let edits = self.items[index].edits.clone();
            for item in self.items.iter_mut().filter(|i| i.checked) {
                item.edits = edits.clone();
            }
            self.status_line = "Edits copied to all checked files.".into();
        }
        if close {
            self.selected = None;
        }
    }

    fn download_window(&mut self, ctx: &egui::Context) {
        if !self.download.open {
            return;
        }
        let mut open = true;
        let mut start = false;
        egui::Window::new("Add URL (yt-dlp)")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .show(ctx, |ui| {
                let d = &mut self.download;
                ui.label("Video or playlist URL:");
                ui.add(
                    egui::TextEdit::singleline(&mut d.url)
                        .hint_text("https://...")
                        .desired_width(f32::INFINITY),
                );
                ui.checkbox(&mut d.subtitles, "Download all subtitles");
                ui.checkbox(&mut d.thumbnail, "Save thumbnail");
                ui.horizontal(|ui| {
                    ui.checkbox(&mut d.audio_only, "Audio only, as");
                    ui.add_enabled_ui(d.audio_only, |ui| {
                        egui::ComboBox::from_id_salt("dl_audio_fmt")
                            .selected_text(d.audio_format.clone())
                            .show_ui(ui, |ui| {
                                for f in ["mp3", "m4a", "opus", "wav", "flac"] {
                                    ui.selectable_value(&mut d.audio_format, f.to_string(), f);
                                }
                            });
                    });
                });
                ui.horizontal(|ui| {
                    ui.label("Proxy:");
                    ui.add(
                        egui::TextEdit::singleline(&mut d.proxy)
                            .hint_text("optional, e.g. http://host:port"),
                    );
                });
                ui.label(
                    RichText::new(format!(
                        "Saved to {}",
                        install::default_output_root().join("Downloads").display()
                    ))
                    .small()
                    .weak(),
                );
                ui.separator();
                let valid = d.url.trim().starts_with("http");
                if ui
                    .add_enabled(valid, egui::Button::new("Download"))
                    .clicked()
                {
                    start = true;
                }
            });
        if start {
            self.start_download();
        } else if !open {
            self.download.open = false;
        }
    }

    /// Shown when no AVC installation was found.
    fn setup_screen(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(80.0);
            ui.heading("Profile catalog (profiles.xml) not found");
            ui.add_space(8.0);
            if let Some(e) = &self.setup_error {
                ui.colored_label(RED, e);
            }
            ui.add_space(8.0);
            ui.label("Put profiles.xml in a \"data\" folder next to this program (scripts\\package.ps1 does this),");
            ui.label("or point to an Any Video Converter installation.");
            ui.add_space(12.0);
            if ui.button("Locate the AVC folder...").clicked()
                && let Some(dir) = rfd::FileDialog::new().set_title("Any Video Converter folder").pick_folder() {
                    self.manual_avc_dir = Some(dir.clone());
                    self.load_install(Some(dir));
                }
        });
    }
}

impl eframe::App for AvcApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain_events();

        if self.install.is_none() {
            egui::CentralPanel::default_margins().show(ui, |ui| self.setup_screen(ui));
            return;
        }
        self.handle_dropped_files(ui.ctx());
        handle_zoom_input(ui.ctx());
        self.zoom = ui.ctx().zoom_factor();

        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(4.0);
            self.toolbar(ui);
            ui.add_space(4.0);
        });
        egui::Panel::bottom("log")
            .resizable(true)
            .default_size(150.0)
            .min_size(60.0)
            .show(ui, |ui| self.log_panel(ui));
        egui::Panel::right("side")
            .resizable(true)
            .default_size(430.0)
            .min_size(340.0)
            .show(ui, |ui| self.side_panel(ui));
        if self.selected.is_some() {
            egui::Panel::bottom("editor")
                .resizable(true)
                .default_size(210.0)
                .show(ui, |ui| self.edit_panel(ui));
        }
        egui::CentralPanel::default_margins().show(ui, |ui| self.file_list(ui));

        let ctx = ui.ctx().clone();
        self.download_window(&ctx);
        self.drop_overlay(&ctx);
    }

    /// Remember a few choices between sessions.
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        storage.set_string(KEY_PROFILE, self.profile.clone());
        storage.set_string(KEY_ZOOM, format!("{:.2}", self.zoom));
        storage.set_string(KEY_CATEGORY, self.category.clone());
        // Only a hand-picked AVC folder is remembered; otherwise the automatic
        // search runs again, so a portable copy keeps using its own data folder.
        storage.set_string(
            KEY_AVC_DIR,
            self.manual_avc_dir
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        );
        storage.set_string(
            KEY_OUT_DIR,
            self.out_dir
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        );
        storage.set_string(
            KEY_FFMPEG,
            self.ffmpeg_override
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        );
    }
}

// ----------------------------------------------------------------------------
// Small widgets and helpers
// ----------------------------------------------------------------------------

/// One setting row: a drop-down of the profile's values. Settings marked
/// `editable` in profiles.xml also get a text box, checked with the same rules
/// as the CLI's `--set` (`settings::validate_override`).
fn param_widget(
    ui: &mut egui::Ui,
    param: &Param,
    current: &str,
    overrides: &mut BTreeMap<String, String>,
    buffers: &mut BTreeMap<String, String>,
) {
    let key = param.qualified_key();
    if param.readonly || (param.values.len() <= 1 && !param.editable) {
        ui.label(RichText::new(current).weak());
        return;
    }
    ui.horizontal(|ui| {
        let mut chosen = current.to_string();
        egui::ComboBox::from_id_salt(key.as_str())
            .selected_text(current)
            .width(if param.editable { 110.0 } else { 170.0 })
            .show_ui(ui, |ui| {
                for v in &param.values {
                    ui.selectable_value(&mut chosen, v.clone(), v);
                }
            });
        if chosen != current {
            overrides.insert(key.clone(), chosen);
            buffers.remove(&key);
        }

        if param.editable {
            let buf = buffers
                .entry(key.clone())
                .or_insert_with(|| current.to_string());
            let response = ui.add(egui::TextEdit::singleline(buf).desired_width(80.0));
            // When the user is not typing, mirror the resolved value (e.g. after a preset change).
            if !response.has_focus() && !response.changed() {
                *buf = current.to_string();
            }
            match settings::validate_override(param, buf) {
                Ok(()) if response.changed() && !buf.is_empty() => {
                    overrides.insert(key.clone(), buf.clone());
                }
                Err(e) if response.has_focus() => {
                    ui.colored_label(RED, "invalid")
                        .on_hover_text(format!("{e:#}"));
                }
                _ => {}
            }
        }
    });
}

/// Status column of a file row.
fn status_widget(ui: &mut egui::Ui, status: &Status) {
    match status {
        Status::Probing => {
            ui.spinner();
        }
        Status::Ready => {
            ui.label(RichText::new("Ready").weak());
        }
        Status::Unreadable(e) => {
            ui.colored_label(RED, "Unreadable").on_hover_text(e);
        }
        Status::Queued => {
            ui.label("Queued");
        }
        Status::Running { label, fraction } => {
            let bar = match fraction {
                Some(f) => egui::ProgressBar::new(*f).text(format!("{label}  {:.0}%", f * 100.0)),
                None => egui::ProgressBar::new(0.0)
                    .text(label.clone())
                    .animate(true),
            };
            ui.add(bar.desired_width(200.0));
        }
        Status::Done(path) => {
            if ui
                .small_button("Show")
                .on_hover_text(path.display().to_string())
                .clicked()
            {
                open_in_explorer(path, true);
            }
            ui.colored_label(GREEN, "Done");
        }
        Status::Failed(e) => {
            ui.colored_label(RED, "Failed").on_hover_text(e);
        }
    }
}

/// "1920x800 h264 · aac · 1:40:07" style summary.
fn media_summary(media: Option<&MediaInfo>) -> String {
    let Some(m) = media else {
        return "reading ...".into();
    };
    let mut parts = Vec::new();
    if let Some(v) = m.video() {
        parts.push(format!("{}x{} {}", v.width, v.height, v.codec));
    }
    let audio: Vec<String> = m.audio_streams().map(|a| a.codec.clone()).collect();
    if !audio.is_empty() {
        parts.push(audio.join("+"));
    }
    if let Some(d) = m.duration {
        parts.push(format_hms(d));
    }
    if let Some(b) = m.bit_rate {
        parts.push(format!("{} kb/s", b / 1000));
    }
    parts.join("  ·  ")
}

/// "Trim 0:00:10.000 - 0:00:25.500" for the file row, or `None` when not trimmed.
fn trim_summary(edits: &Edits) -> Option<String> {
    let fmt = |t: Option<f64>, empty: &str| t.map_or(empty.to_string(), format_timestamp);
    (edits.start.is_some() || edits.end.is_some()).then(|| {
        format!(
            "Trim {} - {}",
            fmt(edits.start, "start"),
            fmt(edits.end, "end")
        )
    })
}

/// Start/end trim controls (AVC's Clip dialog).
///
/// Both points are positions in the *source* file. Unchecked Start means "from
/// the beginning" and unchecked End means "to the end". `duration` is the
/// probed source length (0 when unknown).
fn trim_editor(ui: &mut egui::Ui, edits: &mut Edits, duration: f64) {
    // Unknown duration: still allow typing times, up to 24 h.
    let max = if duration > 0.0 {
        duration
    } else {
        24.0 * 3600.0
    };

    trim_point(ui, "Start", &mut edits.start, 0.0, max);
    trim_point(ui, "End", &mut edits.end, max, max);

    let start = edits.start.unwrap_or(0.0);
    match edits.validate_trim((duration > 0.0).then_some(duration)) {
        Err(e) => {
            ui.colored_label(RED, format!("{e:#}"));
        }
        Ok(()) if edits.start.is_some() || edits.end.is_some() => {
            let end = edits.end.unwrap_or(duration);
            if duration > 0.0 || edits.end.is_some() {
                ui.label(
                    RichText::new(format!("Output length: {}", format_timestamp(end - start)))
                        .weak(),
                );
            }
        }
        Ok(()) => {
            ui.label(RichText::new("Whole file (no trim)").weak());
        }
    }
}

/// One trim point: checkbox, a time box, and a slider over the whole file.
///
/// The time box is an egui `DragValue` with a custom formatter and parser:
/// it shows `H:MM:SS.mmm`, accepts typed `H:MM:SS.mmm`, `MM:SS` or seconds
/// (`cmdline::parse_timestamp`), and can be dragged sideways to adjust it.
fn trim_point(ui: &mut egui::Ui, label: &str, value: &mut Option<f64>, default: f64, max: f64) {
    let mut on = value.is_some();
    let mut secs = value.unwrap_or(default).clamp(0.0, max);
    ui.horizontal(|ui| {
        ui.add_sized([58.0, 18.0], egui::Checkbox::new(&mut on, label));
        ui.add_enabled(
            on,
            egui::DragValue::new(&mut secs)
                .range(0.0..=max)
                .speed(0.1)
                .custom_formatter(|n, _| format_timestamp(n))
                .custom_parser(|s| parse_timestamp(s).ok()),
        )
        .on_hover_text("Type H:MM:SS.mmm, MM:SS or seconds, or drag sideways");
    });
    ui.add_enabled_ui(on, |ui| {
        ui.spacing_mut().slider_width = (ui.available_width() - 8.0).max(60.0);
        ui.add(egui::Slider::new(&mut secs, 0.0..=max).show_value(false));
    });
    *value = on.then_some(secs);
}

/// Volume: unchanged, a gain factor, or a dB change (the two forms AVC emits).
fn volume_editor(ui: &mut egui::Ui, volume: &mut Volume) {
    ui.horizontal(|ui| {
        ui.label("Volume:");
        let mode = match volume {
            Volume::Unchanged => 0,
            Volume::Gain(_) => 1,
            Volume::Decibels(_) => 2,
        };
        let mut new_mode = mode;
        egui::ComboBox::from_id_salt("volume_mode")
            .selected_text(["Unchanged", "Gain x", "Change dB"][mode])
            .width(100.0)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut new_mode, 0, "Unchanged");
                ui.selectable_value(&mut new_mode, 1, "Gain x");
                ui.selectable_value(&mut new_mode, 2, "Change dB");
            });
        if new_mode != mode {
            *volume = match new_mode {
                1 => Volume::Gain(1.0),
                2 => Volume::Decibels(0),
                _ => Volume::Unchanged,
            };
        }
        match volume {
            Volume::Gain(g) => {
                ui.add(egui::DragValue::new(g).range(0.0..=10.0).speed(0.05));
            }
            Volume::Decibels(db) => {
                ui.add(egui::DragValue::new(db).range(-60..=30).suffix(" dB"));
            }
            Volume::Unchanged => {}
        }
    });
}

fn section_title(section: Section) -> &'static str {
    match section {
        Section::Video => "Video",
        Section::Audio => "Audio",
        Section::Pic => "Picture sequence",
    }
}

fn fit_label(mode: AspectMode) -> &'static str {
    match mode {
        AspectMode::KeepWidth => "Keep aspect (fit width)",
        AspectMode::KeepHeight => "Keep aspect (fit height)",
        AspectMode::Stretch => "Stretch to frame",
    }
}

/// Open Explorer at a folder, or with a file selected.
fn open_in_explorer(path: &Path, select_file: bool) {
    let mut cmd = std::process::Command::new("explorer");
    if select_file {
        cmd.arg(format!("/select,{}", path.display()));
    } else {
        cmd.arg(path);
    }
    let _ = cmd.spawn();
}

/// Case-insensitive extension check.
fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .is_some_and(|e| extensions.contains(&e.as_str()))
}

/// Recursively collect media files (by [`MEDIA_EXTENSIONS`]) from a dropped folder, sorted by path.
fn collect_media_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(d) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if has_extension(&path, MEDIA_EXTENSIONS) {
                found.push(path);
            }
        }
    }
    found.sort();
    out.extend(found);
}

/// Zoom limits and step for the whole UI (egui's `zoom_factor`; 1.0 = 100%).
const ZOOM_MIN: f32 = 0.5;
const ZOOM_MAX: f32 = 3.0;
const ZOOM_STEP: f32 = 0.1;

/// Toolbar zoom widget: `-  110%  +`. Clicking the percentage resets to 100%.
fn zoom_controls(ui: &mut egui::Ui) {
    let ctx = ui.ctx().clone();
    let zoom = ctx.zoom_factor();
    let hint = "Zoom: Ctrl + mouse wheel, Ctrl + / Ctrl -, Ctrl + 0 to reset";
    if ui
        .add_enabled(zoom > ZOOM_MIN + 0.001, egui::Button::new(" - ").small())
        .on_hover_text(hint)
        .clicked()
    {
        set_zoom(&ctx, zoom - ZOOM_STEP);
    }
    if ui
        .add(
            egui::Button::new(format!("{:.0}%", zoom * 100.0))
                .small()
                .frame(false),
        )
        .on_hover_text(format!(
            "{hint}
Click to reset to 100%"
        ))
        .clicked()
    {
        set_zoom(&ctx, 1.0);
    }
    if ui
        .add_enabled(zoom < ZOOM_MAX - 0.001, egui::Button::new(" + ").small())
        .on_hover_text(hint)
        .clicked()
    {
        set_zoom(&ctx, zoom + ZOOM_STEP);
    }
}

/// Clamp, round to whole percent, and apply a zoom factor.
fn set_zoom(ctx: &egui::Context, zoom: f32) {
    let zoom = (zoom.clamp(ZOOM_MIN, ZOOM_MAX) * 100.0).round() / 100.0;
    ctx.set_zoom_factor(zoom);
}

/// Keyboard and mouse zoom:
/// * Ctrl + mouse wheel (or touchpad pinch): smooth zoom;
/// * Ctrl + `+` / Ctrl + `=`: zoom in; Ctrl + `-`: zoom out; Ctrl + `0`: reset to 100%.
///
/// egui's built-in keyboard zoom is switched off in [`AvcApp::new`] so the
/// limits and steps here apply consistently.
fn handle_zoom_input(ctx: &egui::Context) {
    use egui::gui_zoom::kb_shortcuts::{ZOOM_IN, ZOOM_IN_SECONDARY, ZOOM_OUT, ZOOM_RESET};
    let current = ctx.zoom_factor();
    let (wheel, reset, zoom_in, zoom_out) = ctx.input_mut(|i| {
        (
            i.zoom_delta(),
            i.consume_shortcut(&ZOOM_RESET),
            i.consume_shortcut(&ZOOM_IN) || i.consume_shortcut(&ZOOM_IN_SECONDARY),
            i.consume_shortcut(&ZOOM_OUT),
        )
    });
    if reset {
        set_zoom(ctx, 1.0);
    } else if zoom_in {
        set_zoom(ctx, current + ZOOM_STEP);
    } else if zoom_out {
        set_zoom(ctx, current - ZOOM_STEP);
    } else if (wheel - 1.0).abs() > f32::EPSILON {
        // Damped with a square root so one wheel notch is a gentle step (about 5%);
        // the keyboard shortcuts move in 10% steps.
        set_zoom(ctx, current * wheel.sqrt());
    }
}

/// First choice for a new user: a common MP4 profile, otherwise the first one.
fn default_profile(db: &ProfileDb) -> String {
    db.profiles_in_group("general_v")
        .find(|p| p.file_ext == "mp4")
        .or_else(|| db.profiles.first())
        .map(|p| p.name.clone())
        .unwrap_or_default()
}
