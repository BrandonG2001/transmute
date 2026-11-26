//! Background work for the GUI.
//!
//! The UI thread must never block, because each frame has to be drawn within a
//! few milliseconds. Anything that runs an external tool (ffprobe, ffmpeg,
//! yt-dlp) therefore runs on a worker thread and reports back by sending
//! [`ToUi`] messages over a channel. [`Notifier::send`] also wakes the UI
//! (`request_repaint`), so the window updates as soon as a message arrives
//! rather than on the next mouse movement.
//!
//! This mirrors AVC's design: `CFFmpegCmd::threadMain` (named in avc.log) runs
//! each FFmpeg process on its own thread and posts progress to the window.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;

use eframe::egui;

use transmute::cmdline::{self, Edits, GlobalOptions, JobRequest};
use transmute::downloader::{self, DownloadRequest};
use transmute::encoders::{self, EncoderSet, HwEncoder};
use transmute::install::Install;
use transmute::media::{self, MediaInfo};
use transmute::profile::Profile;
use transmute::runner::{self, RunEvent};
use transmute::settings::EncodeSettings;

/// Identifies a row in the file list. It stays the same when rows are removed or reordered.
pub type ItemId = u64;

/// Messages from worker threads to the UI.
pub enum ToUi {
    /// ffprobe finished for a newly added file.
    Probed {
        id: ItemId,
        result: Result<MediaInfo, String>,
    },
    /// A conversion of this item has started and will write `output`.
    ItemStarted { id: ItemId },
    /// FFmpeg status update for an item.
    ItemProgress {
        id: ItemId,
        label: String,
        fraction: Option<f32>,
    },
    /// The item finished (output path) or failed (message).
    ItemDone {
        id: ItemId,
        result: Result<PathBuf, String>,
    },
    /// A line for the log panel.
    Log(String),
    /// A convert, merge or download batch is over. The message goes to the status bar.
    BatchFinished { message: String },
    /// Result of GPU encoder detection.
    HwDetected(HwEncoder),
    /// Version of the FFmpeg in use (`None` if it could not be run).
    FfmpegVersion(Option<String>),
    /// yt-dlp finished; on success, the downloaded files are added to the list.
    DownloadDone(Result<Vec<PathBuf>, String>),
}

/// A cloneable sender that also wakes the UI thread.
#[derive(Clone)]
pub struct Notifier {
    tx: Sender<ToUi>,
    ctx: egui::Context,
}

impl Notifier {
    pub fn new(tx: Sender<ToUi>, ctx: egui::Context) -> Self {
        Notifier { tx, ctx }
    }

    pub fn send(&self, msg: ToUi) {
        // The UI only goes away when the app closes, so a failed send is harmless.
        let _ = self.tx.send(msg);
        self.ctx.request_repaint();
    }

    fn log(&self, line: impl Into<String>) {
        self.send(ToUi::Log(line.into()));
    }
}

/// How the GPU encoder is chosen for H.264/H.265 profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwChoice {
    /// Always use libx264 / libx265.
    Software,
    /// Probe NVENC > AMF > QSV when the batch starts (AVC's own behaviour).
    Auto,
    /// Use this encoder without probing.
    Fixed(HwEncoder),
}

/// Probe files one after another and report each result.
pub fn probe_files(ffprobe: PathBuf, files: Vec<(ItemId, PathBuf)>, n: Notifier) {
    std::thread::spawn(move || {
        for (id, path) in files {
            let result = media::probe(&ffprobe, &path).map_err(|e| format!("{e:#}"));
            n.send(ToUi::Probed { id, result });
        }
    });
}

/// Read the FFmpeg version without blocking the UI. Starting a 200 MB static
/// build can take a moment the first time.
pub fn ffmpeg_version(ffmpeg: PathBuf, n: Notifier) {
    std::thread::spawn(move || n.send(ToUi::FfmpegVersion(encoders::tool_version(&ffmpeg))));
}

/// Run GPU encoder detection without blocking the UI.
pub fn detect_hw(ffmpeg: PathBuf, n: Notifier) {
    std::thread::spawn(move || {
        n.log(format!(
            "Testing GPU encoders with {} ...",
            ffmpeg.display()
        ));
        let hw = encoders::detect_hw(&ffmpeg);
        n.log(format!("GPU encoder: {hw:?}"));
        n.send(ToUi::HwDetected(hw));
    });
}

/// One file to convert, with everything copied out of the UI state.
pub struct ConvertItem {
    pub id: ItemId,
    pub input: PathBuf,
    pub media: MediaInfo,
    pub edits: Edits,
}

/// A whole "Convert Now" press. Every field is owned, so the worker thread does
/// not share any state with the UI.
pub struct ConvertBatch {
    /// Tools to use; already includes any user-chosen FFmpeg (`Install::with_ffmpeg`).
    pub install: Install,
    pub profile: Profile,
    pub settings: EncodeSettings,
    pub options: GlobalOptions,
    pub hw: HwChoice,
    pub out_dir: PathBuf,
    pub overwrite: bool,
    pub items: Vec<ConvertItem>,
}

