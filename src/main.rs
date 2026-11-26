//! # transmute: command-line front-end
//!
//! All the conversion logic lives in the library crate (`src/lib.rs`, which
//! has the architecture overview and module map). This file only turns command-line
//! arguments into library calls. The desktop GUI in `src/bin/transmute_gui/` is the
//! other front-end on the same library.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};

use transmute::cmdline::{self, Edits, GlobalOptions, JobRequest, Volume, output_path, parse_crop};
use transmute::encoders::{self, EncoderSet, HwEncoder};
use transmute::filters::{AspectMode, FitOptions, PictureEdits};
use transmute::install::{self, Install};
use transmute::profile::{ProfileDb, QualityLevel, Section};
use transmute::settings::{EncodeSettings, Selection};
use transmute::{downloader, media, runner};

// ---------------------------------------------------------------------------
// Command-line interface
// ---------------------------------------------------------------------------

#[derive(Parser)]
#[command(
    name = "transmute",
    version,
    about = "Convert media using Any Video Converter's profiles and bundled FFmpeg"
)]
struct Cli {
    /// Any Video Converter folder to read profiles.xml from (default: a "data" folder
    /// next to the program, then AVC_HOME, then the standard Program Files path).
    #[arg(long, global = true)]
    avc_dir: Option<PathBuf>,

