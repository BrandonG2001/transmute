//! Reading source-file properties with ffprobe.
//!
//! AVC reads source media through its own copy of libavformat linked into
//! avctranscode.dll; the RTTI shows classes such as `CAVCMediaBase`, `IAVCDVDTitle`
//! and `IAVCDiscAudiotrack`. Here we use the bundled `ffprobe.exe` instead and
//! parse its plain `key=value` output, so no JSON library is needed.
//!
//! Only the fields the command builder needs are collected: stream indices,
//! frame size, duration and bitrate.

use std::path::Path;

use anyhow::{Context, Result, bail};

/// Stream type as reported by ffprobe's `codec_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    Video,
    Audio,
    Subtitle,
    Other,
}

/// One elementary stream inside the source file.
#[derive(Debug, Clone)]
pub struct StreamInfo {
    /// Absolute stream index, used in `-map 0:<index>`.
    pub index: usize,
    pub kind: StreamKind,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub fps: Option<f64>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    pub bit_rate: Option<u64>,
    pub language: Option<String>,
    /// True for cover art and similar "video" streams that are really still pictures.
    pub attached_pic: bool,
}

/// Container-level information plus all streams.
#[derive(Debug, Clone, Default)]
pub struct MediaInfo {
    pub format_name: String,
    pub duration: Option<f64>,
    pub bit_rate: Option<u64>,
    pub streams: Vec<StreamInfo>,
}

impl MediaInfo {
    /// First real video stream (cover art is skipped).
    pub fn video(&self) -> Option<&StreamInfo> {
        self.streams
            .iter()
            .find(|s| s.kind == StreamKind::Video && !s.attached_pic)
    }

    /// All audio streams in index order.
    pub fn audio_streams(&self) -> impl Iterator<Item = &StreamInfo> {
        self.streams.iter().filter(|s| s.kind == StreamKind::Audio)
    }

    /// Source video bitrate in kbps. Falls back to the container's overall
    /// bitrate when the stream does not report its own (common for MKV).
    ///
    /// RE NOTE: FUN_1006b6d0 uses the source bitrate (a virtual getter, or
    /// `*(double*)(media + 0x250) / 1000.0` as a fallback) for 2-pass x264
    /// encodes when neither CRF nor a bitrate is set.
    pub fn video_bitrate_kbps(&self) -> Option<u32> {
        self.video()
            .and_then(|v| v.bit_rate)
            .or(self.bit_rate)
            .map(|b| (b / 1000) as u32)
    }
}

/// Run ffprobe on `path` and parse the result.
pub fn probe(ffprobe: &Path, path: &Path) -> Result<MediaInfo> {
    let output = crate::process::command(ffprobe)
        .args(["-v", "error", "-show_format", "-show_streams"])
        .arg(path)
        .output()
        .with_context(|| format!("running {}", ffprobe.display()))?;
    if !output.status.success() {
        bail!(
            "ffprobe failed on {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(parse_ffprobe(&String::from_utf8_lossy(&output.stdout)))
}

/// Parse ffprobe's default writer output:
///
/// ```text
/// [STREAM]
/// index=0
/// codec_type=video
/// width=1920
/// ...
/// [/STREAM]
/// [FORMAT]
/// duration=184.622000
/// [/FORMAT]
/// ```
pub fn parse_ffprobe(text: &str) -> MediaInfo {
    let mut info = MediaInfo::default();
    let mut block: Option<&str> = None; // "STREAM" or "FORMAT"
    let mut kv: Vec<(String, String)> = Vec::new();

    for line in text.lines().map(str::trim) {
        match line {
            "[STREAM]" | "[FORMAT]" => {
                block = Some(if line == "[STREAM]" {
                    "STREAM"
                } else {
                    "FORMAT"
                });
                kv.clear();
            }
            "[/STREAM]" => {
                info.streams.push(stream_from(&kv));
                block = None;
            }
            "[/FORMAT]" => {
                let get = |k: &str| lookup(&kv, k);
                info.format_name = get("format_name").unwrap_or_default().to_string();
                info.duration = get("duration").and_then(|s| s.parse().ok());
                info.bit_rate = get("bit_rate").and_then(|s| s.parse().ok());
                block = None;
            }
            _ if block.is_some() => {
                if let Some((k, v)) = line.split_once('=') {
                    kv.push((k.to_string(), v.to_string()));
                }
            }
            _ => {}
        }
    }
    info
}

fn lookup<'a>(kv: &'a [(String, String)], key: &str) -> Option<&'a str> {
    kv.iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .filter(|v| *v != "N/A")
}

fn stream_from(kv: &[(String, String)]) -> StreamInfo {
    let get = |k: &str| lookup(kv, k);
    let num = |k: &str| get(k).and_then(|s| s.parse::<u32>().ok());
    StreamInfo {
        index: get("index").and_then(|s| s.parse().ok()).unwrap_or(0),
        kind: match get("codec_type") {
            Some("video") => StreamKind::Video,
            Some("audio") => StreamKind::Audio,
            Some("subtitle") => StreamKind::Subtitle,
            _ => StreamKind::Other,
        },
        codec: get("codec_name").unwrap_or("").to_string(),
        width: num("width").unwrap_or(0),
        height: num("height").unwrap_or(0),
        fps: get("avg_frame_rate")
            .or(get("r_frame_rate"))
            .and_then(parse_rational),
        sample_rate: num("sample_rate"),
        channels: num("channels"),
        bit_rate: get("bit_rate").and_then(|s| s.parse().ok()),
        language: get("TAG:language").map(str::to_string),
        attached_pic: get("DISPOSITION:attached_pic") == Some("1"),
    }
}

/// `"30000/1001"` -> `29.97`. Returns `None` for `0/0`.
fn parse_rational(s: &str) -> Option<f64> {
    let (n, d) = s.split_once('/')?;
    let (n, d): (f64, f64) = (n.parse().ok()?, d.parse().ok()?);
    (d != 0.0 && n != 0.0).then(|| n / d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_probe_output() {
        let text = "[STREAM]\nindex=0\ncodec_name=h264\ncodec_type=video\nwidth=1920\nheight=804\n\
                    avg_frame_rate=24000/1001\nbit_rate=N/A\nDISPOSITION:attached_pic=0\n[/STREAM]\n\
                    [STREAM]\nindex=1\ncodec_name=aac\ncodec_type=audio\nsample_rate=48000\nchannels=6\n\
                    TAG:language=eng\n[/STREAM]\n\
                    [FORMAT]\nformat_name=matroska,webm\nduration=184.622000\nbit_rate=5000000\n[/FORMAT]\n";
        let m = parse_ffprobe(text);
        assert_eq!(m.streams.len(), 2);
        let v = m.video().unwrap();
        assert_eq!((v.width, v.height), (1920, 804));
        assert!((v.fps.unwrap() - 23.976).abs() < 0.001);
        assert_eq!(
            m.audio_streams().next().unwrap().language.as_deref(),
            Some("eng")
        );
        assert_eq!(m.duration, Some(184.622));
        // stream bitrate N/A -> container bitrate
        assert_eq!(m.video_bitrate_kbps(), Some(5000));
    }
}
