//! Building FFmpeg command lines from a profile.
//!
//! This is the heart of the reconstruction. In AVC, the work is split across
//! three functions in avctranscode.dll (addresses from Ghidra, image base 0x10000000):
//!
//! | Function       | Role                                                                    |
//! |----------------|-------------------------------------------------------------------------|
//! | `FUN_1005bd80` | input stage: `-noautorotate`, DVD input, `-i`, `-map`, volume, threads, `-pix_fmt` |
//! | `FUN_1005e4e0` | output stage: `-vf`, `-aspect`, `-movflags`, `-ar/-ac/-r`, audio and video codecs, 2-pass |
//! | `FUN_1006b6d0` | H.264 encoder choice: libx264 / NVENC / AMF / QSV, CRF vs bitrate, `-profile:v` |
//!
//! Each builder fills a `CFFmpegOpts` object (RTTI name). `CFFmpegCmd::threadMain`
//! then runs it as a single command string. avc.log records those strings, and they
//! are the ground truth used to check the argument *order* here. For example:
//!
//! ```text
//! ffmpeg.exe -noautorotate -i "in.mkv" -t 6007.040 -map 0:0 -map 0:1 -pix_fmt yuv420p -y
//!   -vf "scale=1920:800[1];[1]pad=1920:800:0:0" -ar 44100 -ac 2 -c:a libfdk_aac -b:a 128k
//!   -profile:a aac_low -c:v h264_amf -rc cqp -qp_p 22 -qp_i 22 -qp_b 22 -threads 0
//!   -profile:v high "out.mp4"
//!
//! ffmpeg.exe -noautorotate -ss 12.000 -i "in.m4a" -t 184.622 -y -vn -c:a libmp3lame
//!   -ab 320k -ar 48000 -ac 2  -f mp3 "out.mp3"
//! ```
//!
//! Audio-only commands come from a code path that was *not* decompiled. Their
//! shape is copied from avc.log for MP3, FLAC and OGG, and extended to the other
//! audio codecs in the same pattern (marked INFERRED below).
//!
//! Arguments are kept as a `Vec<String>` (one element per argv entry) rather
//! than one string, so paths with spaces never need manual quoting.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::encoders::{AudioCodec, EncoderSet, HwEncoder, VideoCodec, audio_codec, video_codec};
use crate::filters::{
    Crop, FilterChain, FitOptions, PictureEdits, push_edit_filters, push_fit_filters,
    subtitles_filter,
};
use crate::media::MediaInfo;
use crate::profile::Profile;
use crate::settings::{AspectRatio, AudioSettings, EncodeSettings, VideoSettings};

/// Which executable a [`Step`] runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Ffmpeg,
    /// `gnu\mac.exe` (Monkey's Audio) for `.ape` output.
    MonkeysAudio,
}

/// One process invocation.
#[derive(Debug, Clone)]
pub struct Step {
    pub tool: Tool,
    pub args: Vec<String>,
    /// Short label for progress output, e.g. "pass 1/2".
    pub label: String,
}

/// Everything needed to produce one output file.
#[derive(Debug, Clone)]
pub struct Job {
    pub steps: Vec<Step>,
    pub output: PathBuf,
    /// Expected media duration of the output in seconds (for the progress percentage).
    pub duration: Option<f64>,
    /// Intermediate files to delete when the job finishes.
    pub temp_files: Vec<PathBuf>,
}

/// Audio volume change (GUI: Effect → Volume).
///
/// RE NOTE: FUN_1005bd80 emits `-af volume=%0.2f` when the per-file gain
/// (`this + 0x1c1c`) is not 1.0. Otherwise it emits `-af volume=%ddB` when the
/// global "volume boost" option (options dword `0x7d`) is non-zero.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Volume {
    #[default]
    Unchanged,
    /// Linear gain factor, e.g. 1.5.
    Gain(f32),
    /// Boost or cut in whole decibels.
    Decibels(i32),
}

/// Per-file edits (GUI: Clip and Effect dialogs, track selection).
#[derive(Debug, Clone, Default)]
pub struct Edits {
    /// Trim start: position in the *source* file, in seconds. Becomes `-ss`,
    /// placed before `-i` like AVC does (fast input seeking).
    pub start: Option<f64>,
    /// Trim end: position in the *source* file, in seconds. `None` means "to
    /// the end of the file". Becomes `-t <end - start>` after `-i`.
    ///
    /// RE NOTE: AVC's Clip dialog has start/end time boxes, but the command
    /// line only contains `-ss <start>` and `-t <length>` (see avc.log), so the
    /// end time is turned into a length here in the same way.
    pub end: Option<f64>,
    pub picture: PictureEdits,
    pub volume: Volume,
    /// Subtitle file to burn into the picture.
    pub subtitles: Option<PathBuf>,
    /// Absolute index of the audio stream to keep (default: the first audio stream).
    pub audio_stream: Option<usize>,
}

impl Edits {
    /// Length of the trimmed section (`end - start`), or `None` when there is no end time.
    pub fn trim_length(&self) -> Option<f64> {
        self.end.map(|end| end - self.start.unwrap_or(0.0))
    }

