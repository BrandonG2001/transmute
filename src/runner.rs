//! Running jobs: spawn the tools, report progress, check exit codes, cancel.
//!
//! RE NOTE: AVC's equivalent is the `CFFmpegCmd` class. avc.log shows it in
//! three places:
//! * `CFFmpegCmd::threadMain : "<ffmpeg.exe>" <args>` when a process is started;
//! * `ffmpeg.error : <stderr line>` for every line FFmpeg prints;
//! * `CFFmpegCmd::GetExitCode : Command exited with 0.` when it finishes.
//!
//! Progress comes from FFmpeg's normal status line on stderr
//! (`frame=  123 fps= 45 ... time=00:01:02.50 bitrate=... speed=1.9x`). The format
//! strings for that line are visible in the FFmpeg code embedded in avctranscode.dll.
//!
//! The core function, [`run_job_with`], reports through a callback
//! ([`RunEvent`]) and can be cancelled through an `AtomicBool`. The CLI uses it
//! via [`run_job`], which prints to the terminal. The GUI uses it directly from
//! a worker thread and forwards the events to the window.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::cmdline::{Job, Step, Tool, display_command};
use crate::install::Install;
use crate::process::{command, spawn_line_reader};

/// Something that happened while a job was running.
#[derive(Debug, Clone)]
pub enum RunEvent<'a> {
    /// A process is about to start. `command` is the full command line (for logs).
    StepStarted { label: &'a str, command: String },
    /// A status update from FFmpeg.
    Progress {
        label: &'a str,
        /// 0.0..=1.0 when the output duration is known.
        fraction: Option<f64>,
        /// Output position in seconds.
        time: f64,
        /// FFmpeg's `speed=` field, e.g. `4.1x`.
        speed: &'a str,
    },
    /// Any other output line (stream info, warnings, errors).
    Output(&'a str),
    /// A process finished successfully.
    StepFinished { label: &'a str },
}

/// Error message used when a job is stopped through the cancel flag.
pub const CANCELLED: &str = "cancelled by user";

/// Program path for a step's tool. To use a different FFmpeg, pass an
/// [`Install`] built with [`Install::with_ffmpeg`].
fn program_for(install: &Install, tool: Tool) -> &Path {
    match tool {
        Tool::Ffmpeg => &install.ffmpeg,
        Tool::MonkeysAudio => &install.mac,
    }
}

/// Run every step of a job in order and report through `on_event`.
///
/// When `cancel` becomes true, the running process is killed, the
/// intermediate files are removed, and an error with the message [`CANCELLED`]
/// is returned.
pub fn run_job_with(
    install: &Install,
    job: &Job,
    cancel: Option<&AtomicBool>,
    on_event: &mut dyn FnMut(RunEvent),
) -> Result<()> {
    let result = job.steps.iter().try_for_each(|step| {
        let program = program_for(install, step.tool);
        run_step(program, step, job.duration, cancel, on_event)
    });
    cleanup(&job.temp_files);
    result
}

/// Terminal front-end used by the CLI: print each command, and show a
/// one-line progress display on stderr. With `dry_run`, only print the commands.
pub fn run_job(install: &Install, job: &Job, dry_run: bool) -> Result<()> {
    if dry_run {
        for step in &job.steps {
            let program = program_for(install, step.tool);
            println!("  $ {}", display_command(program, &step.args));
        }
        return Ok(());
    }

    let mut tail: Vec<String> = Vec::new(); // last output lines, for error reports
    let result = run_job_with(install, job, None, &mut |ev| match ev {
        RunEvent::StepStarted { command, .. } => {
            println!("  $ {command}");
            tail.clear();
        }
        RunEvent::Progress {
            label,
            fraction,
            time,
            speed,
        } => {
            let pct = fraction.map_or("  ?  ".to_string(), |f| format!("{:5.1}%", f * 100.0));
            eprint!(
                "\r    [{label}] {pct}  time={}  speed={speed}     ",
                format_hms(time)
            );
            let _ = std::io::stderr().flush();
        }
        RunEvent::Output(line) => {
            tail.push(line.to_string());
            if tail.len() > 15 {
                tail.remove(0);
            }
        }
        // The last status line often shows slightly under 100% (FFmpeg reports
        // the last *written* timestamp), so overwrite it with a final line.
        RunEvent::StepFinished { label } => eprintln!("\r    [{label}] finished{:40}", ""),
    });
    result.map_err(|e| e.context(format!("last output:\n{}", tail.join("\n"))))
}

/// Delete intermediate files. Errors are ignored because the files may never have been created.
fn cleanup(files: &[PathBuf]) {
    for f in files {
        let _ = std::fs::remove_file(f);
    }
}

/// Spawn one process, stream its output, honour `cancel`, and fail on a non-zero exit.
fn run_step(
    program: &Path,
    step: &Step,
    duration: Option<f64>,
    cancel: Option<&AtomicBool>,
    on_event: &mut dyn FnMut(RunEvent),
) -> Result<()> {
    on_event(RunEvent::StepStarted {
        label: &step.label,
        command: display_command(program, &step.args),
    });

    let mut child = command(program)
        .args(&step.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {}", program.display()))?;

    // FFmpeg writes everything interesting to stderr; mac.exe uses stdout.
    let pipes: Vec<Box<dyn Read + Send>> = vec![
        Box::new(child.stdout.take().expect("stdout was piped")),
        Box::new(child.stderr.take().expect("stderr was piped")),
    ];
    let lines = spawn_line_reader(pipes);

    loop {
        match lines.recv_timeout(Duration::from_millis(100)) {
            Ok(text) => match parse_time(&text) {
                Some(time) => on_event(RunEvent::Progress {
                    label: &step.label,
                    fraction: duration
                        .filter(|d| *d > 0.0)
                        .map(|d| (time / d).clamp(0.0, 1.0)),
                    time,
                    speed: field(&text, "speed=").unwrap_or(""),
                }),
                None => on_event(RunEvent::Output(&text)),
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break, // all pipes closed
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            let _ = child.kill();
            let _ = child.wait();
            bail!(CANCELLED);
        }
    }

    let status = child.wait()?;
    if !status.success() {
        bail!(
            "{} exited with {} ({})",
            program.display(),
            status
                .code()
                .map_or("a signal".to_string(), |c| c.to_string()),
            step.label
        );
    }
    on_event(RunEvent::StepFinished { label: &step.label });
    Ok(())
}

/// Value after `key` up to the next space, e.g. `field("... speed=1.9x", "speed=")`.
fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let start = text.find(key)? + key.len();
    let rest = text[start..].trim_start();
    Some(rest.split_whitespace().next().unwrap_or(""))
}

/// Parse `time=HH:MM:SS.ss` from a status line into seconds.
pub fn parse_time(text: &str) -> Option<f64> {
    let v = field(text, "time=")?;
    let mut parts = v.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next()?.parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + s)
}

/// Seconds as `H:MM:SS`.
pub fn format_hms(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_status_line() {
        let l = "frame= 1234 fps= 98 q=-0.0 size=   10240kB time=00:01:02.50 bitrate=1342.2kbits/s speed=4.1x";
        assert_eq!(parse_time(l), Some(62.5));
        assert_eq!(field(l, "speed="), Some("4.1x"));
        assert_eq!(parse_time("Input #0, matroska"), None);
        assert_eq!(format_hms(3725.0), "1:02:05");
    }
}
