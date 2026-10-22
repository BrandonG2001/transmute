//! The video filter graph (`-vf`) builder.
//!
//! This module ports two functions from avctranscode.dll:
//!
//! * **FUN_1005d6a0** ("edit filters"): crop, rotate/flip, and
//!   brightness/contrast/saturation, taken from the GUI's Clip/Effect dialogs.
//! * **FUN_1005d980** ("fit to output size"): scale the picture to the
//!   profile's "Video Size" while keeping the aspect ratio, then pad or crop.
//!
//! Each filter is appended through a virtual method on the command object
//! (`vtable + 0x24`) that is called with `("-vf", 1, ",")`. The command log shows
//! the joined result uses numbered link labels instead of plain commas:
//!
//! ```text
//! -vf "scale=1920:800[1];[1]pad=1920:800:0:0"
//! -vf "subtitles='C\:\/Users\/...\/x.ass'[1];[1]scale=1920:800[2];[2]pad=1920:800:0:0"
//! ```
//!
//! [`FilterChain::render`] reproduces that exact format. The FFmpeg result is
//! the same as a plain comma-separated chain.

/// An ordered list of single-input/single-output video filters.
#[derive(Debug, Clone, Default)]
pub struct FilterChain {
    filters: Vec<String>,
}

impl FilterChain {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append one filter, e.g. `"hflip"` or `"scale=1280:720"`.
    pub fn push(&mut self, filter: impl Into<String>) {
        self.filters.push(filter.into());
    }

    pub fn is_empty(&self) -> bool {
        self.filters.is_empty()
    }

    /// Join filters the way AVC does: `a[1];[1]b[2];[2]c`.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for (i, f) in self.filters.iter().enumerate() {
            if i > 0 {
                // close the previous link and open it as this filter's input
                out.push_str(&format!("[{i}];[{i}]"));
            }
            out.push_str(f);
        }
        out
    }
}

/// A crop rectangle in source pixels (Clip dialog).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crop {
    pub width: u32,
    pub height: u32,
    pub x: u32,
    pub y: u32,
}

/// Picture edits from the GUI's Effect dialog.
///
/// RE NOTE: field offsets in the media object, from FUN_1005d6a0:
/// `+0x2c` x, `+0x30` y, `+0x34` w, `+0x38` h, `+0x3c` brightness,
/// `+0x40` contrast, `+0x44` saturation, `+0x4c` number of 90° turns,
/// `+0x50`/`+0x54` the two flip flags, `+0x58` the order flag.
#[derive(Debug, Clone, Default)]
pub struct PictureEdits {
    pub crop: Option<Crop>,
    /// Number of clockwise 90° turns (each one is a `transpose=1`).
    pub rotate90: u8,
    pub hflip: bool,
    pub vflip: bool,
    /// When true, the rotations come before the flips.
    ///
    /// INFERRED: the decompiled code branches on `+0x58` to choose between
    /// "flips then rotations" and "rotations then flips". What the GUI calls this
    /// flag is not known.
    pub rotate_first: bool,
    /// -100..=100, 0 = unchanged.
    pub brightness: i32,
    /// -100..=100, 0 = unchanged.
    pub contrast: i32,
    /// -100..=100, 0 = unchanged.
    pub saturation: i32,
}

/// Append crop, rotation/flip and colour filters (port of FUN_1005d6a0).
///
/// `source` is the source frame size, used to skip a crop that would keep
/// the whole frame.
pub fn push_edit_filters(chain: &mut FilterChain, edits: &PictureEdits, source: (u32, u32)) {
    // --- crop -------------------------------------------------------------
    // Original condition: emit when x or y is non-zero, OR when w/h are set and
    // differ from the source size. The format string is `crop=%d:%d:%d:%d` (w:h:x:y).
    if let Some(c) = edits.crop {
        let whole_frame = (c.width, c.height) == source || (c.width == 0 && c.height == 0);
        if c.x != 0 || c.y != 0 || !whole_frame {
            chain.push(format!("crop={}:{}:{}:{}", c.width, c.height, c.x, c.y));
        }
    }

    // --- rotate / flip ----------------------------------------------------
    // The DLL string table holds "transpose=1", "vflip" and "hflip" next to
    // each other (0x100a45ec..0x100a4610). Which flag offset maps to which flip
    // filter is INFERRED, since the decompiler did not show the format arguments.
    let rotations = edits.rotate90 % 4;
    let mut flips = Vec::new();
    if edits.hflip {
        flips.push("hflip");
    }
    if edits.vflip {
        flips.push("vflip");
    }
    if edits.rotate_first {
        (0..rotations).for_each(|_| chain.push("transpose=1"));
        flips.into_iter().for_each(|f| chain.push(f));
    } else {
        flips.into_iter().for_each(|f| chain.push(f));
        (0..rotations).for_each(|_| chain.push("transpose=1"));
    }

    // --- colour adjustments -------------------------------------------------
    // Exact formulas from the decompile (GUI sliders are -100..100):
    //   brightness = v / 100
    //   contrast   = (v + 100) / 100
    //   saturation = (v + 100) * 1.5 / 100
    if edits.brightness != 0 {
        chain.push(format!(
            "eq=brightness={:.2}",
            edits.brightness as f32 / 100.0
        ));
    }
    if edits.contrast != 0 {
        chain.push(format!(
            "eq=contrast={:.2}",
            (edits.contrast + 100) as f32 / 100.0
        ));
    }
    if edits.saturation != 0 {
        chain.push(format!(
            "eq=saturation={:.2}",
            (edits.saturation + 100) as f32 * 1.5 / 100.0
        ));
    }
}

