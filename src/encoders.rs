//! Mapping profile codec names to FFmpeg encoders, and detecting GPU encoders.
//!
//! profiles.xml uses AVC's own codec names (`x264`, `xvid`, `WMA 9.2`,
//! `libaac_fdk`, `Original`, ...). FFmpeg needs real encoder names
//! (`libx264`, `libxvid`, `wmav2`, `libfdk_aac`, `copy`, ...). This module holds
//! that translation, plus the hardware-encoder choice that avctranscode.dll
//! makes in FUN_1006b6d0 (H.264) and FUN_1005e4e0 (H.265).

use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;

use clap::ValueEnum;

/// GPU encoder families AVC supports.
///
/// RE NOTE: FUN_1006b6d0 takes three booleans and checks them in this
/// priority order: NVENC (`h264_nvenc`), then AMD AMF (`h264_amf`), then Intel
/// QSV (`h264_qsv`), falling back to `libx264`. avc.log shows the matching
/// start-up checks: `IsNvencAvailable`, `check_component_available` (AMF via
/// amfrt32.dll), and `IsQsvAvailable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HwEncoder {
    /// Software encoding (libx264 / libx265).
    None,
    /// NVIDIA NVENC.
    Nvenc,
    /// AMD Advanced Media Framework.
    Amf,
    /// Intel Quick Sync Video.
    Qsv,
}

impl HwEncoder {
    /// Encoder name for H.264 on this backend.
    pub fn h264(self) -> &'static str {
        match self {
            HwEncoder::None => "libx264",
            HwEncoder::Nvenc => "h264_nvenc",
            HwEncoder::Amf => "h264_amf",
            HwEncoder::Qsv => "h264_qsv",
        }
    }

    /// Encoder name for H.265/HEVC on this backend.
    pub fn hevc(self) -> &'static str {
        match self {
            HwEncoder::None => "libx265",
            HwEncoder::Nvenc => "hevc_nvenc",
            HwEncoder::Amf => "hevc_amf",
            HwEncoder::Qsv => "hevc_qsv",
        }
    }
}

/// Probe for a working GPU encoder, using the same priority order as AVC.
///
/// AVC probes the vendor SDKs directly (it loads `amfrt32.dll`, calls
/// `nvenc_load_functions()`, and so on). This version is simpler and more
/// portable: it asks the FFmpeg we will use to encode one black frame with
/// each candidate. The lavfi source `color=black:320x240` matches a string in
/// avctranscode.dll (0x100a2f50). Being listed by `ffmpeg -encoders` is not
/// enough; the encoder can still fail at runtime when the GPU or driver is
/// missing, so a real test encode is used.
///
/// Note: AVC's own FFmpeg is a 32-bit build. Its `h264_amf` needs the 32-bit
/// `amfrt32.dll` from the AMD driver, and newer drivers may not install it
/// (FFmpeg then logs "DLL amfrt32.dll failed to open"). A current 64-bit FFmpeg
/// (preferred automatically, see install.rs) avoids that.
pub fn detect_hw(ffmpeg: &Path) -> HwEncoder {
    for hw in [HwEncoder::Nvenc, HwEncoder::Amf, HwEncoder::Qsv] {
        if test_encode(ffmpeg, hw.h264()) {
            return hw;
        }
    }
    HwEncoder::None
}

/// Version string of an FFmpeg-family tool, e.g. `"2026-10-15-git-afead44165-full_build-www.gyan.dev"`
/// or `"4.2.1"`. It is taken from the first line of `<tool> -version`
/// (`ffmpeg version <VERSION> Copyright ...`). Returns `None` if the tool cannot run.
pub fn tool_version(tool: &Path) -> Option<String> {
    let out = crate::process::command(tool)
        .args(["-hide_banner", "-version"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().next()?;
    let rest = first.split_once(" version ")?.1;
    Some(rest.split_whitespace().next().unwrap_or(rest).to_string())
}

/// Encode a single frame with `encoder` and discard it. Returns true on success.
fn test_encode(ffmpeg: &Path, encoder: &str) -> bool {
    crate::process::command(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=black:s=320x240:d=0.1",
            "-frames:v",
            "1",
            "-c:v",
            encoder,
            "-f",
            "null",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The set of encoders compiled into the FFmpeg binary we are driving.
///
/// The bundled FFmpeg 4.2.1 is built with `--enable-libfdk-aac --enable-nonfree`
/// (its configure line is embedded in avctranscode.dll). Most system FFmpeg
/// builds are not, so the AAC encoder choice has to depend on what is present.
#[derive(Debug, Clone, Default)]
pub struct EncoderSet {
    names: HashSet<String>,
    /// When true, [`EncoderSet::has`] always answers yes (used for `--dry-run`
    /// when FFmpeg is not available, and in tests).
    assume_all: bool,
}

impl EncoderSet {
    /// Ask FFmpeg for its encoder list (`ffmpeg -hide_banner -encoders`).
    pub fn query(ffmpeg: &Path) -> EncoderSet {
        let Ok(out) = crate::process::command(ffmpeg)
            .args(["-hide_banner", "-encoders"])
            .stdin(Stdio::null())
            .output()
        else {
            return EncoderSet::assume_all();
        };
        // Lines look like: " V....D libx264              libx264 H.264 / AVC ..."
        let names = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let mut parts = l.split_whitespace();
                let flags = parts.next()?;
                let name = parts.next()?;
                (flags.len() == 6 && !flags.contains('=')).then(|| name.to_string())
            })
            .collect();
        EncoderSet {
            names,
            assume_all: false,
        }
    }

    /// An encoder set that claims everything is available.
    pub fn assume_all() -> EncoderSet {
        EncoderSet {
            names: HashSet::new(),
            assume_all: true,
        }
    }

    pub fn has(&self, name: &str) -> bool {
        self.assume_all || self.names.contains(name)
    }

    /// First available name from `candidates`, else the first candidate.
    pub fn pick<'a>(&self, candidates: &[&'a str]) -> &'a str {
        candidates
            .iter()
            .copied()
            .find(|c| self.has(c))
            .unwrap_or(candidates[0])
    }
}

