//! # transmute: a reconstruction of Any Video Converter
//!
//! Any Video Converter (AVC, by Anvsoft) is a Windows GUI (MFC + DuiLib) that
//! puts a profile catalog in front of FFmpeg. Analysis of the installed
//! program with Ghidra and REA showed this architecture:
//!
//! ```text
//! AVCFree.exe ── GUI, profile picker, options          (MFC100U / mfc140u, duilib_u.dll)
//!   ├── avctranscode.dll ── builds FFmpeg command lines and runs gnu\ffmpeg.exe
//!   │                       (also embeds the fftools/ffplay/ffprobe sources)
//!   ├── avcdownloader.dll ─ runs yt-dlp.exe for "Add URL"
//!   ├── AVCBurnFree.dll ─── DVD/AVCHD authoring: ffmpeg, mplex, spumux, dvdauthor, genisoimage
//!   └── data\profiles.xml ─ 216 output profiles in 35 groups and 14 categories
//! ```
//!
//! This library rebuilds the conversion pipeline (profiles → settings → FFmpeg
//! command → run) and the downloader on top of the files of the installed
//! copy. Two front-ends share it:
//!
//! * `src/main.rs`: the `transmute` command-line tool;
//! * `src/bin/transmute_gui/`: the `transmute_gui` desktop app (egui).
//!
//! DVD burning, the screen recorder and the licensing/DRM components are not
//! included.
//!
//! Module map (read them in this order):
//! 1. [`install`]    finds the AVC folder and its tools
//! 2. [`profile`]    parses `profiles.xml`
//! 3. [`settings`]   defaults → quality preset → overrides → limits
//!    ([`defaults`]: your own default values from `profile_defaults.ini`)
//! 4. [`media`]      ffprobe wrapper
//! 5. [`filters`]    `-vf` chain (crop/rotate/eq/scale/pad), ported from the DLL
//! 6. [`encoders`]   codec name mapping and GPU encoder detection
//! 7. [`cmdline`]    the FFmpeg argv builders, ported from the DLL
//! 8. [`process`]    spawning helper tools (no console window flashes)
//! 9. [`runner`]     process execution, progress events, cancellation
//! 10. [`downloader`] yt-dlp wrapper
//!
//! Comments use three tags:
//! * `RE NOTE`   – evidence from the binary or logs that backs the code;
//! * `INFERRED`  – a reasonable guess where the binary was not conclusive;
//! * `DEVIATION` – an intentional difference from the original.

pub mod cmdline;
pub mod defaults;
pub mod downloader;
pub mod encoders;
pub mod filters;
pub mod install;
pub mod media;
pub mod process;
pub mod profile;
pub mod runner;
pub mod settings;