    /// Check the trim points against the source duration (when known).
    pub fn validate_trim(&self, source_duration: Option<f64>) -> Result<()> {
        let start = self.start.unwrap_or(0.0);
        if start < 0.0 || self.end.is_some_and(|e| e < 0.0) {
            bail!("trim times cannot be negative");
        }
        if let Some(end) = self.end
            && end <= start
        {
            bail!(
                "end time ({}) must be after the start time ({})",
                format_timestamp(end),
                format_timestamp(start)
            );
        }
        if let Some(total) = source_duration
            && start >= total
        {
            bail!(
                "start time ({}) is past the end of the file ({})",
                format_timestamp(start),
                format_timestamp(total)
            );
        }
        Ok(())
    }
}

/// Parse a time position: `H:MM:SS.mmm`, `MM:SS(.mmm)`, or plain seconds (`90`, `12.5`).
pub fn parse_timestamp(s: &str) -> Result<f64> {
    let s = s.trim();
    let parts: Vec<&str> = s.split(':').collect();
    if parts.is_empty() || parts.len() > 3 || parts.iter().any(|p| p.trim().is_empty()) {
        bail!("invalid time '{s}' (use H:MM:SS.mmm, MM:SS or seconds)");
    }
    let mut total = 0.0;
    for (i, part) in parts.iter().enumerate() {
        let value: f64 = part
            .trim()
            .parse()
            .ok()
            .filter(|v: &f64| v.is_finite() && *v >= 0.0)
            .with_context(|| format!("invalid time '{s}' (use H:MM:SS.mmm, MM:SS or seconds)"))?;
        // Minutes and seconds fields after the first one must be below 60.
        if i > 0 && value >= 60.0 {
            bail!("invalid time '{s}': minutes and seconds must be below 60");
        }
        total = total * 60.0 + value;
    }
    Ok(total)
}

/// Format seconds as `H:MM:SS.mmm`, e.g. `0:01:02.500`.
pub fn format_timestamp(secs: f64) -> String {
    let ms = (secs.max(0.0) * 1000.0).round() as u64;
    format!(
        "{}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        (ms / 60_000) % 60,
        (ms / 1000) % 60,
        ms % 1000
    )
}

/// Program-wide options (GUI: Options dialog).
#[derive(Debug, Clone, Default)]
pub struct GlobalOptions {
    pub fit: FitOptions,
    /// `-movflags faststart` (options dword `0x97`); only applied to MP4/MOV-family outputs.
    pub faststart: bool,
    /// `-threads N`; 0 lets FFmpeg decide. AVC passes `-threads 0` unless the user sets a count.
    pub threads: u32,
    /// Free-form `-x264opts` string (`this + 0x1c28`, copied from options dword `0x91`).
    pub x264opts: Option<String>,
}

/// All inputs for building one job.
pub struct JobRequest<'a> {
    pub profile: &'a Profile,
    pub settings: &'a EncodeSettings,
    pub media: &'a MediaInfo,
    pub input: &'a Path,
    pub output: &'a Path,
    pub edits: &'a Edits,
    pub options: &'a GlobalOptions,
    pub hw: HwEncoder,
    pub encoders: &'a EncoderSet,
}

/// Build the job for one input file. This chooses the code path from the profile:
/// GIF, APE, audio-only, or full video.
pub fn build_job(req: &JobRequest) -> Result<Job> {
    req.edits.validate_trim(req.media.duration)?;
    if req.settings.gif.is_some() {
        return build_gif(req);
    }
    if req.profile.output_format() == "ape" {
        return build_ape(req);
    }
    let video_wanted = req.settings.video.is_some() && req.media.video().is_some();
    if video_wanted {
        build_video(req)
    } else {
        build_audio_only(req)
    }
}

/// FFmpeg muxer (`-f`) for a profile's `output` attribute, when the file
/// extension is not enough for FFmpeg to guess correctly.
///
/// `None` means "let FFmpeg infer it from the extension". That is what AVC's
/// MP4 command lines in avc.log do (no `-f`).
pub fn muxer_for_output(output: &str, ext: &str) -> Option<&'static str> {
    match (output, ext) {
        ("dvd", _) => Some("dvd"),
        ("avc_psp" | "mpeg4_psp", _) => Some("psp"),
        ("aac", "aac") => Some("adts"),
        // the "m4a" profile has output="aac" but file_ext="m4a"
        ("aac" | "m4a", _) => Some("ipod"),
        ("mp3", _) => Some("mp3"), // observed: "-f mp3"
        ("ogg", _) => Some("ogg"), // observed: "-f ogg"
        ("wma", _) => Some("asf"),
        ("avc_ps3" | "avc_ps4", "m2ts" | "ts") => Some("mpegts"),
        _ => None,
    }
}

/// Push several string-like values onto an argv vector.
macro_rules! push {
    // The extra braces make the expansion a block expression, so it also works as a match arm.
    ($args:expr, $($x:expr),+ $(,)?) => {{ $( $args.push(($x).to_string()); )+ }};
}

