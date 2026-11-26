# transmute

A reconstruction of **Any Video Converter** (Anvsoft), written in Rust, with a
command-line tool (`transmute.exe`) and a desktop app (`transmute_gui.exe`).

It reads AVC's profile catalog (`profiles.xml`), turns a profile and your choices
into the same kind of FFmpeg command line that AVC's `avctranscode.dll` builds, and
runs it with a current FFmpeg. No files from AVC or FFmpeg are committed to this
repository; the packaging script copies them from your machine.

How the behaviour was recovered is described in
[docs/REVERSE_ENGINEERING.md](docs/REVERSE_ENGINEERING.md).

## Standalone (portable) build

```text
powershell -ExecutionPolicy Bypass -File scripts\package.ps1
```

This builds the release binaries and assembles `dist\transmute\`:

```text
transmute\
  transmute.exe, transmute_gui.exe
  data\profiles.xml                 from -AvcDir
  data\profile_defaults.ini         your default values (see below)
  tools\ffmpeg.exe, ffprobe.exe     from C:\Program Files (x86)\ffmpeg  (-FfmpegDir to change)
  tools\mac.exe                     from -AvcDir
  tools\yt-dlp.exe                  AVC's auto-updated copy in %APPDATA%\Anvsoft\Common
```

`-AvcDir` defaults to `%USERPROFILE%\Documents\transmute-avc-source`, a folder laid
out like an AVC install (`data\profiles.xml`, `gnu\mac.exe`) so packaging works
without AVC installed. Pass `-AvcDir "C:\Program Files (x86)\Anvsoft\Any Video
Converter"` to copy from an AVC install instead.

The folder works on its own: copy it anywhere and run it, with no Any Video
Converter installation needed. `transmute info` shows where everything was found.
The script's `-FfmpegDir`, `-AvcDir` and `-OutDir` options change the sources and
destination.

### Installer

```text
powershell -ExecutionPolicy Bypass -File scripts\build_installer.ps1
```

