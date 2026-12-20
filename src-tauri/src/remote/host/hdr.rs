//! A display in HDR for a controller that sees SDR: telling which one it is,
//! and the maths that turns the desktop of Windows (FP16 scRGB, where SDR
//! white is 80 nits times the "SDR content brightness" setting) into the 8-bit
//! BT.709 picture the encoders expect. The graphics card runs `hdr.hlsl`; the
//! functions here are its reference, and a test keeps both the same.

// The reference maths is run by the tests only: the card runs the shader.
#![cfg_attr(not(test), allow(dead_code))]

/// The shader, compiled when a display is found to be in HDR.
#[cfg(windows)]
pub const SHADER: &str = include_str!("hdr.hlsl");

// Constants of the shader, see `hdr.hlsl`.
const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];
const SRGB_LINEAR_END: f32 = 0.003_130_8;
const SRGB_LINEAR_SLOPE: f32 = 12.92;
const SRGB_SCALE: f32 = 1.055;
const SRGB_OFFSET: f32 = 0.055;
const SRGB_GAMMA: f32 = 2.4;

/// `DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`: what a display in HDR10 mode
/// reports. A display with a wide gamut but in SDR reports something else, and
/// an FP16 desktop alone does not mean HDR.
const DXGI_HDR10_FULL: i32 = 12;
/// The same with studio range.
const DXGI_HDR10_STUDIO: i32 = 14;

/// Whether a `DXGI_COLOR_SPACE_TYPE` from `IDXGIOutput6::GetDesc1` is HDR.
pub fn is_hdr_colour_space(space: i32) -> bool {
    matches!(space, DXGI_HDR10_FULL | DXGI_HDR10_STUDIO)
}

/// The factor that brings the white of SDR programs to 1.0, from the "SDR
/// white level" Windows reports: 1000 is 80 nits, the white of scRGB 1.0.
/// A level that cannot be right is taken as the default.
pub fn white_scale(level: u32) -> f32 {
    if (1000..=20_000).contains(&level) {
        1000.0 / level as f32
    } else {
        1.0
    }
}

/// The sRGB transfer curve, from linear to what an SDR screen takes.
pub fn srgb_encode(x: f32) -> f32 {
    if x <= SRGB_LINEAR_END {
        SRGB_LINEAR_SLOPE * x
    } else {
        SRGB_SCALE * x.powf(1.0 / SRGB_GAMMA) - SRGB_OFFSET
    }
}

/// Linear BT.709 colour, scaled to SDR white 1.0, to what fits an SDR screen.
/// Whatever is in range stays as it is.
pub fn tone_map(rgb: [f32; 3]) -> [f32; 3] {
    if !rgb.iter().all(|v| v.is_finite()) {
        return [0.0; 3];
    }
    let luma = rgb[0] * LUMA[0] + rgb[1] * LUMA[1] + rgb[2] * LUMA[2];
    let low = rgb[0].min(rgb[1]).min(rgb[2]);
    let mut c = rgb;
    if low < 0.0 {
        // Outside of BT.709: move towards grey until nothing is negative.
        if luma <= 0.0 {
            return [0.0; 3];
        }
        let keep = luma / (luma - low);
        c = c.map(|v| luma + (v - luma) * keep);
    }
    let high = c[0].max(c[1]).max(c[2]);
    if high > 1.0 {
        // Brighter than SDR white: dim, keeping the hue.
        c = c.map(|v| v / high);
    }
    c
}