/// Input stage shared by every path (from FUN_1005bd80, plus the trim options seen in the log).
fn push_input(req: &JobRequest, args: &mut Vec<String>) {
    // FUN_1005bd80 always calls the "add flag" vtable method with L"-noautorotate".
    // The picture is rotated only by explicit transpose filters (see filters.rs).
    push!(args, "-noautorotate");
    if let Some(ss) = req.edits.start {
        push!(args, "-ss", format!("{ss:.3}"));
    }
    push!(args, "-i", req.input.display());
    // AVC always writes `-t <probed duration>`. This version adds `-t` only when
    // an end time is set, because the result is the same. With `-ss` before
    // `-i`, output timestamps restart at 0, so the end time becomes a length.
    if let Some(t) = req.edits.trim_length() {
        push!(args, "-t", format!("{t:.3}"));
    }
}

/// `-af volume=...` if requested.
fn push_volume(req: &JobRequest, args: &mut Vec<String>) {
    match req.edits.volume {
        Volume::Unchanged => {}
        Volume::Gain(g) => push!(args, "-af", format!("volume={g:.2}")),
        Volume::Decibels(db) => push!(args, "-af", format!("volume={db}dB")),
    }
}

/// Pick the source audio stream (explicit choice, otherwise the first one).
fn source_audio_index(req: &JobRequest) -> Result<Option<usize>> {
    if let Some(i) = req.edits.audio_stream {
        if !req.media.audio_streams().any(|s| s.index == i) {
            bail!(
                "stream #{i} is not an audio stream in {}",
                req.input.display()
            );
        }
        return Ok(Some(i));
    }
    Ok(req.media.audio_streams().next().map(|s| s.index))
}

/// Duration of the output, for progress reporting.
fn expected_duration(req: &JobRequest) -> Option<f64> {
    let total = req.media.duration?;
    let end = req.edits.end.map_or(total, |e| e.min(total));
    Some((end - req.edits.start.unwrap_or(0.0)).max(0.0))
}

// ---------------------------------------------------------------------------
// Video
// ---------------------------------------------------------------------------

fn build_video(req: &JobRequest) -> Result<Job> {
    let video = req.settings.video.as_ref().expect("checked by build_job");
    let src = req.media.video().expect("checked by build_job");
    let vcodec = video_codec(&video.codec);
    let audio = req.settings.audio.as_ref().filter(|a| !a.disabled);
    let audio_index = match audio {
        Some(_) => source_audio_index(req)?,
        None => None,
    };

    let mut args = Vec::new();

    // ---- input stage (FUN_1005bd80) --------------------------------------
    push_input(req, &mut args);
    push!(args, "-map", format!("0:{}", src.index));
    if let Some(i) = audio_index {
        push!(args, "-map", format!("0:{i}"));
    }
    // FUN_1005bd80 compares the codec with L"x264" and L"mpeg2video" and adds
    // `-pix_fmt` (observed value: yuv420p). The QSV path sets its own pix_fmt later.
    let wants_420 = vcodec == VideoCodec::H264 || vcodec == VideoCodec::Other("mpeg2video".into());
    if wants_420 && req.hw != HwEncoder::Qsv {
        push!(args, "-pix_fmt", "yuv420p");
    }
    push!(args, "-y");

    // ---- output stage (FUN_1005e4e0) -------------------------------------
    if vcodec != VideoCodec::Copy {
        let mut chain = FilterChain::new();
        if let Some(sub) = &req.edits.subtitles {
            chain.push(subtitles_filter(sub)); // observed as the first link in the log
        }
        push_edit_filters(&mut chain, &req.edits.picture, (src.width, src.height));
        if let Some(target) = video.size {
            // FUN_1005d980 works on the frame size *after* the user's crop.
            let base = req
                .edits
                .picture
                .crop
                .map(|c| (c.width, c.height))
                .filter(|(w, h)| *w > 0 && *h > 0)
                .unwrap_or((src.width, src.height));
            push_fit_filters(
                &mut chain,
                base,
                target,
                req.edits.picture.rotate90,
                req.options.fit,
            );
        }
        if !chain.is_empty() {
            push!(args, "-vf", chain.render());
        }
    }
    // Subtitles are burned in or dropped, never copied as a stream (observed `-sn`).
    push!(args, "-sn");

    // "Video Aspect": FUN_1005e4e0 compares with L"16/9" and L"4/3" and writes 16:9 / 4:3.
    match video.aspect {
        AspectRatio::SixteenNine => push!(args, "-aspect", "16:9"),
        AspectRatio::FourThree => push!(args, "-aspect", "4:3"),
        AspectRatio::Auto => {}
    }
    let ext = req.profile.file_ext.to_ascii_lowercase();
    if req.options.faststart && matches!(ext.as_str(), "mp4" | "m4v" | "mov" | "3gp" | "3g2") {
        push!(args, "-movflags", "faststart");
    }

    // Audio: -ar, -ac, then the codec block.
    match (audio, audio_index) {
        (Some(a), Some(_)) => push_video_profile_audio(req, a, &mut args),
        _ => push!(args, "-an"),
    }

    if let Some(fps) = &video.framerate {
        push!(args, "-r", fps);
    }

    let mut passes = video.passes;
    push_video_codec(req, video, &vcodec, &mut passes, &mut args);

    if let Some(f) = muxer_for_output(req.profile.output_format(), &ext) {
        push!(args, "-f", f);
    }

    // ---- 1 or 2 passes ---------------------------------------------------
    let duration = expected_duration(req);
    if passes == 2 {
        // RE NOTE: FUN_1005e4e0 copies the option object, adds
        // `-passlogfile "<path>"` and `-pass %d` to both copies, and runs the
        // first one with `-an`. Both runs get the same output path
        // (`FUN_100177c0(..., media + 0x1bc, ...)`), and pass 2 overwrites it.
        //
        // Pass 1 must not use `-f null NUL`: with the bundled FFmpeg 4.2.1 the
        // null muxer stops on "non monotonically increasing dts" after a few
        // frames, and the short stats file then crashes libx264 in pass 2 (exit
        // 0xC0000005). This was confirmed by running both variants.
        let log = req.output.with_extension("passlog");
        let log_s = log.display().to_string();

        let mut pass1 = args.clone();
        push!(
            pass1,
            "-passlogfile",
            log_s,
            "-pass",
            "1",
            "-an",
            req.output.display()
        );
        let mut pass2 = args;
        push!(
            pass2,
            "-passlogfile",
            log_s,
            "-pass",
            "2",
            req.output.display()
        );

        let temp_files = [
            "-0.log",
            "-0.log.mbtree",
            "-0.log.temp",
            "-0.log.mbtree.temp",
        ]
        .iter()
        .map(|suffix| PathBuf::from(format!("{log_s}{suffix}")))
        .collect();
        return Ok(Job {
            steps: vec![
                Step {
                    tool: Tool::Ffmpeg,
                    args: pass1,
                    label: "pass 1/2".into(),
                },
                Step {
                    tool: Tool::Ffmpeg,
                    args: pass2,
                    label: "pass 2/2".into(),
                },
            ],
            output: req.output.to_path_buf(),
            duration,
            temp_files,
        });
    }

    push!(args, req.output.display());
    Ok(Job {
        steps: vec![Step {
            tool: Tool::Ffmpeg,
            args,
            label: "encoding".into(),
        }],
        output: req.output.to_path_buf(),
        duration,
        temp_files: vec![],
    })
}