/// How the picture is fitted into the profile's frame size.
///
/// RE NOTE: FUN_1005d980 reads four flags from the global options singleton
/// (`DAT_100b64c8`, dword indices `0x8c..0x8f`). The names below describe what
/// the code does. The options-dialog labels behind them are INFERRED.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AspectMode {
    /// Both flags clear: plain `scale=W:H` (stretches when the ratios differ).
    Stretch,
    /// Flag `0x8c`: keep the target width and compute the height from the source ratio.
    KeepWidth,
    /// Flag `0x8d`: keep the target height and compute the width from the source ratio.
    KeepHeight,
}

/// Options for [`push_fit_filters`].
#[derive(Debug, Clone, Copy)]
pub struct FitOptions {
    pub mode: AspectMode,
    /// Flag `0x8e`: after scaling, pad (letterbox) or crop to the exact target size.
    pub exact_frame: bool,
    /// Flag `0x8f`: round the computed side down to a multiple of 16.
    pub align16: bool,
}

impl Default for FitOptions {
    /// Default chosen to match the observed log line
    /// `scale=1920:800[1];[1]pad=1920:800:0:0`, which is the KeepWidth +
    /// exact-frame path (`pad=%d:%d:0:%d`).
    fn default() -> Self {
        FitOptions {
            mode: AspectMode::KeepWidth,
            exact_frame: true,
            align16: false,
        }
    }
}

/// Round down to a multiple of 16, the same way the original does it:
/// `(x + ((x >> 31) & 0xf)) & ~0xf` (round toward zero).
fn align16(x: i64) -> i64 {
    (x + ((x >> 63) & 0xf)) & !0xf
}

/// DEVIATION: the original only offers `align16`. Most encoders (libx264 with
/// yuv420p, for example) reject odd frame sizes, so computed sides are also
/// rounded down to an even number. The arithmetic is otherwise unchanged.
fn even(x: i64) -> i64 {
    x & !1
}

/// Append scale (+ pad/crop) filters that fit `source` into `target`
/// (port of FUN_1005d980). Returns the final output frame size.
///
/// `rotate90` is the same turn count as in [`PictureEdits`]. With an odd
/// count the source is portrait after the transpose, so the original always
/// uses the "keep height + exact frame" path.
pub fn push_fit_filters(
    chain: &mut FilterChain,
    source: (u32, u32),
    target: (u32, u32),
    rotate90: u8,
    opts: FitOptions,
) -> (u32, u32) {
    let (sw, sh) = (source.0 as i64, source.1 as i64);
    let (tw, th) = (target.0 as i64, target.1 as i64);
    let out = |w: i64, h: i64| (w.max(0) as u32, h.max(0) as u32);

    // Unknown source size: nothing to preserve, just scale.
    if sw == 0 || sh == 0 {
        chain.push(format!("scale={tw}:{th}"));
        return out(tw, th);
    }

    // Rotated by 90/270: the frame is portrait, so keep the height and pad/crop the width.
    if rotate90 % 2 == 1 {
        let w = even(sh * th / sw);
        chain.push(format!("scale={w}:{th}"));
        if tw < w {
            chain.push(format!("crop={tw}:{th}:{}:0", (w - tw) / 2));
        } else {
            chain.push(format!("pad={tw}:{th}:{}:0", (tw - w) / 2));
        }
        return out(tw, th);
    }

    match opts.mode {
        AspectMode::Stretch => {
            chain.push(format!("scale={tw}:{th}"));
            out(tw, th)
        }
        AspectMode::KeepHeight => {
            let mut w = even(th * sw / sh);
            if opts.align16 {
                w = align16(w);
            }
            chain.push(format!("scale={w}:{th}"));
            if !opts.exact_frame {
                return out(w, th);
            }
            if tw < w {
                chain.push(format!("crop={tw}:{th}:{}:0", (w - tw) / 2));
            } else {
                chain.push(format!("pad={tw}:{th}:{}:0", (tw - w) / 2));
            }
            out(tw, th)
        }
        AspectMode::KeepWidth => {
            let mut h = even(sh * tw / sw);
            if opts.align16 {
                h = align16(h);
            }
            chain.push(format!("scale={tw}:{h}"));
            if !opts.exact_frame {
                return out(tw, h);
            }
            if th < h {
                chain.push(format!("crop={tw}:{th}:0:{}", (h - th) / 2));
            } else {
                chain.push(format!("pad={tw}:{th}:0:{}", (th - h) / 2));
            }
            out(tw, th)
        }
    }
}

