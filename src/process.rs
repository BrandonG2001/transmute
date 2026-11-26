//! Spawning the helper tools (ffmpeg, ffprobe, yt-dlp, mac.exe).
//!
//! Two shared pieces live here:
//!
//! * [`command`] builds a `std::process::Command` that does not open a console
//!   window on Windows. A GUI process (like AVCFree.exe or `transmute_gui`) has no
//!   console, so Windows would otherwise create a black console window for every
//!   FFmpeg run. AVC avoids this too; its `CFFmpegCmd` reads output through pipes.
//! * [`spawn_line_reader`] turns a child's stdout/stderr into a channel of text
//!   lines, split on `\r` *and* `\n` (FFmpeg and yt-dlp redraw their status line
//!   with `\r`). Reading on background threads lets the caller poll a cancel
//!   flag instead of blocking on `read()`.

use std::ffi::OsStr;
use std::io::Read;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};

/// `CREATE_NO_WINDOW` from the Win32 process-creation flags.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A `Command` for `program` that will not create a console window.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)] // only mutated on Windows
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Read every line from all given pipes on background threads.
///
/// The returned channel closes after every pipe reaches end-of-file, so
/// `recv()` returning `Err` means the child has closed its output.
pub fn spawn_line_reader(pipes: Vec<Box<dyn Read + Send>>) -> Receiver<String> {
    let (tx, rx) = mpsc::channel();
    for mut pipe in pipes {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut line = Vec::<u8>::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                for &b in &buf[..n] {
                    if b == b'\r' || b == b'\n' {
                        if !line.is_empty() {
                            let text = String::from_utf8_lossy(&line).into_owned();
                            line.clear();
                            if tx.send(text).is_err() {
                                return; // receiver gone
                            }
                        }
                    } else {
                        line.push(b);
                    }
                }
            }
            if !line.is_empty() {
                let _ = tx.send(String::from_utf8_lossy(&line).into_owned());
            }
        });
    }
    rx
}