/// Convert every item in order. Failures do not stop the batch; cancelling does.
pub fn convert(batch: ConvertBatch, cancel: Arc<AtomicBool>, n: Notifier) {
    std::thread::spawn(move || {
        let b = batch;
        let encoders = EncoderSet::query(&b.install.ffmpeg);
        let hw = match b.hw {
            HwChoice::Software => HwEncoder::None,
            HwChoice::Fixed(h) => h,
            HwChoice::Auto => {
                let h = encoders::detect_hw(&b.install.ffmpeg);
                n.log(format!("GPU encoder (auto): {h:?}"));
                n.send(ToUi::HwDetected(h));
                h
            }
        };
        if let Err(e) = std::fs::create_dir_all(&b.out_dir) {
            n.send(ToUi::BatchFinished {
                message: format!("Cannot create {}: {e}", b.out_dir.display()),
            });
            return;
        }

        let (mut ok, mut failed) = (0, 0);
        for item in &b.items {
            if cancel.load(Ordering::Relaxed) {
                n.send(ToUi::ItemDone {
                    id: item.id,
                    result: Err(runner::CANCELLED.into()),
                });
                continue;
            }
            n.send(ToUi::ItemStarted { id: item.id });
            n.log(format!(
                "--- {} -> {}",
                item.input.display(),
                b.profile.name
            ));

            let result = (|| -> anyhow::Result<PathBuf> {
                let output =
                    cmdline::output_path(&item.input, &b.out_dir, &b.profile.file_ext, b.overwrite);
                let req = JobRequest {
                    profile: &b.profile,
                    settings: &b.settings,
                    media: &item.media,
                    input: &item.input,
                    output: &output,
                    edits: &item.edits,
                    options: &b.options,
                    hw,
                    encoders: &encoders,
                };
                let job = cmdline::build_job(&req)?;
                runner::run_job_with(&b.install, &job, Some(&cancel), &mut |ev| {
                    forward_run_event(&n, item.id, ev)
                })?;
                Ok(job.output)
            })();

            match &result {
                Ok(_) => ok += 1,
                Err(e) => {
                    failed += 1;
                    n.log(format!("FAILED: {e:#}"));
                }
            }
            n.send(ToUi::ItemDone {
                id: item.id,
                result: result.map_err(|e| format!("{e:#}")),
            });
        }

        let message = if cancel.load(Ordering::Relaxed) {
            format!("Stopped. {ok} converted, {failed} failed or cancelled.")
        } else {
            format!(
                "Finished: {ok} converted, {failed} failed. Output: {}",
                b.out_dir.display()
            )
        };
        n.send(ToUi::BatchFinished { message });
    });
}

/// Translate runner events into UI messages for one item.
fn forward_run_event(n: &Notifier, id: ItemId, ev: RunEvent) {
    match ev {
        RunEvent::StepStarted { command, .. } => n.log(format!("$ {command}")),
        RunEvent::Progress {
            label, fraction, ..
        } => n.send(ToUi::ItemProgress {
            id,
            label: label.to_string(),
            fraction: fraction.map(|f| f as f32),
        }),
        RunEvent::Output(line) => n.log(line),
        RunEvent::StepFinished { .. } => {}
    }
}

/// Join files without re-encoding.
pub fn merge(
    install: Install,
    inputs: Vec<PathBuf>,
    output: PathBuf,
    cancel: Arc<AtomicBool>,
    n: Notifier,
) {
    std::thread::spawn(move || {
        let result = (|| -> anyhow::Result<()> {
            let (list, job) = cmdline::prepare_merge(&inputs, &output, true)?;
            n.log(format!("concat list:\n{}", list.trim_end()));
            runner::run_job_with(&install, &job, Some(&cancel), &mut |ev| {
                if let RunEvent::StepStarted { command, .. } = ev {
                    n.log(format!("$ {command}"));
                } else if let RunEvent::Output(line) = ev {
                    n.log(line);
                }
            })
        })();
        let message = match result {
            Ok(()) => format!("Merged into {}", output.display()),
            Err(e) => format!("Merge failed: {e:#}"),
        };
        n.log(message.clone());
        n.send(ToUi::BatchFinished { message });
    });
}

/// Download with yt-dlp and report the files.
pub fn download(install: Install, req: DownloadRequest, cancel: Arc<AtomicBool>, n: Notifier) {
    std::thread::spawn(move || {
        n.log(format!("$ {}", downloader::display_args(&install, &req)));
        let result =
            downloader::download_with(&install, &req, Some(&cancel), &mut |line| n.log(line))
                .map_err(|e| format!("{e:#}"));
        n.send(ToUi::DownloadDone(result));
    });
}