/// One scRGB pixel to the 8-bit sRGB values of the picture.
pub fn scrgb_to_sdr(rgb: [f32; 3], scale: f32) -> [u8; 3] {
    tone_map(rgb.map(|v| v * scale)).map(|v| (srgb_encode(v.clamp(0.0, 1.0)) * 255.0 + 0.5) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_hdr10_spaces_are_hdr() {
        assert!(is_hdr_colour_space(12));
        assert!(is_hdr_colour_space(14));
        // sRGB, scRGB, and BT.2020 SDR.
        for sdr in [0, 1, 2, 3, 10] {
            assert!(!is_hdr_colour_space(sdr), "{sdr}");
        }
    }

    #[test]
    fn white_level_one_to_one_at_80_nits() {
        assert_eq!(white_scale(1000), 1.0);
        // 240 nits: scRGB 3.0 is white.
        assert!((white_scale(3000) - 1.0 / 3.0).abs() < 1e-6);
        // Nonsense does not scale at all.
        assert_eq!(white_scale(0), 1.0);
        assert_eq!(white_scale(999), 1.0);
        assert_eq!(white_scale(u32::MAX), 1.0);
    }

    #[test]
    fn sdr_content_passes_unchanged() {
        for v in [0.0, 0.01, 0.2, 0.5, 0.8, 1.0] {
            assert_eq!(tone_map([v, v * 0.5, v * 0.25]), [v, v * 0.5, v * 0.25]);
        }
        // SDR white at a brightness of 240 nits is plain white.
        assert_eq!(scrgb_to_sdr([3.0, 3.0, 3.0], white_scale(3000)), [255; 3]);
        assert_eq!(scrgb_to_sdr([0.0; 3], 1.0), [0; 3]);
    }

    #[test]
    fn srgb_curve_matches_known_values() {
        assert_eq!(srgb_encode(0.0), 0.0);
        assert!((srgb_encode(1.0) - 1.0).abs() < 1e-6);
        // Mid grey 0.18 is 118 of 255.
        assert_eq!((srgb_encode(0.18) * 255.0).round() as u8, 118);
        // Continuous at the joint.
        let joint = srgb_encode(SRGB_LINEAR_END);
        let after = srgb_encode(SRGB_LINEAR_END + 1e-6);
        assert!((joint - after).abs() < 1e-3);
    }

    #[test]
    fn highlights_keep_their_hue_and_stay_in_range() {
        let out = tone_map([4.0, 2.0, 0.4]);
        assert_eq!(out[0], 1.0);
        assert!((out[1] - 0.5).abs() < 1e-6 && (out[2] - 0.1).abs() < 1e-6);
        for v in [1.5, 10.0, 65_504.0] {
            let out = tone_map([v, v, v]);
            assert!(out.iter().all(|c| (0.0..=1.0).contains(c)), "{out:?}");
        }
    }

    #[test]
    fn outside_the_gamut_goes_to_grey_not_to_black() {
        let out = tone_map([0.8, 0.5, -0.2]);
        assert!(out.iter().all(|c| *c >= -1e-6), "{out:?}");
        let low = out[0].min(out[1]).min(out[2]);
        assert!(low.abs() < 1e-6);
        // Brightness is kept.
        let luma = |c: [f32; 3]| c[0] * LUMA[0] + c[1] * LUMA[1] + c[2] * LUMA[2];
        assert!((luma(out) - luma([0.8, 0.5, -0.2])).abs() < 1e-5);
        assert_eq!(tone_map([-1.0, -1.0, -1.0]), [0.0; 3]);
    }

    #[test]
    fn broken_pixels_are_black() {
        assert_eq!(tone_map([f32::NAN, 1.0, 1.0]), [0.0; 3]);
        assert_eq!(tone_map([f32::INFINITY, 1.0, 1.0]), [0.0; 3]);
    }

    /// The value of `static const float NAME = value;` in the shader.
    fn shader_constant(shader: &str, name: &str) -> f32 {
        let head = format!("static const float {name} = ");
        let rest = shader
            .split(head.as_str())
            .nth(1)
            .unwrap_or_else(|| panic!("{name} is not in the shader"));
        rest.split(';').next().unwrap().trim().parse().unwrap()
    }

    #[test]
    fn the_shader_has_the_constants_of_the_reference() {
        let shader = include_str!("hdr.hlsl");
        let constants = [
            ("LUMA_R", LUMA[0]),
            ("LUMA_G", LUMA[1]),
            ("LUMA_B", LUMA[2]),
            ("SRGB_LINEAR_END", SRGB_LINEAR_END),
            ("SRGB_LINEAR_SLOPE", SRGB_LINEAR_SLOPE),
            ("SRGB_SCALE", SRGB_SCALE),
            ("SRGB_OFFSET", SRGB_OFFSET),
            ("SRGB_GAMMA", SRGB_GAMMA),
        ];
        for (name, value) in constants {
            assert_eq!(shader_constant(shader, name), value, "{name}");
        }
        // Every constant of the shader is covered.
        assert_eq!(
            shader.matches("static const float").count(),
            constants.len()
        );
    }

    #[test]
    fn the_shader_does_the_same_steps() {
        // What cannot be run here is at least kept from drifting away.
        let shader = include_str!("hdr.hlsl");
        for step in [
            "luma / (luma - low)",
            "c / high",
            "pow(x, 1.0 / SRGB_GAMMA)",
            "white_scale",
            "isfinite",
        ] {
            assert!(shader.contains(step), "{step}");
        }
    }
}
