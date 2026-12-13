//! The interface's colours: the built-in set, or one drawn from a background
//! image so the two belong together.
//!
//! Everything here is plain arithmetic on pixels, with no window in sight, so
//! it can be tested without one.

/// An opaque colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

/// Every colour the interface uses, from the window background to the accent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub bg: Rgb,
    pub surface: Rgb,
    pub raised: Rgb,
    pub border: Rgb,
    pub border_strong: Rgb,
    pub fg: Rgb,
    pub fg_muted: Rgb,
    pub fg_dim: Rgb,
    pub accent: Rgb,
    pub accent_lit: Rgb,
    pub accent_press: Rgb,
}

/// White text sits on the accent, so the accent must stay this far from white.
/// 3.5 is a little over the 3:1 asked of large or bold text.
const MIN_ACCENT_CONTRAST: f32 = 3.5;

/// An image needs at least this share of clearly coloured pixels before its
/// colour is worth following; below it the picture is grey in all but name.
const MIN_VIVID_SHARE: f32 = 0.03;

impl Palette {
    /// Near-black surfaces with the logo's electric blue as the one accent:
    /// the look without a background.
    pub const fn built_in() -> Self {
        Palette {
            bg: Rgb(0x08, 0x09, 0x0e),
            surface: Rgb(0x0e, 0x10, 0x18),
            raised: Rgb(0x16, 0x19, 0x25),
            border: Rgb(0x1f, 0x23, 0x33),
            border_strong: Rgb(0x30, 0x36, 0x50),
            fg: Rgb(0xec, 0xee, 0xf6),
            fg_muted: Rgb(0x9a, 0xa0, 0xb8),
            fg_dim: Rgb(0x60, 0x66, 0x7e),
            accent: Rgb(0x2b, 0x65, 0xf5),
            accent_lit: Rgb(0x4f, 0x86, 0xff),
            accent_press: Rgb(0x1c, 0x4a, 0xc8),
        }
    }

    /// A dark palette built around one hue (0..360): surfaces carry a trace
    /// of it, and the accent carries it in full.
    pub fn from_hue(hue: f32) -> Self {
        // Darken the accent until white text on it is readable. Yellows and
        // greens are bright at a lightness where reds and blues are not, so
        // one fixed lightness cannot serve every hue.
        let mut light = 0.56;
        while light > 0.24 && contrast_with_white(hsl(hue, 0.72, light)) < MIN_ACCENT_CONTRAST {
            light -= 0.02;
        }
        Palette {
            bg: hsl(hue, 0.22, 0.045),
            surface: hsl(hue, 0.20, 0.075),
            raised: hsl(hue, 0.18, 0.115),
            border: hsl(hue, 0.18, 0.16),
            border_strong: hsl(hue, 0.16, 0.24),
            fg: hsl(hue, 0.14, 0.94),
            fg_muted: hsl(hue, 0.10, 0.66),
            fg_dim: hsl(hue, 0.08, 0.43),
            accent: hsl(hue, 0.72, light),
            accent_lit: hsl(hue, 0.80, (light + 0.08).min(0.70)),
            accent_press: hsl(hue, 0.72, light - 0.08),
        }
    }

    /// A palette drawn from an image's pixels, given as RGBA bytes. `None`
    /// when the image has no colour worth following.
    pub fn from_rgba(pixels: &[u8]) -> Option<Self> {
        dominant_hue(pixels).map(Palette::from_hue)
    }
}

