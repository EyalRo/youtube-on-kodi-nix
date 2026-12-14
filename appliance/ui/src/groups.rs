//! Artwork for the game group tiles on the home screen ("NES", "1983"): a stylized poster drawn
//! from the group's id alone, so no image files are needed and every group looks the same on
//! every run. System groups get a palette and motif per console family; year groups get a
//! synthwave sunset tinted by decade.

/// Poster size in pixels: the 200x300 tile at the 4K scale factor of 2.
pub const WIDTH: u32 = 400;
pub const HEIGHT: u32 = 600;

#[derive(Clone, Copy)]
enum Motif {
    /// A sun over a perspective grid (year groups).
    Sunset,
    /// Chunky pixel blocks (Nintendo's 8/16-bit line).
    Pixels,
    /// Diagonal speed stripes (Sega).
    Stripes,
    /// Concentric rings (handhelds and the rest).
    Rings,
}

struct Style {
    hue: f32,
    motif: Motif,
}

fn hash(s: &str) -> u32 {
    s.bytes().fold(2_166_136_261u32, |h, b| (h ^ u32::from(b)).wrapping_mul(16_777_619))
}

fn style(id: &str) -> Style {
    if let Some(year) = id.strip_prefix("games:year:").and_then(|y| y.parse::<i32>().ok()) {
        let hue = match year {
            ..=1979 => 28.0,
            1980..=1989 => 305.0,
            1990..=1999 => 178.0,
            2000..=2009 => 215.0,
            _ => 150.0,
        } + (year.rem_euclid(10) as f32) * 4.0;
        return Style { hue, motif: Motif::Sunset };
    }
    let system = id.strip_prefix("games:").unwrap_or(id);
    let (hue, motif) = match system {
        "nes" => (4.0, Motif::Pixels),
        "snes" => (265.0, Motif::Pixels),
        "n64" => (130.0, Motif::Pixels),
        "genesis" => (232.0, Motif::Stripes),
        "sms" => (356.0, Motif::Stripes),
        "gamegear" => (205.0, Motif::Stripes),
        "32x" => (285.0, Motif::Stripes),
        "gb" => (92.0, Motif::Rings),
        "gbc" => (322.0, Motif::Rings),
        "gba" => (248.0, Motif::Rings),
        "neogeo" => (48.0, Motif::Rings),
        "dos" => (190.0, Motif::Rings),
        other => ((hash(other) % 360) as f32, Motif::Rings),
    };
    Style { hue, motif }
}

fn hsv(h: f32, s: f32, v: f32) -> [f32; 3] {
    let h = h.rem_euclid(360.0) / 60.0;
    let c = v * s;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    [r + m, g + m, b + m]
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}

fn pixel(st: &Style, id: &str, x: f32, y: f32) -> [f32; 3] {
    // Unit coordinates: x in 0..1, y in 0..1 (top to bottom), square-corrected for shapes.
    let (u, v) = (x / WIDTH as f32, y / HEIGHT as f32);
    let aspect = HEIGHT as f32 / WIDTH as f32;
    let top = hsv(st.hue, 0.75, 0.18);
    let bottom = hsv(st.hue + 24.0, 0.65, 0.62);
    let mut c = mix(top, bottom, v);
    match st.motif {
        Motif::Sunset => {
            let (cx, cy, r) = (0.5, 0.42, 0.30);
            let d = ((u - cx) * aspect).hypot(v - cy);
            // Bars cut out of the lower half of the sun, widening toward the bottom.
            let bar = v > cy && ((v - cy) * 40.0).fract() < ((v - cy) / r).clamp(0.0, 1.0) * 0.75;
            if d < r * 0.95 && !bar {
                c = mix(hsv(st.hue + 50.0, 0.55, 1.0), hsv(st.hue - 30.0, 0.9, 0.95), (v - (cy - r)) / (2.0 * r));
            }
            if v > 0.62 {
                // Ground: dark, with a perspective grid.
                let depth = (v - 0.62) / 0.38;
                let line_h = (depth * depth * 9.0).fract() < 0.07 + 0.05 * depth;
                let spread = (u - 0.5) / (0.02 + depth);
                let line_v = (spread * 5.0).fract().abs() < 0.04 + 0.03 * depth;
                let ground = hsv(st.hue, 0.8, 0.10);
                c = if line_h || line_v { hsv(st.hue + 20.0, 0.55, 0.95) } else { ground };
            }
        }
        Motif::Pixels => {
            let (bx, by) = ((x / 40.0).floor(), (y / 40.0).floor());
            let n = hash(&format!("{id}{bx}{by}")) % 100;
            if n < 22 && v > 0.15 {
                c = mix(c, hsv(st.hue + 12.0, 0.5, 1.0), 0.25 + (n as f32) / 100.0);
            } else if n > 92 {
                c = mix(c, [0.0, 0.0, 0.0], 0.35);
            }
        }
        Motif::Stripes => {
            let t = (u * aspect + v) * 9.0;
            let band = t.fract();
            if band < 0.28 {
                c = mix(c, hsv(st.hue + 30.0, 0.5, 1.0), 0.32);
            } else if band > 0.84 {
                c = mix(c, [0.0, 0.0, 0.0], 0.28);
            }
        }
        Motif::Rings => {
            let (cx, cy) = (0.5, 0.45);
            let d = ((u - cx) * aspect).hypot(v - cy);
            let ring = (d * 11.0).fract();
            if d < 0.62 && ring < 0.42 {
                c = mix(c, hsv(st.hue + 20.0, 0.45, 1.0), 0.30 * (1.0 - d / 0.62));
            }
            if d < 0.08 {
                c = hsv(st.hue + 20.0, 0.3, 1.0);
            }
        }
    }
    // Vignette so the label stays readable.
    let edge = ((u - 0.5).abs() * 1.4).max((v - 0.5).abs()) * 2.0;
    mix(c, [0.0, 0.0, 0.0], (edge - 0.75).max(0.0) * 0.9)
}

/// RGBA pixels (row by row) of the poster for a group id such as `games:nes` or `games:year:1983`.
pub fn art(id: &str) -> Vec<u8> {
    let st = style(id);
    let mut out = Vec::with_capacity((WIDTH * HEIGHT * 4) as usize);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let c = pixel(&st, id, x as f32 + 0.5, y as f32 + 0.5);
            out.extend(c.iter().map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8));
            out.push(255);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn art_has_the_poster_size_and_is_deterministic() {
        let a = art("games:nes");
        assert_eq!(a.len(), (WIDTH * HEIGHT * 4) as usize);
        assert_eq!(a, art("games:nes"));
    }

    #[test]
    fn every_group_gets_its_own_picture_that_is_not_blank() {
        let ids = ["games:nes", "games:snes", "games:genesis", "games:sms", "games:year:1983", "games:year:1995", "games:atari2600"];
        let pics: Vec<Vec<u8>> = ids.iter().map(|i| art(i)).collect();
        for (i, p) in pics.iter().enumerate() {
            let first = &p[..4];
            assert!(p.chunks(4).any(|px| px != first), "{} is one flat colour", ids[i]);
            for q in &pics[i + 1..] {
                assert_ne!(p, q);
            }
        }
    }
}
