//! Canonical OKLab colour-space conversion, 128-bin quantization, and tolerance-bin lookup
//! shared across `phoenix-media`, `phoenix-eagle`, and `phoenix-desktop`.

/// OKLab coordinates for a colour: `l` (lightness, `0.0..=1.0`) and opponent
/// axes `a` (green/red) and `b` (blue/yellow), following Björn Ottosson's
/// definition with the updated (2021-01-25) matrices.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OkLab {
    pub l: f32,
    pub a: f32,
    pub b: f32,
}

/// Exact sRGB → OKLab in f64 (Ottosson's updated matrices; D65 white → `(1, 0, 0)`).
pub fn srgb_to_oklab_f64(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
    let r = srgb_to_linear(r);
    let g = srgb_to_linear(g);
    let b = srgb_to_linear(b);
    let l = 0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b;
    let m = 0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b;
    let s = 0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b;
    let l_ = l.cbrt();
    let m_ = m.cbrt();
    let s_ = s.cbrt();
    (
        0.2104542553 * l_ + 0.7936177850 * m_ - 0.0040720468 * s_,
        1.9779984951 * l_ - 2.4285922050 * m_ + 0.4505937099 * s_,
        0.0259040371 * l_ + 0.7827717662 * m_ - 0.8086757660 * s_,
    )
}

/// Converts an sRGB colour to exact OKLab coordinates.
///
/// Uses Ottosson's published matrices `M1` (linear sRGB → LMS) and `M2`
/// (cube-rooted LMS → OKLab), which map D65 white to `L = 1.0, a = 0.0, b = 0.0`.
pub fn srgb_to_oklab(r: u8, g: u8, b: u8) -> OkLab {
    let (l, a, b) = srgb_to_oklab_f64(r, g, b);
    OkLab {
        l: l as f32,
        a: a as f32,
        b: b as f32,
    }
}

/// Euclidean distance between two colours in OKLab space.
pub fn oklab_distance(a: OkLab, b: OkLab) -> f32 {
    let dl = a.l - b.l;
    let da = a.a - b.a;
    let db = a.b - b.b;
    (dl * dl + da * da + db * db).sqrt()
}

/// Quantizes an sRGB colour into a coarse OKLab bin (`0..=127`) for
/// roaring-bitmap colour filtering.
///
/// The exact OKLab coordinates are quantized deterministically into a 2-bit
/// lightness (`0..=3`), a 3-bit `a` axis (`0..=7`), and a 2-bit `b` axis
/// (`0..=3`), packed as `(L << 5) | (a << 2) | b` for 128 bins. Lightness is
/// clipped to `0.0..=1.0` and both opponent axes to `-0.4..=0.4`, the gamut
/// bounds for sRGB colours.
pub fn srgb_to_oklab_bin(r: u8, g: u8, b: u8) -> u8 {
    let (l, a, b) = srgb_to_oklab_f64(r, g, b);
    let l_bin = (l * 4.0).floor().clamp(0.0, 3.0) as u8;
    let a_bin = ((a + 0.4) / 0.8 * 8.0).floor().clamp(0.0, 7.0) as u8;
    let b_bin = ((b + 0.4) / 0.8 * 4.0).floor().clamp(0.0, 3.0) as u8;
    (l_bin << 5) | (a_bin << 2) | b_bin
}

/// Returns the OKLab palette bins (`0..128`) whose centre lies within `tolerance`
/// (`0..=100`, where `0` is own bin only and `100` is `0.45` OKLab units) of `(r, g, b)`.
/// Always contains the colour's own bin.
pub fn oklab_bins_within_tolerance(r: u8, g: u8, b: u8, tolerance: u8) -> Vec<u8> {
    let target = srgb_to_oklab(r, g, b);
    let own = srgb_to_oklab_bin(r, g, b);
    // 0 → 0.0 (own bin only), 100 → 0.45 OKLab units.
    let radius = f32::from(tolerance.min(100)) / 100.0 * 0.45;
    (0u8..128)
        .filter(|&bin| {
            if bin == own {
                return true;
            }
            let l = f32::from(bin >> 5) / 4.0 + 0.125;
            let a = -0.4 + (f32::from((bin >> 2) & 7) + 0.5) * 0.1;
            let b = -0.4 + (f32::from(bin & 3) + 0.5) * 0.2;
            oklab_distance(target, OkLab { l, a, b }) <= radius
        })
        .collect()
}

/// sRGB channel (`0..=255`) → linear-light sRGB.
fn srgb_to_linear(c: u8) -> f64 {
    let c = f64::from(c) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tolerance_zero_returns_only_own_bin() {
        let own = srgb_to_oklab_bin(220, 40, 60);
        assert_eq!(oklab_bins_within_tolerance(220, 40, 60, 0), vec![own]);
    }

    #[test]
    fn tolerance_is_monotonic_and_always_includes_own_bin() {
        let own = srgb_to_oklab_bin(64, 140, 220);
        let tight = oklab_bins_within_tolerance(64, 140, 220, 20);
        let loose = oklab_bins_within_tolerance(64, 140, 220, 75);
        assert!(tight.contains(&own));
        assert!(loose.contains(&own));
        assert!(loose.len() >= tight.len());
    }
}
