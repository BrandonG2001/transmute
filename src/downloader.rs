//! Online video download through yt-dlp (AVC's "Add URL(s)" feature).
//!
//! RE NOTE: avcdownloader.dll contains the RTTI names `CCmdYoutubeDL` and
//! `CYoutubeDLOpts`, plus these option strings (found by scanning the DLL's
//! ASCII/UTF-16 strings):
//!
//! ```text
//! yt-dlp.exe   --no-check-certificate   --ffmpeg-location   --proxy
//! --username   --password   --write-thumbnail   --all-subs   --audio-format
//! %s\%%(extractor)s-%%(id)s-%%(autonumber)s.%%(ext)s       <- output template
//! \[ffmpeg\]\s+Destination:\s+(.*)                         <- regex for the final file
//! ```
//!
//! AVC stores downloads under `%APPDATA%\Anvsoft\Common\Youtube` with names like
//! `youtube-<id>-00001.webm`, which is that output template applied.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::cmdline::display_command;
use crate::install::Install;
use crate::process::{command, spawn_line_reader};

/// Options for one download.
#[derive(Debug, Clone, Default)]
pub struct DownloadRequest {
    pub url: String,
    pub out_dir: PathBuf,
    pub proxy: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    /// `--all-subs` (newer yt-dlp versions prefer `--sub-langs all --write-subs`;
    /// the old spelling still works and is the one AVC uses).
    pub subtitles: bool,
    /// `--write-thumbnail`.
    pub thumbnail: bool,
    /// Extract audio only, in this format (`mp3`, `m4a`, ...): `-x --audio-format <fmt>`.
    pub audio_format: Option<String>,
}

/// The output template AVC uses (with `%%` already turned into `%`).
pub const OUTPUT_TEMPLATE: &str = "%(extractor)s-%(id)s-%(autonumber)s.%(ext)s";

/// Build yt-dlp arguments from a request.
pub fn build_args(install: &Install, req: &DownloadRequest) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "--no-check-certificate".into(),
        // Let yt-dlp merge/convert with the same FFmpeg this program uses.
        "--ffmpeg-location".into(),
        install
            .ffmpeg_dir()
            .unwrap_or_else(|| install.ffmpeg.clone())
            .display()
            .to_string(),
        "-o".into(),
        req.out_dir.join(OUTPUT_TEMPLATE).display().to_string(),
        // One progress update per line, so it can be read line by line.
        "--newline".into(),
    ];
    if let Some(p) = &req.proxy {
        args.extend(["--proxy".into(), p.clone()]);
    }
    if let Some(u) = &req.username {
        args.extend(["--username".into(), u.clone()]);
    }
    if let Some(p) = &req.password {
        args.extend(["--password".into(), p.clone()]);
    }
    if req.thumbnail {
        args.push("--write-thumbnail".into());
    }
    if req.subtitles {
        args.push("--all-subs".into());
    }
    if let Some(fmt) = &req.audio_format {
        args.extend(["-x".into(), "--audio-format".into(), fmt.clone()]);
    }
    args.push(req.url.clone());
    args
}

/// The command line with the password replaced by `******` (safe to log).
pub fn display_args(install: &Install, req: &DownloadRequest) -> String {
    let shown: Vec<String> = build_args(install, req)
        .iter()
        .scan(false, |hide_next, a| {
            let out = if *hide_next {
                "******".to_string()
            } else {
                a.clone()
            };
            *hide_next = a == "--password";
            Some(out)
        })
        .collect();
    display_command(&install.yt_dlp, &shown)
}

/// CLI front-end: print the command and yt-dlp's output, then return the files.
pub fn download(install: &Install, req: &DownloadRequest, dry_run: bool) -> Result<Vec<PathBuf>> {
    println!("  $ {}", display_args(install, req));
    if dry_run {
        return Ok(vec![]);
    }
    download_with(install, req, None, &mut |line| println!("    {line}"))
}