/// The hue that carries the most colour in an image, in degrees.
///
/// Pixels vote for their hue according to how saturated and bright they are,
/// with saturation weighted heavily, so a small patch of strong colour
/// outweighs a wide stretch of nearly grey. Transparent, washed-out and near-black pixels do not vote at all.
pub fn dominant_hue(pixels: &[u8]) -> Option<f32> {
    const BUCKETS: usize = 36;
    let mut weight = [0f32; BUCKETS];
    // unit vectors, so a bucket's mean hue survives the wrap at 360
    let mut sum_x = [0f32; BUCKETS];
    let mut sum_y = [0f32; BUCKETS];
    let (mut seen, mut vivid) = (0u32, 0u32);

    for px in pixels.chunks_exact(4) {
        if px[3] < 128 {
            continue;
        }
        seen += 1;
        let (h, s, v) = hsv(Rgb(px[0], px[1], px[2]));
        if s < 0.25 || v < 0.20 {
            continue;
        }
        vivid += 1;
        // saturation counts twice over: a barely coloured pixel is not a
        // third as colourful as a vivid one, it is hardly coloured at all
        let w = s * s * v;
        let b = ((h / 360.0 * BUCKETS as f32) as usize).min(BUCKETS - 1);
        weight[b] += w;
        sum_x[b] += w * h.to_radians().cos();
        sum_y[b] += w * h.to_radians().sin();
    }

    if seen == 0 || (vivid as f32) < seen as f32 * MIN_VIVID_SHARE {
        return None;
    }

    // judge each bucket together with its neighbours, so a hue that straddles
    // a boundary is not split into two weaker votes
    let around = |b: usize| [(b + BUCKETS - 1) % BUCKETS, b, (b + 1) % BUCKETS];
    let best = (0..BUCKETS)
        .max_by(|a, b| {
            let wa: f32 = around(*a).iter().map(|i| weight[*i]).sum();
            let wb: f32 = around(*b).iter().map(|i| weight[*i]).sum();
            wa.total_cmp(&wb)
        })
        .unwrap_or(0);

    let x: f32 = around(best).iter().map(|i| sum_x[*i]).sum();
    let y: f32 = around(best).iter().map(|i| sum_y[*i]).sum();
    let hue = y.atan2(x).to_degrees();
    Some(if hue < 0.0 { hue + 360.0 } else { hue })
}

