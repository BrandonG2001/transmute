//! Generates the application icon: `assets/icon.ico` (Windows .exe icon) and
//! `assets/icon.png` (window/taskbar icon at run time).
//!
//! ```text
//! cargo run --example make_icon
//! ```
//!
//! The icon is drawn in code, so it is reproducible and needs no image editor:
//! a blue-to-purple rounded square, a white circular "convert" double arrow, and
//! a white play triangle in the middle. Each shape is a signed distance function
//! (SDF): the distance from a point to the shape's edge, negative inside. That
//! makes anti-aliasing simple: a pixel's coverage is how far inside the edge it
//! is, measured in pixels and clamped to 0..1.
//!
//! The .ico holds PNG-compressed images in the standard sizes. Windows picks the
//! best one for each place (Explorer, taskbar, Alt+Tab, title bar). The 16 and 24
//! px versions leave out the arrows, which would only be a blur at that size.

use std::f32::consts::PI;
use std::fs;
use std::path::Path;

/// Sizes stored in the .ico (256 is the largest Windows uses).
const ICO_SIZES: &[u32] = &[16, 24, 32, 48, 64, 128, 256];

type Vec2 = (f32, f32);

fn sub(a: Vec2, b: Vec2) -> Vec2 {
    (a.0 - b.0, a.1 - b.1)
}
fn dot(a: Vec2, b: Vec2) -> f32 {
    a.0 * b.0 + a.1 * b.1
}
fn len(a: Vec2) -> f32 {
    dot(a, a).sqrt()
}

/// Rounded rectangle centred at `c` with half-size `h` and corner radius `r`.
fn sd_round_rect(p: Vec2, c: Vec2, h: Vec2, r: f32) -> f32 {
    let q = ((p.0 - c.0).abs() - h.0 + r, (p.1 - c.1).abs() - h.1 + r);
    len((q.0.max(0.0), q.1.max(0.0))) + q.0.max(q.1).min(0.0) - r
}

/// Triangle (any winding); exact distance, negative inside.
fn sd_triangle(p: Vec2, a: Vec2, b: Vec2, c: Vec2) -> f32 {
    let edges = [(a, b), (b, c), (c, a)];
    let mut d = f32::MAX;
    let mut inside = true;
    let mut sign_ref = 0.0;
    for (i, (e0, e1)) in edges.iter().enumerate() {
        let e = sub(*e1, *e0);
        let w = sub(p, *e0);
        let t = (dot(w, e) / dot(e, e)).clamp(0.0, 1.0);
        d = d.min(len(sub(w, (e.0 * t, e.1 * t))));
        let cross = e.0 * w.1 - e.1 * w.0;
        if i == 0 {
            sign_ref = cross;
        } else if cross * sign_ref < 0.0 {
            inside = false;
        }
    }
    if inside { -d } else { d }
}

/// Thick arc of a circle (centre `c`, radius `r`, thickness `t`) from angle `a0`
/// to `a1` (radians, increasing angle = clockwise on screen, since y points down), with round caps.
fn sd_arc(p: Vec2, c: Vec2, r: f32, t: f32, a0: f32, a1: f32) -> f32 {
    let v = sub(p, c);
    let mut ang = v.1.atan2(v.0);
    while ang < a0 {
        ang += 2.0 * PI;
    }
    if ang <= a1 {
        (len(v) - r).abs() - t / 2.0
    } else {
        let end = |a: f32| (c.0 + r * a.cos(), c.1 + r * a.sin());
        len(sub(p, end(a0))).min(len(sub(p, end(a1)))) - t / 2.0
    }
}

/// Arrowhead at the end (angle `a`) of an arc, pointing along the direction of increasing angle.
fn sd_arrowhead(p: Vec2, c: Vec2, r: f32, a: f32, size: f32) -> f32 {
    let radial = (a.cos(), a.sin());
    let tangent = (-a.sin(), a.cos());
    let end = (c.0 + r * radial.0, c.1 + r * radial.1);
    let tip = (
        end.0 + tangent.0 * size * 1.1,
        end.1 + tangent.1 * size * 1.1,
    );
    let back = (
        end.0 - tangent.0 * size * 0.15,
        end.1 - tangent.1 * size * 0.15,
    );
    let b1 = (back.0 + radial.0 * size, back.1 + radial.1 * size);
    let b2 = (back.0 - radial.0 * size, back.1 - radial.1 * size);
    sd_triangle(p, tip, b1, b2)
}