/// Audio options inside a video profile (FUN_1005e4e0).
///
/// Observed order: `-ar 44100 -ac 2 -c:a libfdk_aac -b:a 128k -profile:a aac_low`.
fn push_video_profile_audio(req: &JobRequest, a: &AudioSettings, args: &mut Vec<String>) {
    if let Some(sr) = a.sample_rate {
        push!(args, "-ar", sr);
    }
    if let Some(ch) = a.channels {
        push!(args, "-ac", ch);
    }
    push_volume(req, args);
    let codec = audio_codec(&a.codec, req.encoders);
    push_audio_codec(&codec, a.bitrate_kbps, args);
}

/// `-c:a <enc> [-b:a Nk] [extra...]`.
fn push_audio_codec(codec: &AudioCodec, bitrate: Option<u32>, args: &mut Vec<String>) {
    push!(args, "-c:a", codec.ffmpeg_name);
    if codec.uses_bitrate
        && let Some(b) = bitrate
    {
        push!(args, "-b:a", format!("{b}k"));
    }
    args.extend(codec.extra.iter().cloned());
}

/// The video codec block (FUN_1005e4e0 + FUN_1006b6d0).
///
/// `passes` may be forced to 1. AVC does this whenever a constant-quality or
/// GPU encode is chosen (it writes `"1"` into the pass-count string at `this + 0xc50`).
fn push_video_codec(
    req: &JobRequest,
    video: &VideoSettings,
    vcodec: &VideoCodec,
    passes: &mut u8,
    args: &mut Vec<String>,
) {
    let threads = req.options.threads.to_string();
    let bitrate = video.bitrate_kbps.map(|b| format!("{b}k"));

    match vcodec {
        VideoCodec::H264 | VideoCodec::Hevc => {
            let hevc = *vcodec == VideoCodec::Hevc;
            let encoder = if hevc { req.hw.hevc() } else { req.hw.h264() };
            push!(args, "-c:v", encoder);

            match (req.hw, video.quality) {
                // libx264 / libx265: -crf wins over -b:v.
                (HwEncoder::None, Some(q)) => {
                    push!(args, "-crf", q);
                    *passes = 1;
                }
                (HwEncoder::None, None) => {
                    if let Some(b) = &bitrate {
                        push!(args, "-b:v", b);
                    } else if *passes == 2 {
                        // 2-pass with neither CRF nor bitrate: use the source bitrate (`-b:v %dk`).
                        if let Some(src) = req.media.video_bitrate_kbps() {
                            push!(args, "-b:v", format!("{src}k"));
                        }
                    }
                }
                // NVENC: variable bitrate with the CQ value as target and quantizer bounds.
                //
                // DEVIATION: AVC (FFmpeg 4.2) uses `-rc vbr_hq`. Current FFmpeg
                // builds removed that mode ("Unable to parse rc option value
                // vbr_hq"; only constqp/vbr/cbr remain). `-rc vbr` works in both
                // old and new versions. `-b:v 0` stops NVENC's default 2 Mb/s
                // target from capping the constant-quality encode.
                (HwEncoder::Nvenc, Some(q)) => {
                    push!(
                        args, "-rc", "vbr", "-cq", q, "-qmin", q, "-qmax", q, "-b:v", "0"
                    );
                }
                // AMF: constant QP for P, I and B frames (exactly as in avc.log).
                (HwEncoder::Amf, Some(q)) => {
                    push!(args, "-rc", "cqp", "-qp_p", q, "-qp_i", q, "-qp_b", q);
                }
                // QSV: ICQ via -global_quality.
                (HwEncoder::Qsv, Some(q)) => push!(args, "-global_quality", q),
                // Any GPU encoder without CQ: plain bitrate.
                (_, None) => {
                    if let Some(b) = &bitrate {
                        push!(args, "-b:v", b);
                    }
                }
            }
            if req.hw == HwEncoder::Qsv {
                // `-pix_fmt` follows in the decompile with an elided value; nv12 is what QSV expects.
                push!(args, "-pix_fmt", "nv12");
            }
            if req.hw != HwEncoder::None {
                *passes = 1;
            }
            if req.hw == HwEncoder::None
                && !hevc
                && let Some(opts) = &req.options.x264opts
            {
                push!(args, "-x264opts", opts);
            }
            push!(args, "-threads", threads);
            // `-profile:v` is only emitted in the H.264 function (FUN_1006b6d0).
            if !hevc && let Some(p) = video.h264_profile {
                push!(args, "-profile:v", p.ffmpeg_name());
            }
        }
        VideoCodec::Xvid | VideoCodec::Mpeg4 => {
            let name = if *vcodec == VideoCodec::Xvid {
                "libxvid"
            } else {
                "mpeg4"
            };
            push!(args, "-c:v", name);
            if let Some(b) = &bitrate {
                push!(args, "-b:v", b);
            }
            push!(args, "-threads", threads);
        }
        VideoCodec::Copy => {
            push!(args, "-c:v", "copy");
            *passes = 1;
        }
        VideoCodec::Other(name) => {
            // Codecs without a dedicated branch in FUN_1005e4e0 (WMV, FLV,
            // MPEG-1/2, VP8, Theora, ...). Their exact options were not
            // recovered (INFERRED): codec plus bitrate.
            push!(args, "-c:v", name);
            if let Some(b) = &bitrate {
                push!(args, "-b:v", b);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Audio only
// ---------------------------------------------------------------------------

/// Audio-only output (MP3, FLAC, OGG, ... profiles, or a video profile on an audio source).
fn build_audio_only(req: &JobRequest) -> Result<Job> {
    let Some(audio) = req.settings.audio.as_ref() else {
        bail!("profile '{}' has no audio settings", req.profile.name);
    };
    if audio.disabled {
        bail!("audio is disabled and the source has no video; nothing to encode");
    }
    let Some(index) = source_audio_index(req)? else {
        bail!("{} has no audio stream", req.input.display());
    };

    let mut args = Vec::new();
    push_input(req, &mut args);
    if req.edits.audio_stream.is_some() {
        push!(args, "-map", format!("0:{index}"));
    }
    push!(args, "-y", "-vn");
    push_volume(req, &mut args);

    let codec = audio_codec(&audio.codec, req.encoders);
    let ext = req.profile.file_ext.to_ascii_lowercase();
    let muxer = muxer_for_output(req.profile.output_format(), &ext);
    let bitrate = audio.bitrate_kbps.map(|b| format!("{b}k"));
    let rate_and_channels = |args: &mut Vec<String>| {
        if let Some(sr) = audio.sample_rate {
            push!(args, "-ar", sr);
        }
        if let Some(ch) = audio.channels {
            push!(args, "-ac", ch);
        }
    };

    match codec.ffmpeg_name.as_str() {
        // Observed: -c:a libmp3lame -ab 320k -ar 48000 -ac 2 -f mp3
        "libmp3lame" => {
            push!(args, "-c:a", "libmp3lame");
            if let Some(b) = &bitrate {
                push!(args, "-ab", b);
            }
            rate_and_channels(&mut args);
            push!(args, "-f", "mp3");
        }
        // Observed: -c:a libvorbis -f ogg -b:a 128k -ar 44100 -ac 2
        "libvorbis" => {
            push!(args, "-c:a", "libvorbis", "-f", "ogg");
            if let Some(b) = &bitrate {
                push!(args, "-b:a", b);
            }
            rate_and_channels(&mut args);
        }
        // Observed: -c:a flac -ar 48000 -ac 2
        "flac" => {
            push!(args, "-c:a", "flac");
            rate_and_channels(&mut args);
        }
        // INFERRED: everything else follows the same pattern.
        _ => {
            push_audio_codec(&codec, audio.bitrate_kbps, &mut args);
            rate_and_channels(&mut args);
            if let Some(f) = muxer {
                push!(args, "-f", f);
            }
        }
    }
    push!(args, req.output.display());

    Ok(Job {
        steps: vec![Step {
            tool: Tool::Ffmpeg,
            args,
            label: "encoding".into(),
        }],
        output: req.output.to_path_buf(),
        duration: expected_duration(req),
        temp_files: vec![],
    })
}

/// Monkey's Audio (.ape): FFmpeg decodes to WAV, then `mac.exe` compresses it.
///
/// RE NOTE: FFmpeg has no APE encoder. AVC ships `gnu\mac.exe`, and
/// avctranscode.dll contains the string `-c2000` (mac.exe's "normal"
/// compression level) at 0x100a5080. The two-step pipeline is INFERRED from those facts.
fn build_ape(req: &JobRequest) -> Result<Job> {
    let audio = req.settings.audio.as_ref();
    let Some(index) = source_audio_index(req)? else {
        bail!("{} has no audio stream", req.input.display());
    };
    let wav = req.output.with_extension("tmp.wav");

    let mut args = Vec::new();
    push_input(req, &mut args);
    push!(args, "-map", format!("0:{index}"), "-y", "-vn");
    push_volume(req, &mut args);
    push!(args, "-c:a", "pcm_s16le");
    if let Some(sr) = audio.and_then(|a| a.sample_rate) {
        push!(args, "-ar", sr);
    }
    if let Some(ch) = audio.and_then(|a| a.channels) {
        push!(args, "-ac", ch);
    }
    push!(args, "-f", "wav", wav.display());

    let mac_args = vec![
        wav.display().to_string(),
        req.output.display().to_string(),
        "-c2000".to_string(),
    ];
    Ok(Job {
        steps: vec![
            Step {
                tool: Tool::Ffmpeg,
                args,
                label: "decoding to WAV".into(),
            },
            Step {
                tool: Tool::MonkeysAudio,
                args: mac_args,
                label: "APE compression".into(),
            },
        ],
        output: req.output.to_path_buf(),
        duration: expected_duration(req),
        temp_files: vec![wav],
    })
}

/// Animated GIF from the `<pic>` settings.
///
/// INFERRED: the GIF builder was not decompiled. "Duration(second)" maps to
/// `-t` and "Screenshot interval(millisecond)" maps to an output frame rate of
/// `1000/interval`.
fn build_gif(req: &JobRequest) -> Result<Job> {
    let gif = req.settings.gif.as_ref().expect("checked by build_job");
    let Some(src) = req.media.video() else {
        bail!(
            "{} has no video stream to turn into a GIF",
            req.input.display()
        );
    };

    // The GIF "Duration(second)" setting acts as an end time (counted from the
    // start time) when the user did not set an end time.
    let mut edits = req.edits.clone();
    if edits.end.is_none() {
        edits.end = gif
            .duration_secs
            .map(|d| edits.start.unwrap_or(0.0) + f64::from(d));
    }
    let req = JobRequest {
        edits: &edits,
        ..*req
    };

    let mut args = Vec::new();
    push_input(&req, &mut args);
    push!(args, "-y");

    let mut chain = FilterChain::new();
    push_edit_filters(&mut chain, &req.edits.picture, (src.width, src.height));
    if let Some(size) = req.settings.video.as_ref().and_then(|v| v.size) {
        push_fit_filters(
            &mut chain,
            (src.width, src.height),
            size,
            req.edits.picture.rotate90,
            req.options.fit,
        );
    }
    if !chain.is_empty() {
        push!(args, "-vf", chain.render());
    }
    if let Some(ms) = gif.interval_ms.filter(|ms| *ms > 0) {
        push!(args, "-r", format!("1000/{ms}"));
    }
    push!(args, "-an", "-c:v", "gif", req.output.display());

    Ok(Job {
        steps: vec![Step {
            tool: Tool::Ffmpeg,
            args,
            label: "encoding".into(),
        }],
        output: req.output.to_path_buf(),
        duration: expected_duration(&req),
        temp_files: vec![],
    })
}

// ---------------------------------------------------------------------------
// Merge
// ---------------------------------------------------------------------------

/// "Merge all files into one" uses FFmpeg's concat demuxer without re-encoding.
///
/// Observed in avc.log: `ffmpeg.exe -y -f concat -safe 0 -i "<list>" -c copy "<out>"`.
/// Returns the list file contents and the arguments.
pub fn build_merge(inputs: &[PathBuf], list_file: &Path, output: &Path) -> (String, Vec<String>) {
    // concat list syntax: `file '<path>'`, with a literal ' written as '\''
    let list: String = inputs
        .iter()
        .map(|p| {
            format!(
                "file '{}'\n",
                p.display().to_string().replace('\'', r"'\''")
            )
        })
        .collect();
    let mut args = Vec::new();
    push!(
        args,
        "-y",
        "-f",
        "concat",
        "-safe",
        "0",
        "-i",
        list_file.display(),
        "-c",
        "copy",
        output.display()
    );
    (list, args)
}

/// Build a ready-to-run merge job. Inputs are made absolute, because the
/// concat demuxer resolves relative paths against the list file, which lives
/// in the temp folder. With `write_list`, the list file is written to disk.
/// Returns the list text (for display) and the job; the job deletes the list
/// file when it finishes.
pub fn prepare_merge(inputs: &[PathBuf], output: &Path, write_list: bool) -> Result<(String, Job)> {
    let inputs: Vec<PathBuf> = inputs
        .iter()
        .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone()))
        .collect();
    let list_file =
        std::env::temp_dir().join(format!("transmute_concat_{}.txt", std::process::id()));
    let (list, args) = build_merge(&inputs, &list_file, output);
    if write_list {
        std::fs::write(&list_file, &list)
            .with_context(|| format!("writing {}", list_file.display()))?;
    }
    let job = Job {
        steps: vec![Step {
            tool: Tool::Ffmpeg,
            args,
            label: "merging".into(),
        }],
        output: output.to_path_buf(),
        duration: None,
        temp_files: vec![list_file],
    };
    Ok((list, job))
}

/// `<out_dir>/<input stem>.<ext>`. Unless `overwrite` is set, a free name
/// `<stem> (1).<ext>`, `<stem> (2).<ext>`, ... is chosen.
///
/// DEVIATION: AVC always passes `-y` and replaces existing files. Keeping
/// existing files is the safer default.
pub fn output_path(input: &Path, out_dir: &Path, ext: &str, overwrite: bool) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".into());
    let mut candidate = out_dir.join(format!("{stem}.{ext}"));
    let mut n = 1;
    while !overwrite && candidate.exists() {
        candidate = out_dir.join(format!("{stem} ({n}).{ext}"));
        n += 1;
    }
    candidate
}

/// Parse a `W:H:X:Y` crop rectangle.
pub fn parse_crop(s: &str) -> Result<Crop> {
    let n: Vec<u32> = s
        .split(':')
        .map(|x| x.trim().parse())
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("crop expects W:H:X:Y, got '{s}'"))?;
    let [width, height, x, y] = n[..] else {
        bail!("crop expects exactly four numbers W:H:X:Y");
    };
    Ok(Crop {
        width,
        height,
        x,
        y,
    })
}