This runs `package.ps1` (it accepts the same `-FfmpegDir`, `-AvcDir` and `-SkipBuild`
options; `-SkipPackage` reuses an existing `dist\transmute`) and compiles
`installer\transmute.iss` with [Inno Setup 6](https://jrsoftware.org/isinfo.php)
(`winget install JRSoftware.InnoSetup`) into `dist\transmute-<version>-setup.exe`. The
version comes from `Cargo.toml`.

The installer puts the same portable layout in place, for the current user by default
(`%LOCALAPPDATA%\Programs\Transmute`, no admin rights) or for all users
(`Program Files`). It adds a Start menu shortcut, with optional choices for a desktop
shortcut and for adding the folder to `PATH` so `transmute` works in any terminal. Upgrades
keep an edited `data\profile_defaults.ini`. Uninstalling removes the PATH entry too.

### Changing profile defaults

`config/profile_defaults.ini` sets your own default values on top of AVC's
`profiles.xml`, which is never modified. Currently **MP3 Audio** defaults to 256 kb/s
at 48000 Hz:

```ini
[mp3_audio]
audio.bitrate = 256
audio.samplerate = 48000
```

The file is built into both programs. The packaged copy at
`dist\transmute\data\profile_defaults.ini` takes priority, so it can be edited without
rebuilding. `transmute show <profile>` marks the active defaults with `*`; `transmute info`
shows which file is in use and reports any line it could not apply. Quality presets
and per-conversion changes still apply on top of these defaults.

### Choosing FFmpeg

Each tool is found in this order (details in `src/install.rs`):

1. **Your choice:** `transmute --ffmpeg D:\other\ffmpeg.exe ...`, or in the GUI,
   *Output & Encoding → FFmpeg → Choose...* (remembered; *Automatic* undoes it).
   An `ffprobe.exe` in the same folder is used as well.
2. `tools\` next to the program (the portable build).
3. Standalone FFmpeg folders: `C:\Program Files (x86)\ffmpeg`, `C:\Program Files\ffmpeg`,
   `C:\ffmpeg` (and their `bin\` folders).
4. `PATH`.
5. Any Video Converter's own `gnu\ffmpeg.exe` (old 4.2.1, last resort).

## Icon

The icon is drawn in code by `examples/make_icon.rs`. Run
`cargo run --example make_icon` to regenerate `assets/icon.ico` (embedded into both
`.exe` files by `build.rs`, together with version details) and `assets/icon.png`
(the GUI's window and taskbar icon). To use a different icon, replace those two
files and rebuild. Windows Explorer caches icons, so an old icon may stay visible
for a while.

## Requirements (building from source)

* Rust 1.85+ (edition 2024).
* For running from `target\`: `profiles.xml` from an installed Any Video Converter
  (found automatically, or via `--avc-dir` / `AVC_HOME`), plus an FFmpeg from the
  list above.

## Desktop app (GUI)

```text
cargo run --release --bin transmute_gui              # or: target\release\transmute_gui.exe
cargo run --release --bin transmute_gui -- a.mkv b.mp4   # start with files in the list
```

* **Toolbar:** Add Files, Add URL (yt-dlp), Merge Checked (lossless concat),
  Remove Finished, Clear List, and Convert Now / Stop.
* **Drag and drop** from Explorer anywhere on the window; it dims while dragging.
  Files are added, folders are searched (sub-folders too) for media files, and a
  dropped `.srt/.ass/.ssa/.vtt` is attached to the selected file for burn-in. Drops
  also work during a conversion; the new files simply wait for the next run. (Windows
  blocks drag and drop from Explorer if the app runs as administrator.)
* **Zoom:** Ctrl + mouse wheel, Ctrl + `+`/`-`, Ctrl + `0` to reset, or the
  `- 100% +` buttons in the toolbar (50%–300%). The level is remembered.
* **File list:** Each file is probed in the
  background and shows its streams, then a progress bar while converting and
  Done/Failed afterwards. Click a file name to open the **edit panel**: trim by
  start and end time (type `H:MM:SS.mmm`, `MM:SS` or seconds, drag the value, or
  use the slider; trimmed files show their range in the list), audio track, burned-in subtitles, crop, rotate/flip, brightness, contrast,
  saturation and volume. "Apply to all checked" copies the edits to other files.
* **Right panel:** category, search and profile list from `profiles.xml`. The
  settings grid is generated from the chosen profile, with each setting's values,
  editable text boxes, High/Low presets and limits. Below it: output folder, GPU
  encoder (with a Test button), picture fitting, threads, x264 options, and an
  optional custom `ffmpeg.exe`.
* **Bottom:** status line and the full log, including every FFmpeg command line.

The profile, category, output folder, AVC folder and custom FFmpeg are
remembered between sessions. Release builds have no console window.

## Command line

```text
cargo run -- categories                      # profile tabs (Apple, Android, Audio, ...)
cargo run -- groups --category apple         # device groups in a tab
cargo run -- profiles --search iphone        # find profiles
cargo run -- show iphonexr                   # every setting, default (*) and limit
cargo run -- probe "movie.mkv"               # streams, via ffprobe

# Convert with defaults. Output goes to %USERPROFILE%\Videos\Any Video Converter\<profile folder>
cargo run -- convert -p iphonexr "movie.mkv"

# Override settings by key or by label, trim, adjust the picture, preview the command
cargo run -- convert -p iphonexr --set video.size=1280x720 --set "Video Bitrate=2500" \
    --start 1:00 --end 1:30.5 --brightness 10 --rotate 90 --dry-run "movie.mkv"
# (--duration <time> can be used instead of --end)

# Quality presets, GPU encoders (auto = NVENC > AMF > QSV, like AVC)
cargo run -- convert -p iphonexr --quality high --hw auto "movie.mkv"

cargo run -- convert -p mp3_audio "song.m4a"                  # audio only
cargo run -- merge -o joined.mp4 part1.mp4 part2.mp4          # lossless concat
cargo run -- download "<url>" --convert-to mp3_audio          # yt-dlp, then convert
cargo run -- detect-hw
cargo run -- info                            # where profiles/tools come from + FFmpeg version
```

## Source layout

Read the modules in this order:

| File | Purpose |
|------|---------|
| `src/lib.rs` | library root: overview of the original architecture, module map, comment conventions |
| `src/main.rs` | the `transmute` command-line front-end |
| `src/bin/transmute_gui/main.rs` | the `transmute_gui` window setup |
| `src/bin/transmute_gui/app.rs` | GUI state and layout (egui, immediate mode) |
| `src/bin/transmute_gui/worker.rs` | background threads for probe/convert/merge/download, and messages to the UI |
| `build.rs`, `examples/make_icon.rs`, `assets/` | the application icon (see *Icon*) |
| `scripts/package.ps1` | builds the standalone `dist\transmute` folder |
| `src/process.rs` | spawning tools without console windows; line reader for `\r`-style progress |
| `src/install.rs` | finding profiles.xml and the tools (portable, standalone FFmpeg, PATH, AVC) |
| `src/profile.rs` | `profiles.xml` data model and parser |
| `src/settings.rs` | defaults → quality preset → overrides → limits, then typed values |
| `src/media.rs` | ffprobe wrapper |
| `src/filters.rs` | `-vf` chain: crop/rotate/eq (FUN_1005d6a0) and scale/pad/crop fitting (FUN_1005d980) |
| `src/encoders.rs` | codec name mapping, GPU encoder probing |
| `src/cmdline.rs` | FFmpeg argv builders (FUN_1005bd80, FUN_1005e4e0, FUN_1006b6d0) |
| `src/runner.rs` | running processes, progress events, cancellation, cleanup |
| `src/downloader.rs` | yt-dlp wrapper (avcdownloader.dll) |

Comments use three tags:

* `RE NOTE`: evidence from the binaries or the app's own log;
* `INFERRED`: an educated guess where the evidence was not conclusive;
* `DEVIATION`: an intentional difference from the original.

## Not included

DVD/AVCHD burning (AVCBurnFree.dll + dvdauthor/mplex/spumux/genisoimage),
the screen recorder, the video editor effects (`avcedit.dll` `GetEffectCmd`), and
the licensing/DRM components (`avcdrm.dll`).

## Tests

```text
cargo test
```

The unit tests check the parser, the settings rules, the filter arithmetic, and the
command-line shapes recorded in AVC's own log.