/// Hue (0..360), saturation and value (0..1) of a colour.
fn hsv(c: Rgb) -> (f32, f32, f32) {
    let (r, g, b) = (c.0 as f32 / 255.0, c.1 as f32 / 255.0, c.2 as f32 / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let h = if d == 0.0 {
        0.0
    } else if max == r {
        60.0 * (((g - b) / d).rem_euclid(6.0))
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    let s = if max == 0.0 { 0.0 } else { d / max };
    (h, s, max)
}

/// A colour from hue (degrees), saturation and lightness (0..1).
pub fn hsl(hue: f32, sat: f32, light: f32) -> Rgb {
    let h = hue.rem_euclid(360.0) / 60.0;
    let c = (1.0 - (2.0 * light - 1.0).abs()) * sat;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = light - c / 2.0;
    let to8 = |v: f32| ((v + m).clamp(0.0, 1.0) * 255.0).round() as u8;
    Rgb(to8(r), to8(g), to8(b))
}

/// Relative luminance, as the contrast guidelines define it.
pub fn luminance(c: Rgb) -> f32 {
    let lin = |v: u8| {
        let v = v as f32 / 255.0;
        if v <= 0.03928 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * lin(c.0) + 0.7152 * lin(c.1) + 0.0722 * lin(c.2)
}

/// Contrast ratio between white and `c`, from 1 (none) to 21.
pub fn contrast_with_white(c: Rgb) -> f32 {
    1.05 / (luminance(c) + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n` opaque pixels of one colour.
    fn solid(c: Rgb, n: usize) -> Vec<u8> {
        [c.0, c.1, c.2, 255].repeat(n)
    }

    fn hue_of(c: Rgb) -> f32 {
        hsv(c).0
    }

    /// Distance between two hues going the short way round the wheel.
    fn hue_gap(a: f32, b: f32) -> f32 {
        let d = (a - b).abs() % 360.0;
        d.min(360.0 - d)
    }

    #[test]
    fn a_red_image_gives_a_red_accent_and_a_blue_one_a_blue_accent() {
        let red = Palette::from_rgba(&solid(Rgb(200, 20, 30), 400)).expect("red is a colour");
        assert!(hue_gap(hue_of(red.accent), 357.0) < 12.0, "{:?}", red.accent);
        let blue = Palette::from_rgba(&solid(Rgb(30, 60, 210), 400)).expect("blue is a colour");
        assert!(hue_gap(hue_of(blue.accent), 230.0) < 12.0, "{:?}", blue.accent);
    }

    #[test]
    fn a_grey_or_empty_image_has_no_colour_to_follow() {
        assert_eq!(Palette::from_rgba(&solid(Rgb(120, 120, 120), 400)), None);
        assert_eq!(Palette::from_rgba(&solid(Rgb(8, 8, 10), 400)), None);
        assert_eq!(Palette::from_rgba(&[]), None);
    }

    #[test]
    fn a_small_patch_of_strong_colour_outvotes_a_wide_dull_one() {
        // mostly muted olive, with a tenth of it vivid crimson
        let mut px = solid(Rgb(110, 110, 80), 900);
        px.extend(solid(Rgb(230, 15, 40), 100));
        let hue = dominant_hue(&px).expect("there is colour here");
        assert!(hue_gap(hue, 353.0) < 12.0, "got {hue}");
    }

    #[test]
    fn transparent_pixels_do_not_vote() {
        // a transparent sea of green around an opaque blue mark
        let mut px = [0u8, 255, 0, 0].repeat(900);
        px.extend(solid(Rgb(20, 40, 220), 100));
        let hue = dominant_hue(&px).expect("the mark has colour");
        assert!(hue_gap(hue, 234.0) < 12.0, "got {hue}");
    }

    #[test]
    fn a_hue_that_straddles_the_wrap_at_zero_is_found_whole() {
        // reds either side of 0 degrees must not be split into two weak votes
        let mut px = solid(hsl(356.0, 0.9, 0.5), 300);
        px.extend(solid(hsl(4.0, 0.9, 0.5), 300));
        px.extend(solid(hsl(120.0, 0.9, 0.5), 400));
        let hue = dominant_hue(&px).expect("colour");
        assert!(hue_gap(hue, 0.0) < 8.0, "got {hue}");
    }

    #[test]
    fn white_text_is_readable_on_the_accent_whatever_the_hue() {
        for step in 0..72 {
            let hue = step as f32 * 5.0;
            let p = Palette::from_hue(hue);
            assert!(
                contrast_with_white(p.accent) >= MIN_ACCENT_CONTRAST,
                "hue {hue}: accent {:?} has contrast {}",
                p.accent,
                contrast_with_white(p.accent)
            );
        }
    }

    #[test]
    fn surfaces_stay_dark_and_step_up_in_order_whatever_the_hue() {
        for step in 0..36 {
            let p = Palette::from_hue(step as f32 * 10.0);
            let steps = [p.bg, p.surface, p.raised, p.border, p.border_strong];
            assert!(steps.windows(2).all(|w| luminance(w[0]) < luminance(w[1])), "{steps:?}");
            assert!(luminance(p.border_strong) < 0.08, "panels must stay dark: {:?}", p.border_strong);
            // and the text must stay readable on them
            assert!(luminance(p.fg) > 0.75 && luminance(p.fg_muted) > 0.30, "{p:?}");
        }
    }

    #[test]
    fn hsl_round_trips_the_obvious_colours() {
        assert_eq!(hsl(0.0, 1.0, 0.5), Rgb(255, 0, 0));
        assert_eq!(hsl(120.0, 1.0, 0.5), Rgb(0, 255, 0));
        assert_eq!(hsl(240.0, 1.0, 0.5), Rgb(0, 0, 255));
        assert_eq!(hsl(0.0, 0.0, 1.0), Rgb(255, 255, 255));
        assert_eq!(hsl(200.0, 0.0, 0.0), Rgb(0, 0, 0));
    }
}