/// Coverage (0..1) of a shape at signed distance `d`, for a pixel of width `px`.
fn coverage(d: f32, px: f32) -> f32 {
    (0.5 - d / px).clamp(0.0, 1.0)
}

/// Linear interpolation between two RGB colours.
fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

/// Draw the icon at `size` x `size` pixels as straight (non-premultiplied) RGBA.
fn render(size: u32) -> Vec<u8> {
    let px = 1.0 / size as f32; // one pixel in unit coordinates
    let detailed = size >= 32;
    let blue = [0.18, 0.50, 0.93]; // #2E80ED
    let purple = [0.48, 0.18, 0.97]; // #7B2EF7
    let center = (0.5, 0.5);
    let (ring_r, ring_t) = (0.285, 0.068);
    let deg = |d: f32| d * PI / 180.0;

    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let p = ((x as f32 + 0.5) * px, (y as f32 + 0.5) * px);

            // Background: rounded square with a diagonal gradient and a soft top highlight.
            let bg = sd_round_rect(p, center, (0.46, 0.46), 0.21);
            let bg_a = coverage(bg, px);
            let t = ((p.0 + p.1) / 2.0).clamp(0.0, 1.0);
            let mut rgb = mix(blue, purple, t);
            let gloss = (1.0 - p.1 * 1.6).max(0.0) * 0.18;
            rgb = mix(rgb, [1.0, 1.0, 1.0], gloss);

            // White foreground: play triangle, plus the circular arrows when big enough.
            let play = sd_triangle(p, (0.425, 0.355), (0.425, 0.645), (0.665, 0.5));
            let mut fg = play;
            if detailed {
                let arc1 = sd_arc(p, center, ring_r, ring_t, deg(200.0), deg(320.0));
                let arc2 = sd_arc(p, center, ring_r, ring_t, deg(20.0), deg(140.0));
                let head1 = sd_arrowhead(p, center, ring_r, deg(320.0), 0.075);
                let head2 = sd_arrowhead(p, center, ring_r, deg(140.0), 0.075);
                fg = fg.min(arc1).min(arc2).min(head1).min(head2);
            }
            let fg_a = coverage(fg, px) * bg_a;
            rgb = mix(rgb, [1.0, 1.0, 1.0], fg_a);

            out.extend(
                rgb.iter()
                    .map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8),
            );
            out.push((bg_a * 255.0).round() as u8);
        }
    }
    out
}

/// Encode RGBA pixels as a PNG.
fn encode_png(size: u32, rgba: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut bytes, size, size);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().expect("png header");
        writer.write_image_data(rgba).expect("png data");
    }
    bytes
}

/// Build an .ico file whose entries are PNG images (supported since Windows Vista).
///
/// Layout: ICONDIR (6 bytes), then one 16-byte ICONDIRENTRY per image, then the image data.
fn encode_ico(images: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut ico = Vec::new();
    ico.extend(0u16.to_le_bytes()); // reserved
    ico.extend(1u16.to_le_bytes()); // type: 1 = icon
    ico.extend((images.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * images.len() as u32;
    for (size, png) in images {
        let dim = if *size >= 256 { 0 } else { *size as u8 }; // 0 means 256
        ico.extend([dim, dim, 0, 0]); // width, height, palette colours, reserved
        ico.extend(1u16.to_le_bytes()); // colour planes
        ico.extend(32u16.to_le_bytes()); // bits per pixel
        ico.extend((png.len() as u32).to_le_bytes());
        ico.extend(offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for (_, png) in images {
        ico.extend(png);
    }
    ico
}

fn main() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
    fs::create_dir_all(&dir).expect("create assets/");

    let images: Vec<(u32, Vec<u8>)> = ICO_SIZES
        .iter()
        .map(|&s| (s, encode_png(s, &render(s))))
        .collect();
    fs::write(dir.join("icon.ico"), encode_ico(&images)).expect("write icon.ico");
    let big = &images.last().expect("at least one size").1;
    fs::write(dir.join("icon.png"), big).expect("write icon.png");

    println!(
        "wrote {} and icon.png ({} sizes)",
        dir.join("icon.ico").display(),
        images.len()
    );
}