    /// Use this ffmpeg.exe (and the ffprobe.exe next to it) instead of the one found
    /// automatically. Run `transmute info` to see which one that is.
    #[arg(long, global = true)]
    ffmpeg: Option<PathBuf>,

    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List profile categories (the tabs in AVC's profile picker).
    Categories,
    /// List device groups, optionally only those in one category.
    Groups {
        #[arg(long)]
        category: Option<String>,
    },
    /// List profiles. Filters can be combined.
    Profiles {
        #[arg(long)]
        group: Option<String>,
        #[arg(long)]
        category: Option<String>,
        /// Case-insensitive text search in name, device and description.
        #[arg(long)]
        search: Option<String>,
    },
    /// Show every setting of a profile: values, defaults and limits.
    Show { profile: String },
    /// Print stream information for a media file (via ffprobe).
    Probe { file: PathBuf },
    /// Convert one or more files with a profile.
    Convert(ConvertArgs),
    /// Join files into one without re-encoding (FFmpeg concat demuxer).
    Merge {
        /// Output file.
        #[arg(short, long)]
        output: PathBuf,
        /// Files to join, in order.
        #[arg(required = true, num_args = 2..)]
        inputs: Vec<PathBuf>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Download an online video with yt-dlp, optionally converting it afterwards.
    Download(DownloadArgs),
    /// Report which GPU encoder would be used (NVENC > AMF > QSV > software).
    DetectHw,
    /// Show where profiles.xml and each tool were found, and the FFmpeg versions.
    Info,
}

#[derive(Args)]
struct ConvertArgs {
    /// Profile name (see `profiles`), e.g. `iphonexr` or `mp3_audio`.
    #[arg(short, long)]
    profile: String,

    /// Input files.
    #[arg(required = true)]
    inputs: Vec<PathBuf>,

    /// Output folder (default: %USERPROFILE%\Videos\Any Video Converter\<profile folder>).
    #[arg(short, long)]
    output_dir: Option<PathBuf>,

    /// Apply the profile's High or Low quality preset first.
    #[arg(long, value_enum)]
    quality: Option<QualityArg>,

    /// Override a setting: `--set "Video Bitrate=2500"` or `--set video.size=1280x720`.
    #[arg(long = "set", value_name = "SETTING=VALUE")]
    sets: Vec<String>,

    /// GPU encoder for H.264/H.265 profiles. `auto` probes like AVC does at startup.
    #[arg(long, value_enum, default_value = "none")]
    hw: HwArg,

    /// Trim: start time in the source (H:MM:SS.mmm, MM:SS or seconds).
    #[arg(long, value_parser = timestamp_arg)]
    start: Option<f64>,
    /// Trim: end time in the source (H:MM:SS.mmm, MM:SS or seconds).
    #[arg(long, value_parser = timestamp_arg, conflicts_with = "duration")]
    end: Option<f64>,
    /// Trim: length instead of an end time (same formats as --end).
    #[arg(long, value_parser = timestamp_arg)]
    duration: Option<f64>,

    /// Crop rectangle in source pixels: `W:H:X:Y`.
    #[arg(long)]
    crop: Option<String>,
    /// Rotate clockwise by 90, 180 or 270 degrees.
    #[arg(long, default_value_t = 0)]
    rotate: u16,
    #[arg(long)]
    hflip: bool,
    #[arg(long)]
    vflip: bool,
    /// Brightness -100..100.
    #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
    brightness: i32,
    /// Contrast -100..100.
    #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
    contrast: i32,
    /// Saturation -100..100.
    #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
    saturation: i32,

    /// Volume as a gain factor (1.0 = unchanged).
    #[arg(long, conflicts_with = "volume_db")]
    volume: Option<f32>,
    /// Volume change in dB.
    #[arg(long, allow_hyphen_values = true)]
    volume_db: Option<i32>,

    /// Burn this subtitle file into the video.
    #[arg(long)]
    subtitles: Option<PathBuf>,
    /// Absolute stream index of the audio track to keep (see `probe`).
    #[arg(long)]
    audio_stream: Option<usize>,

    /// How the picture is fitted into the profile's frame size.
    #[arg(long, value_enum, default_value = "keep-width")]
    fit: FitArg,
    /// Scale only; do not pad or crop to the exact frame size.
    #[arg(long)]
    no_exact_frame: bool,
    /// Round computed dimensions down to a multiple of 16.
    #[arg(long)]
    align16: bool,

    /// Add `-movflags faststart` to MP4/MOV outputs.
    #[arg(long)]
    faststart: bool,
    /// Encoder threads (0 = automatic).
    #[arg(long, default_value_t = 0)]
    threads: u32,
    /// Extra libx264 options passed as `-x264opts`.
    #[arg(long)]
    x264opts: Option<String>,

    /// Replace existing output files instead of picking a new name.
    #[arg(long)]
    overwrite: bool,
    /// Print the commands without running them.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct DownloadArgs {
    url: String,
    /// Download folder (default: %USERPROFILE%\Videos\Any Video Converter\Downloads).
    #[arg(short, long)]
    output_dir: Option<PathBuf>,
    #[arg(long)]
    proxy: Option<String>,
    #[arg(long)]
    username: Option<String>,
    #[arg(long)]
    password: Option<String>,
    /// Download all subtitles.
    #[arg(long)]
    subs: bool,
    /// Save the thumbnail image.
    #[arg(long)]
    thumbnail: bool,
    /// Extract audio only in this format (mp3, m4a, ...).
    #[arg(long)]
    audio_format: Option<String>,
    /// After downloading, convert each file with this profile.
    #[arg(long)]
    convert_to: Option<String>,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum QualityArg {
    High,
    Low,
}

#[derive(Clone, Copy, ValueEnum)]
enum HwArg {
    None,
    Auto,
    Nvenc,
    Amf,
    Qsv,
}

#[derive(Clone, Copy, ValueEnum)]
enum FitArg {
    Stretch,
    KeepWidth,
    KeepHeight,
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

/// Load profiles.xml plus your profile defaults; print any problems with the defaults file.
fn catalog(install: &Install) -> Result<ProfileDb> {
    let (db, _source, warnings) = install.load_catalog()?;
    for w in warnings {
        eprintln!("warning: {w}");
    }
    Ok(db)
}

/// clap value parser for `--start`, `--end` and `--duration`.
fn timestamp_arg(s: &str) -> std::result::Result<f64, String> {
    cmdline::parse_timestamp(s).map_err(|e| e.to_string())
}

fn run(cli: Cli) -> Result<()> {
    let install = Install::locate(cli.avc_dir.as_deref())?;
    // --ffmpeg replaces the automatically found FFmpeg (and its sibling ffprobe).
    let install = match &cli.ffmpeg {
        Some(f) => install.with_ffmpeg(f),
        None => install,
    };
    let ffmpeg = install.ffmpeg.clone();

    match cli.command {
        Cmd::Categories => {
            let db = catalog(&install)?;
            for c in &db.categories {
                println!("{:<12} {}", c.name, c.desc);
            }
        }
        Cmd::Groups { category } => {
            let db = catalog(&install)?;
            let groups: Vec<_> = match &category {
                Some(c) => db.groups_in_category(c).collect(),
                None => db.groups.iter().collect(),
            };
            for g in groups {
                let count = db.profiles_in_group(&g.name).count();
                let mut tags = Vec::new();
                if g.audio_only {
                    tags.push("audio");
                }
                if g.html5 {
                    tags.push("html5");
                }
                if g.burn {
                    tags.push("disc");
                }
                println!(
                    "{:<16} {:<30} {count:>3} profiles  {}",
                    g.name,
                    g.desc,
                    tags.join(",")
                );
            }
        }
        Cmd::Profiles {
            group,
            category,
            search,
        } => {
            let db = catalog(&install)?;
            list_profiles(
                &db,
                group.as_deref(),
                category.as_deref(),
                search.as_deref(),
            );
        }
        Cmd::Show { profile } => {
            let db = catalog(&install)?;
            show_profile(&db, &profile)?;
        }
        Cmd::Probe { file } => {
            let info = media::probe(&install.ffprobe, &file)?;
            print_media(&file, &info);
        }
        Cmd::Convert(args) => {
            let db = catalog(&install)?;
            convert(&install, &ffmpeg, &db, &args)?;
        }
        Cmd::Merge {
            output,
            inputs,
            dry_run,
        } => merge(&install, &inputs, &output, dry_run)?,
        Cmd::Download(args) => download(&install, &ffmpeg, &args)?,
        Cmd::DetectHw => {
            println!("Testing GPU encoders with {} ...", ffmpeg.display());
            println!("Selected: {:?}", encoders::detect_hw(&ffmpeg));
        }
        Cmd::Info => print_info(&install),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------------

fn list_profiles(
    db: &ProfileDb,
    group: Option<&str>,
    category: Option<&str>,
    search: Option<&str>,
) {
    // Groups that belong to the requested category, if one was given.
    let allowed_groups: Option<Vec<&str>> =
        category.map(|c| db.groups_in_category(c).map(|g| g.name.as_str()).collect());
    let needle = search.map(str::to_lowercase);

    for p in &db.profiles {
        let in_group = group.is_none_or(|g| p.groups.iter().any(|x| x.eq_ignore_ascii_case(g)));
        let in_cat = allowed_groups
            .as_ref()
            .is_none_or(|gs| p.groups.iter().any(|x| gs.contains(&x.as_str())));
        let matches = needle.as_ref().is_none_or(|n| {
            [&p.name, &p.target_device, &p.desc]
                .iter()
                .any(|s| s.to_lowercase().contains(n.as_str()))
        });
        if in_group && in_cat && matches {
            println!("{:<26} .{:<5} {}", p.name, p.file_ext, p.desc);
        }
    }
}

fn show_profile(db: &ProfileDb, name: &str) -> Result<()> {
    let p = db.profile(name)?;
    println!("{}  ({})", p.name, p.desc);
    println!("  device:  {}", p.target_device);
    println!("  groups:  {}", p.groups.join(", "));
    println!(
        "  output:  .{}  (ffmpeg output flavour '{}')",
        p.file_ext,
        p.output_format()
    );
    println!("  folder:  {}", p.folder);
    if let Some(tv) = &p.tv_system {
        println!("  tv:      {tv}");
    }
    for section in [Section::Video, Section::Audio, Section::Pic] {
        let params: Vec<_> = p.params.iter().filter(|x| x.section == section).collect();
        if params.is_empty() {
            continue;
        }
        println!("\n  [{section}]");
        for prm in params {
            let mut flags = Vec::new();
            if prm.readonly {
                flags.push("read-only".to_string());
            }
            if prm.editable {
                flags.push(format!(
                    "editable{}",
                    prm.valid_chars
                        .as_ref()
                        .map(|c| format!(" [{c}]"))
                        .unwrap_or_default()
                ));
            }
            let values: Vec<String> = prm
                .values
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    if i == prm.default_index {
                        format!("*{v}")
                    } else {
                        v.clone()
                    }
                })
                .collect();
            println!(
                "    {:<24} {:<20} {}{}",
                prm.qualified_key(),
                prm.label,
                values.join(" | "),
                if flags.is_empty() {
                    String::new()
                } else {
                    format!("   ({})", flags.join(", "))
                }
            );
            if let Some(desc) = prm.desc.as_deref().filter(|d| !d.is_empty()) {
                println!("    {:<24} - {desc}", "");
            }
        }
    }
    for q in &p.qualities {
        let vals: Vec<String> = q
            .values
            .iter()
            .map(|(s, k, v)| format!("{s}.{k}={v}"))
            .collect();
        println!(
            "\n  preset \"{}\" ({:?}, {}): {}",
            q.label,
            q.level,
            q.desc,
            vals.join(", ")
        );
    }
    for l in &p.limits {
        let caps: Vec<String> = l
            .maxima
            .iter()
            .map(|m| format!("{}.{} <= {}", m.section, m.key, m.max))
            .collect();
        println!(
            "  limit when {} = {}: {}",
            l.depends_on,
            l.when_value,
            caps.join(", ")
        );
    }
    println!("\n  (* marks the default value)");
    Ok(())
}

fn print_media(path: &Path, info: &media::MediaInfo) {
    println!("{}", path.display());
    println!(
        "  format: {}  duration: {}  bitrate: {}",
        info.format_name,
        info.duration.map_or("?".into(), |d| format!("{d:.3}s")),
        info.bit_rate
            .map_or("?".into(), |b| format!("{} kb/s", b / 1000))
    );
    for s in &info.streams {
        let detail = match s.kind {
            media::StreamKind::Video => format!(
                "{}x{} {}fps{}",
                s.width,
                s.height,
                s.fps.map_or("?".into(), |f| format!("{f:.3}")),
                if s.attached_pic { " (cover art)" } else { "" }
            ),
            media::StreamKind::Audio => format!(
                "{} Hz, {} ch",
                s.sample_rate.unwrap_or(0),
                s.channels.unwrap_or(0)
            ),
            _ => String::new(),
        };
        println!(
            "  #{:<2} {:<9} {:<10} {} {}",
            s.index,
            format!("{:?}", s.kind).to_lowercase(),
            s.codec,
            detail,
            s.language.as_deref().unwrap_or("")
        );
    }
}

// ---------------------------------------------------------------------------
// Convert
// ---------------------------------------------------------------------------

fn convert(install: &Install, ffmpeg: &Path, db: &ProfileDb, a: &ConvertArgs) -> Result<()> {
    let profile = db.profile(&a.profile)?;

    // 1. Resolve settings.
    let overrides = a
        .sets
        .iter()
        .map(|s| {
            s.split_once('=')
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                .with_context(|| format!("--set expects SETTING=VALUE, got '{s}'"))
        })
        .collect::<Result<Vec<_>>>()?;
    let quality = a.quality.map(|q| match q {
        QualityArg::High => QualityLevel::High,
        QualityArg::Low => QualityLevel::Low,
    });
    let selection = Selection::resolve(profile, quality, &overrides)?;
    for w in &selection.warnings {
        eprintln!("warning: {w}");
    }
    let settings = EncodeSettings::from_selection(profile, &selection);

    // 2. Global options and per-file edits from the command line.
    let options = GlobalOptions {
        fit: FitOptions {
            mode: match a.fit {
                FitArg::Stretch => AspectMode::Stretch,
                FitArg::KeepWidth => AspectMode::KeepWidth,
                FitArg::KeepHeight => AspectMode::KeepHeight,
            },
            exact_frame: !a.no_exact_frame,
            align16: a.align16,
        },
        faststart: a.faststart,
        threads: a.threads,
        x264opts: a.x264opts.clone(),
    };
    let edits = Edits {
        start: a.start,
        // --duration is a length from the start; the library stores an end time.
        end: a.end.or(a.duration.map(|d| a.start.unwrap_or(0.0) + d)),
        picture: PictureEdits {
            crop: a.crop.as_deref().map(parse_crop).transpose()?,
            rotate90: match a.rotate {
                0 | 90 | 180 | 270 => (a.rotate / 90) as u8,
                r => bail!("--rotate must be 0, 90, 180 or 270 (got {r})"),
            },
            hflip: a.hflip,
            vflip: a.vflip,
            rotate_first: false,
            brightness: a.brightness.clamp(-100, 100),
            contrast: a.contrast.clamp(-100, 100),
            saturation: a.saturation.clamp(-100, 100),
        },
        volume: match (a.volume, a.volume_db) {
            (Some(g), _) => Volume::Gain(g),
            (None, Some(db)) => Volume::Decibels(db),
            _ => Volume::Unchanged,
        },
        subtitles: a.subtitles.clone(),
        audio_stream: a.audio_stream,
    };

    // 3. Encoder capabilities. Probing needs a real FFmpeg, so a dry run assumes everything exists.
    let encoders = if a.dry_run && !ffmpeg.is_file() {
        EncoderSet::assume_all()
    } else {
        EncoderSet::query(ffmpeg)
    };
    let hw = match a.hw {
        HwArg::None => HwEncoder::None,
        HwArg::Nvenc => HwEncoder::Nvenc,
        HwArg::Amf => HwEncoder::Amf,
        HwArg::Qsv => HwEncoder::Qsv,
        HwArg::Auto => {
            let hw = encoders::detect_hw(ffmpeg);
            println!("GPU encoder: {hw:?}");
            hw
        }
    };

    let out_dir = a
        .output_dir
        .clone()
        .unwrap_or_else(|| install::default_output_root().join(&profile.folder));
    if !a.dry_run {
        std::fs::create_dir_all(&out_dir)
            .with_context(|| format!("creating {}", out_dir.display()))?;
    }

    // 4. One job per input file. Keep going after a failure, like AVC's batch list.
    let mut failures = 0;
    for input in &a.inputs {
        println!("\n{} -> {}", input.display(), profile.name);
        let result = (|| -> Result<PathBuf> {
            let media = media::probe(&install.ffprobe, input)?;
            if settings.video.is_some() && media.video().is_none() {
                eprintln!("  note: source has no video stream; writing audio only");
            }
            let output = output_path(input, &out_dir, &profile.file_ext, a.overwrite);
            let req = JobRequest {
                profile,
                settings: &settings,
                media: &media,
                input,
                output: &output,
                edits: &edits,
                options: &options,
                hw,
                encoders: &encoders,
            };
            let job = cmdline::build_job(&req)?;
            runner::run_job(install, &job, a.dry_run)?;
            Ok(job.output)
        })();
        match result {
            Ok(out) if !a.dry_run => println!("  done: {}", out.display()),
            Ok(_) => {}
            Err(e) => {
                failures += 1;
                eprintln!("  failed: {e:#}");
            }
        }
    }
    if failures > 0 {
        bail!("{failures} of {} file(s) failed", a.inputs.len());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Merge and download
// ---------------------------------------------------------------------------

fn print_info(install: &Install) {
    println!(
        "profiles: {}  ({})",
        install.profiles_xml.display(),
        if install.portable {
            "portable data folder"
        } else {
            "Any Video Converter install"
        }
    );
    if let Some(avc) = &install.avc_root {
        println!("AVC:      {}", avc.display());
    }
    match install.load_catalog() {
        Ok((_, source, warnings)) => {
            println!("defaults: {source}");
            for w in warnings {
                println!("          warning: {w}");
            }
        }
        Err(e) => println!("defaults: could not load the catalog: {e:#}"),
    }
    for (name, path, source) in install.tools() {
        let version = matches!(name, "ffmpeg" | "ffprobe")
            .then(|| encoders::tool_version(path))
            .flatten()
            .map(|v| format!("  version {v}"))
            .unwrap_or_default();
        println!("{name:<9} {}  [{source}]{version}", path.display());
    }
}

fn merge(install: &Install, inputs: &[PathBuf], output: &Path, dry_run: bool) -> Result<()> {
    let (list, job) = cmdline::prepare_merge(inputs, output, !dry_run)?;
    print!(
        "concat list:
{list}"
    );
    runner::run_job(install, &job, dry_run)
}

fn download(install: &Install, ffmpeg: &Path, a: &DownloadArgs) -> Result<()> {
    let req = downloader::DownloadRequest {
        url: a.url.clone(),
        out_dir: a
            .output_dir
            .clone()
            .unwrap_or_else(|| install::default_output_root().join("Downloads")),
        proxy: a.proxy.clone(),
        username: a.username.clone(),
        password: a.password.clone(),
        subtitles: a.subs,
        thumbnail: a.thumbnail,
        audio_format: a.audio_format.clone(),
    };
    let files = downloader::download(install, &req, a.dry_run)?;
    for f in &files {
        println!("downloaded: {}", f.display());
    }

    if let Some(profile) = &a.convert_to {
        if files.is_empty() && !a.dry_run {
            bail!("yt-dlp did not report any downloaded file to convert");
        }
        let db = catalog(install)?;
        let args = ConvertArgs {
            profile: profile.clone(),
            inputs: files,
            ..ConvertArgs::defaults()
        };
        if !args.inputs.is_empty() {
            convert(install, ffmpeg, &db, &args)?;
        }
    }
    Ok(())
}

impl ConvertArgs {
    /// Default values matching the clap defaults, for programmatic use (download → convert).
    fn defaults() -> ConvertArgs {
        ConvertArgs {
            profile: String::new(),
            inputs: Vec::new(),
            output_dir: None,
            quality: None,
            sets: Vec::new(),
            hw: HwArg::None,
            start: None,
            end: None,
            duration: None,
            crop: None,
            rotate: 0,
            hflip: false,
            vflip: false,
            brightness: 0,
            contrast: 0,
            saturation: 0,
            volume: None,
            volume_db: None,
            subtitles: None,
            audio_stream: None,
            fit: FitArg::KeepWidth,
            no_exact_frame: false,
            align16: false,
            faststart: false,
            threads: 0,
            x264opts: None,
            overwrite: false,
            dry_run: false,
        }
    }
}