/// Build a `subtitles=` filter that burns a subtitle file into the picture.
///
/// RE NOTE: observed escaping in avc.log:
/// `subtitles='C\:\/Users\/Brandon\/Videos\/Any Video Converter\/MP4\/1989....ass'`.
/// Backslashes become `/`, and both `:` and `/` are backslash-escaped inside
/// single quotes. A literal `'` is escaped too so it cannot end the quoted
/// string early. (No quote case appears in the log; this code adds it.)
pub fn subtitles_filter(path: &std::path::Path) -> String {
    let p = path.to_string_lossy().replace('\\', "/");
    let mut escaped = String::with_capacity(p.len() * 2);
    for ch in p.chars() {
        match ch {
            ':' | '/' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            '\'' => escaped.push_str(r"'\''"),
            _ => escaped.push(ch),
        }
    }
    format!("subtitles='{escaped}'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_matches_log_format() {
        let mut c = FilterChain::new();
        c.push("scale=1920:800");
        c.push("pad=1920:800:0:0");
        assert_eq!(c.render(), "scale=1920:800[1];[1]pad=1920:800:0:0");
    }

    #[test]
    fn fit_keep_width_letterbox() {
        // 1920x800 (2.40:1) into 1280x720 -> scale to 1280x532 (even), pad top/bottom.
        let mut c = FilterChain::new();
        let size = push_fit_filters(&mut c, (1920, 800), (1280, 720), 0, FitOptions::default());
        assert_eq!(size, (1280, 720));
        assert_eq!(c.render(), "scale=1280:532[1];[1]pad=1280:720:0:94");
    }

    #[test]
    fn fit_keep_width_crops_when_taller() {
        // 4:3 into 16:9 with keep-width -> computed height too tall -> crop.
        let mut c = FilterChain::new();
        push_fit_filters(&mut c, (640, 480), (1280, 720), 0, FitOptions::default());
        assert_eq!(c.render(), "scale=1280:960[1];[1]crop=1280:720:0:120");
    }

    #[test]
    fn fit_rotated_keeps_height() {
        let mut c = FilterChain::new();
        push_fit_filters(&mut c, (1920, 1080), (1280, 720), 1, FitOptions::default());
        // portrait after transpose: width = 1080*720/1920 = 405 -> 404 (even)
        assert_eq!(c.render(), "scale=404:720[1];[1]pad=1280:720:438:0");
    }

    #[test]
    fn edit_filters_formulas() {
        let mut c = FilterChain::new();
        let e = PictureEdits {
            crop: Some(Crop {
                width: 100,
                height: 50,
                x: 4,
                y: 2,
            }),
            rotate90: 1,
            hflip: true,
            brightness: 10,
            contrast: -20,
            saturation: 20,
            ..Default::default()
        };
        push_edit_filters(&mut c, &e, (1920, 1080));
        assert_eq!(
            c.render(),
            "crop=100:50:4:2[1];[1]hflip[2];[2]transpose=1[3];[3]eq=brightness=0.10[4];\
             [4]eq=contrast=0.80[5];[5]eq=saturation=1.80"
        );
    }

    #[test]
    fn subtitle_escaping_matches_log() {
        let f = subtitles_filter(std::path::Path::new(r"C:\Users\B\x.ass"));
        assert_eq!(f, r"subtitles='C\:\/Users\/B\/x.ass'");
    }
}