/// Render a command the way AVC logs it: the program and arguments, with
/// arguments containing spaces or filter syntax wrapped in double quotes.
pub fn display_command(program: &Path, args: &[String]) -> String {
    let quote = |s: &str| {
        if s.is_empty() || s.contains([' ', '\t', '[', ';', '\'', '&', '|']) {
            format!("\"{s}\"")
        } else {
            s.to_string()
        }
    };
    std::iter::once(quote(&program.display().to_string()))
        .chain(args.iter().map(|a| quote(a)))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::parse_ffprobe;
    use crate::profile::ProfileDb;
    use crate::profile::tests::SAMPLE;
    use crate::settings::Selection;

    fn media() -> MediaInfo {
        parse_ffprobe(
            "[STREAM]\nindex=0\ncodec_type=video\ncodec_name=h264\nwidth=1920\nheight=800\n[/STREAM]\n\
             [STREAM]\nindex=1\ncodec_type=audio\ncodec_name=aac\nsample_rate=48000\nchannels=2\n[/STREAM]\n\
             [FORMAT]\nformat_name=matroska\nduration=100.0\n[/FORMAT]\n",
        )
    }

    /// Reproduces the structure of the AMF command line recorded in avc.log.
    #[test]
    fn amf_command_matches_log_shape() {
        let db = ProfileDb::parse(SAMPLE).unwrap();
        let profile = &db.profiles[0];
        let overrides = vec![
            ("video.size".to_string(), "640x480".to_string()), // in the list -> accepted
            ("audio.bitrate".to_string(), "64".to_string()),
        ];
        let sel = Selection::resolve(profile, None, &overrides).unwrap();
        let settings = EncodeSettings::from_selection(profile, &sel);
        let media = media();
        let (edits, options, encoders) = (
            Edits::default(),
            GlobalOptions::default(),
            EncoderSet::assume_all(),
        );
        let req = JobRequest {
            profile,
            settings: &settings,
            media: &media,
            input: Path::new("in.mkv"),
            output: Path::new("out.mp4"),
            edits: &edits,
            options: &options,
            hw: HwEncoder::Amf,
            encoders: &encoders,
        };
        let job = build_job(&req).unwrap();
        assert_eq!(job.steps.len(), 1);
        let cmd = job.steps[0].args.join(" ");
        assert_eq!(
            cmd,
            "-noautorotate -i in.mkv -map 0:0 -map 0:1 -pix_fmt yuv420p -y \
             -vf scale=640:266[1];[1]pad=640:480:0:107 -sn -c:a libfdk_aac -b:a 64k -profile:a aac_low \
             -c:v h264_amf -rc cqp -qp_p 22 -qp_i 22 -qp_b 22 -threads 0 -profile:v high out.mp4"
        );
    }

    #[test]
    fn two_pass_libx264_without_crf() {
        let db = ProfileDb::parse(SAMPLE).unwrap();
        let profile = &db.profiles[0];
        let overrides = vec![
            ("Constant Quality".to_string(), "n/a".to_string()),
            ("Video Bitrate".to_string(), "4000".to_string()),
            ("Encode Pass".to_string(), "2".to_string()),
        ];
        let sel = Selection::resolve(profile, None, &overrides).unwrap();
        let settings = EncodeSettings::from_selection(profile, &sel);
        let media = media();
        let (edits, options, encoders) = (
            Edits::default(),
            GlobalOptions::default(),
            EncoderSet::assume_all(),
        );
        let req = JobRequest {
            profile,
            settings: &settings,
            media: &media,
            input: Path::new("in.mkv"),
            output: Path::new("out.mp4"),
            edits: &edits,
            options: &options,
            hw: HwEncoder::None,
            encoders: &encoders,
        };
        let job = build_job(&req).unwrap();
        assert_eq!(job.steps.len(), 2);
        let p1 = job.steps[0].args.join(" ");
        assert!(p1.contains("-c:v libx264 -b:v 4000k"));
        assert!(p1.ends_with("-pass 1 -an out.mp4"));
        assert!(job.steps[1].args.join(" ").ends_with("-pass 2 out.mp4"));
    }

    /// NVENC must not use `vbr_hq`, which current FFmpeg rejects.
    #[test]
    fn nvenc_uses_portable_rate_control() {
        let db = ProfileDb::parse(SAMPLE).unwrap();
        let profile = &db.profiles[0];
        let sel = Selection::resolve(profile, None, &[]).unwrap();
        let settings = EncodeSettings::from_selection(profile, &sel);
        let media = media();
        let (edits, options, encoders) = (
            Edits::default(),
            GlobalOptions::default(),
            EncoderSet::assume_all(),
        );
        let req = JobRequest {
            profile,
            settings: &settings,
            media: &media,
            input: Path::new("in.mkv"),
            output: Path::new("out.mp4"),
            edits: &edits,
            options: &options,
            hw: HwEncoder::Nvenc,
            encoders: &encoders,
        };
        let cmd = build_job(&req).unwrap().steps[0].args.join(" ");
        assert!(
            cmd.contains("-c:v h264_nvenc -rc vbr -cq 22 -qmin 22 -qmax 22 -b:v 0 "),
            "{cmd}"
        );
        assert!(!cmd.contains("vbr_hq"));
    }

    #[test]
    fn timestamps() {
        assert_eq!(parse_timestamp("90").unwrap(), 90.0);
        assert_eq!(parse_timestamp("1:30").unwrap(), 90.0);
        assert_eq!(parse_timestamp("1:02:03.5").unwrap(), 3723.5);
        assert!(parse_timestamp("1:75").is_err());
        assert!(parse_timestamp("abc").is_err());
        assert!(parse_timestamp("1::2").is_err());
        assert_eq!(format_timestamp(3723.5), "1:02:03.500");
    }

    #[test]
    fn start_and_end_become_ss_and_t() {
        let db = ProfileDb::parse(SAMPLE).unwrap();
        let profile = &db.profiles[0];
        let sel = Selection::resolve(profile, None, &[]).unwrap();
        let settings = EncodeSettings::from_selection(profile, &sel);
        let media = media(); // 100 s long
        let (options, encoders) = (GlobalOptions::default(), EncoderSet::assume_all());
        let job_for = |edits: &Edits| {
            let req = JobRequest {
                profile,
                settings: &settings,
                media: &media,
                input: Path::new("in.mkv"),
                output: Path::new("out.mp4"),
                edits,
                options: &options,
                hw: HwEncoder::None,
                encoders: &encoders,
            };
            build_job(&req)
        };

        let edits = Edits {
            start: Some(10.0),
            end: Some(25.5),
            ..Default::default()
        };
        let job = job_for(&edits).unwrap();
        assert!(
            job.steps[0]
                .args
                .join(" ")
                .starts_with("-noautorotate -ss 10.000 -i in.mkv -t 15.500 ")
        );
        assert_eq!(job.duration, Some(15.5));

        // End only: trim from the beginning.
        let edits = Edits {
            end: Some(30.0),
            ..Default::default()
        };
        assert!(
            job_for(&edits).unwrap().steps[0]
                .args
                .join(" ")
                .starts_with("-noautorotate -i in.mkv -t 30.000 ")
        );

        // Start only: run to the end of the file; progress uses the remaining length.
        let edits = Edits {
            start: Some(40.0),
            ..Default::default()
        };
        let job = job_for(&edits).unwrap();
        assert!(!job.steps[0].args.contains(&"-t".to_string()));
        assert_eq!(job.duration, Some(60.0));

        // Invalid ranges are rejected before anything runs.
        assert!(
            job_for(&Edits {
                start: Some(20.0),
                end: Some(10.0),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            job_for(&Edits {
                start: Some(150.0),
                ..Default::default()
            })
            .is_err()
        );
    }

    #[test]
    fn merge_list_escapes_quotes() {
        let (list, args) = build_merge(
            &[PathBuf::from("a.mp4"), PathBuf::from("it's.mp4")],
            Path::new("list.txt"),
            Path::new("out.mp4"),
        );
        assert_eq!(list, "file 'a.mp4'\nfile 'it'\\''s.mp4'\n");
        assert_eq!(
            args.join(" "),
            "-y -f concat -safe 0 -i list.txt -c copy out.mp4"
        );
    }
}