/// Run yt-dlp, pass every output line to `on_line`, and return the final media
/// files it reports. Setting `cancel` to true kills yt-dlp.
pub fn download_with(
    install: &Install,
    req: &DownloadRequest,
    cancel: Option<&AtomicBool>,
    on_line: &mut dyn FnMut(&str),
) -> Result<Vec<PathBuf>> {
    std::fs::create_dir_all(&req.out_dir)
        .with_context(|| format!("creating {}", req.out_dir.display()))?;

    let mut child = command(&install.yt_dlp)
        .args(build_args(install, req))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {}", install.yt_dlp.display()))?;
    let pipes: Vec<Box<dyn Read + Send>> = vec![
        Box::new(child.stdout.take().expect("piped")),
        Box::new(child.stderr.take().expect("piped")),
    ];
    let lines = spawn_line_reader(pipes);

    let mut files = Vec::new();
    loop {
        match lines.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                on_line(&line);
                if let Some(path) = destination_from_line(&line) {
                    record(&mut files, path);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            let _ = child.kill();
            let _ = child.wait();
            bail!(crate::runner::CANCELLED);
        }
    }
    let status = child.wait()?;
    if !status.success() {
        bail!("yt-dlp exited with {status}");
    }
    // Drop intermediate files that were merged or converted and no longer exist.
    files.retain(|p| p.is_file());
    Ok(files)
}

/// Remember a reported file. A newer report for the same item replaces the older one.
fn record(files: &mut Vec<PathBuf>, path: PathBuf) {
    let stem = |p: &Path| {
        p.file_stem().map(|s| {
            s.to_string_lossy()
                .split('.')
                .next()
                .unwrap_or("")
                .to_string()
        })
    };
    if let Some(last) = files.last_mut()
        && stem(last) == stem(&path)
    {
        *last = path;
        return;
    }
    files.push(path);
}

/// Pull the output path out of a yt-dlp status line.
///
/// Handled forms:
/// * `[download] Destination: <path>`
/// * `[ffmpeg] Destination: <path>` (the regex AVC uses)
/// * `[ExtractAudio] Destination: <path>`
/// * `[Merger] Merging formats into "<path>"`
/// * `[download] <path> has already been downloaded`
pub fn destination_from_line(line: &str) -> Option<PathBuf> {
    let line = line.trim();
    for tag in ["[download]", "[ffmpeg]", "[ExtractAudio]"] {
        if let Some(rest) = line.strip_prefix(tag) {
            let rest = rest.trim();
            if let Some(p) = rest.strip_prefix("Destination:") {
                return Some(PathBuf::from(p.trim()));
            }
            if let Some(p) = rest.strip_suffix("has already been downloaded") {
                return Some(PathBuf::from(p.trim()));
            }
        }
    }
    if let Some(rest) = line.strip_prefix("[Merger] Merging formats into") {
        return Some(PathBuf::from(rest.trim().trim_matches('"')));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_destinations() {
        assert_eq!(
            destination_from_line("[download] Destination: C:\\x\\youtube-abc-00001.f313.webm"),
            Some(PathBuf::from("C:\\x\\youtube-abc-00001.f313.webm"))
        );
        assert_eq!(
            destination_from_line(
                "[Merger] Merging formats into \"C:\\x\\youtube-abc-00001.webm\""
            ),
            Some(PathBuf::from("C:\\x\\youtube-abc-00001.webm"))
        );
        assert_eq!(destination_from_line("[download]  12.3% of 10MiB"), None);
    }

    #[test]
    fn merged_file_replaces_parts() {
        let mut v = Vec::new();
        record(&mut v, PathBuf::from("youtube-abc-00001.f313.webm"));
        record(&mut v, PathBuf::from("youtube-abc-00001.f251.webm"));
        record(&mut v, PathBuf::from("youtube-abc-00001.webm"));
        assert_eq!(v, vec![PathBuf::from("youtube-abc-00001.webm")]);
    }
}