/// What kind of video encoding a profile codec name asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoCodec {
    /// `x264`: libx264 or a GPU H.264 encoder (FUN_1006b6d0).
    H264,
    /// `x265`: libx265 or a GPU HEVC encoder (FUN_1005e4e0).
    Hevc,
    /// `xvid`: `-c:v libxvid` (FUN_1005e4e0, compares against "xvid").
    Xvid,
    /// `mpeg4`: `-c:v mpeg4` (FUN_1005e4e0, compares against "mpeg4").
    Mpeg4,
    /// `Original`: stream copy, so no filters can be applied.
    Copy,
    /// Any other codec. Its FFmpeg name comes from the table in [`video_codec`].
    Other(String),
}

/// Translate a profile video codec name.
///
/// The names on the left are all the values that appear in the shipped
/// profiles.xml (collected by scanning every `<video><codec>` entry).
pub fn video_codec(profile_name: &str) -> VideoCodec {
    let n = profile_name.trim();
    let other = |s: &str| VideoCodec::Other(s.to_string());
    match n.to_ascii_lowercase().as_str() {
        "x264" => VideoCodec::H264,
        "x265" => VideoCodec::Hevc,
        "xvid" => VideoCodec::Xvid,
        "mpeg4" => VideoCodec::Mpeg4,
        "original" => VideoCodec::Copy,
        "mpeg1" | "mpeg1video" => other("mpeg1video"),
        "mpeg2" | "mpeg2video" => other("mpeg2video"),
        "vp8" => other("libvpx"),
        "libtheora" => other("libtheora"),
        // These already match FFmpeg encoder names:
        // flv, gif, h263, h263p, huffyuv, ffv1, mjpeg, msmpeg4, msmpeg4v2, wmv1, wmv2
        lower => other(lower),
    }
}

/// An audio encoder choice: the FFmpeg name plus any options it needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioCodec {
    /// FFmpeg encoder name, or `copy`.
    pub ffmpeg_name: String,
    /// Options placed right after `-c:a <name>`.
    pub extra: Vec<String>,
    /// False for lossless/PCM codecs, which ignore `-b:a`.
    pub uses_bitrate: bool,
}

/// Translate a profile audio codec name.
///
/// RE NOTE: for AAC, FUN_1005e4e0 emits
/// `-c:a libfdk_aac -b:a %sk -profile:a aac_low` (observed in avc.log as
/// `-c:a libfdk_aac -b:a 128k -profile:a aac_low`). `aac_low` comes from
/// FUN_1005bd80, which stores `"aac_low"` when no other AAC profile is configured.
pub fn audio_codec(profile_name: &str, encoders: &EncoderSet) -> AudioCodec {
    let lossy = |name: &str| AudioCodec {
        ffmpeg_name: name.to_string(),
        extra: vec![],
        uses_bitrate: true,
    };
    let lossless = |name: &str| AudioCodec {
        ffmpeg_name: name.to_string(),
        extra: vec![],
        uses_bitrate: false,
    };

    match profile_name.trim().to_ascii_lowercase().as_str() {
        "aac" | "libaac_fdk" | "faac" => {
            let name = encoders.pick(&["libfdk_aac", "aac"]);
            let mut c = lossy(name);
            if name == "libfdk_aac" {
                c.extra = vec!["-profile:a".into(), "aac_low".into()];
            }
            c
        }
        "mp3" => lossy(encoders.pick(&["libmp3lame", "mp3"])),
        "ogg" | "vorbis" => lossy(encoders.pick(&["libvorbis", "vorbis"])),
        "wma 9.2" | "wmav2" => lossy("wmav2"),
        "wmav1" => lossy("wmav1"),
        "ac3" => lossy("ac3"),
        "mp2" => lossy("mp2"),
        "opencore_amrnb" => lossy("libopencore_amrnb"),
        // DTS: FFmpeg's encoder is experimental and needs -strict -2.
        "dca" => AudioCodec {
            ffmpeg_name: "dca".into(),
            extra: vec!["-strict".into(), "-2".into()],
            uses_bitrate: true,
        },
        "flac" => lossless("flac"),
        "alac" => lossless("alac"),
        "pcm" => lossless("pcm_s16le"),
        "pcm_s16be" => lossless("pcm_s16be"),
        "original" => lossless("copy"),
        other => lossy(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_names() {
        assert_eq!(video_codec("x264"), VideoCodec::H264);
        assert_eq!(video_codec("VP8"), VideoCodec::Other("libvpx".into()));
        assert_eq!(video_codec("Original"), VideoCodec::Copy);

        let all = EncoderSet::assume_all();
        let aac = audio_codec("aac", &all);
        assert_eq!(aac.ffmpeg_name, "libfdk_aac");
        assert_eq!(aac.extra, vec!["-profile:a", "aac_low"]);

        // A system FFmpeg without fdk-aac falls back to the native encoder.
        let none = EncoderSet::default();
        assert_eq!(audio_codec("aac", &none).ffmpeg_name, "libfdk_aac"); // first candidate if nothing matches
        let native = EncoderSet {
            names: ["aac".to_string()].into(),
            assume_all: false,
        };
        assert_eq!(audio_codec("libaac_fdk", &native).ffmpeg_name, "aac");
        assert_eq!(audio_codec("WMA 9.2", &all).ffmpeg_name, "wmav2");
    }
}
