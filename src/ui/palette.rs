use adw::gtk::{self, gdk, prelude::*};

/// Dominant canvas color extracted from a media backdrop's dissolve perimeter
/// (left & bottom edges) in perceptual OKLab space, calibrated for seamless
/// blending and WCAG AAA contrast.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CanvasPalette {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub is_light: bool,
}

impl CanvasPalette {
    pub fn rgba(self) -> gdk::RGBA {
        gdk::RGBA::new(self.r, self.g, self.b, 1.0)
    }

    pub fn css_rgb(self) -> String {
        format!(
            "rgb({}, {}, {})",
            (self.r.clamp(0.0, 1.0) * 255.0).round() as u8,
            (self.g.clamp(0.0, 1.0) * 255.0).round() as u8,
            (self.b.clamp(0.0, 1.0) * 255.0).round() as u8,
        )
    }

    pub fn extract_from_texture(texture: &gdk::Texture) -> Option<Self> {
        let width = usize::try_from(texture.width()).ok()?;
        let height = usize::try_from(texture.height()).ok()?;
        if width == 0 || height == 0 {
            return None;
        }
        let stride = width.checked_mul(4)?;
        let byte_len = stride.checked_mul(height)?;
        let mut bytes = vec![0u8; byte_len];
        texture.download(&mut bytes, stride);
        Self::extract_from_argb32_premultiplied(&bytes, width, height, stride)
    }

    /// Extract the dominant palette directly from native-endian premultiplied
    /// `CAIRO_FORMAT_ARGB32` pixels (as written by `gdk::Texture::download`),
    /// unpacking only the ~640 sampled pixels instead of the entire image.
    pub fn extract_from_argb32_premultiplied(
        argb: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> Option<Self> {
        let row_bytes = width.checked_mul(4)?;
        if width == 0 || height == 0 || stride < row_bytes {
            return None;
        }
        let required = (height - 1).checked_mul(stride)?.checked_add(row_bytes)?;
        if argb.len() < required {
            return None;
        }
        Self::extract_from_sampler(width, height, |x, y| {
            let idx = y * stride + x * 4;
            let px = u32::from_ne_bytes([argb[idx], argb[idx + 1], argb[idx + 2], argb[idx + 3]]);
            let a = ((px >> 24) & 0xff) as u8;
            if a < 128 {
                return None;
            }
            let mut r = ((px >> 16) & 0xff) as u8;
            let mut g = ((px >> 8) & 0xff) as u8;
            let mut b = (px & 0xff) as u8;
            if a < 255 {
                let af = a as f32 / 255.0;
                r = ((r as f32 / af).round()).clamp(0.0, 255.0) as u8;
                g = ((g as f32 / af).round()).clamp(0.0, 255.0) as u8;
                b = ((b as f32 / af).round()).clamp(0.0, 255.0) as u8;
            }
            Some((r, g, b))
        })
    }

    /// Extract the dominant color from tightly packed opaque RGB pixels
    /// (`width * height * 3` bytes) without converting to RGBA.
    pub fn extract_from_rgb(rgb: &[u8], width: usize, height: usize) -> Option<Self> {
        let required = width.checked_mul(height)?.checked_mul(3)?;
        if width == 0 || height == 0 || rgb.len() < required {
            return None;
        }
        Self::extract_from_sampler(width, height, |x, y| {
            let idx = (y * width + x) * 3;
            Some((rgb[idx], rgb[idx + 1], rgb[idx + 2]))
        })
    }

    /// Extract the dominant color from the backdrop's actual dissolve edges
    /// (left 28% and bottom 32%) using perceptual OKLab k-means (K = 4).
    ///
    /// Anchoring to the dissolve perimeter guarantees the solid page canvas
    /// matches the pixels fading into it (eliminating color clashes), while
    /// keeping dark canvases deep and atmospheric rather than washed-out.
    pub fn extract_from_rgba(rgba: &[u8], width: usize, height: usize) -> Option<Self> {
        let required = width.checked_mul(height)?.checked_mul(4)?;
        if width == 0 || height == 0 || rgba.len() < required {
            return None;
        }
        Self::extract_from_sampler(width, height, |x, y| {
            let idx = (y * width + x) * 4;
            (rgba[idx + 3] >= 128).then_some((rgba[idx], rgba[idx + 1], rgba[idx + 2]))
        })
    }

    fn extract_from_sampler<F>(width: usize, height: usize, mut sample_pixel: F) -> Option<Self>
    where
        F: FnMut(usize, usize) -> Option<(u8, u8, u8)>,
    {
        if width == 0 || height == 0 {
            return None;
        }

        let step_x = (width / 32).max(1);
        let step_y = (height / 20).max(1);

        let mut perimeter: Vec<[f64; 3]> = Vec::with_capacity(320);
        let mut lum_sum = 0.0_f64;
        let mut chroma_sum = 0.0_f64;
        let mut total_samples = 0usize;

        let mut y = 0;
        while y < height {
            let y_norm = y as f64 / height as f64;
            let on_bottom = y_norm >= 0.68;
            let mut x = 0;
            while x < width {
                if let Some((r, g, b)) = sample_pixel(x, y) {
                    let r = r as f64 / 255.0;
                    let g = g as f64 / 255.0;
                    let b = b as f64 / 255.0;
                    let lab = srgb_to_oklab(r, g, b);
                    let chroma = (lab[1] * lab[1] + lab[2] * lab[2]).sqrt();
                    lum_sum += relative_luminance(r, g, b);
                    chroma_sum += chroma;
                    total_samples += 1;

                    let x_norm = x as f64 / width as f64;
                    if on_bottom || x_norm <= 0.28 {
                        perimeter.push(lab);
                    }
                }
                x += step_x;
            }
            y += step_y;
        }

        if total_samples == 0 || perimeter.is_empty() {
            return None;
        }

        let avg_lum = lum_sum / total_samples as f64;
        let avg_chroma = chroma_sum / total_samples as f64;

        // Deterministic k-means++ (K = 4) over the perimeter dissolve zone.
        const K: usize = 4;
        let mut centroids: Vec<[f64; 3]> = Vec::with_capacity(K);
        centroids.push(perimeter[perimeter.len() / 2]);
        while centroids.len() < K {
            let mut best_idx = 0;
            let mut best_dist = -1.0_f64;
            for (i, sample) in perimeter.iter().enumerate() {
                let min_d = centroids
                    .iter()
                    .map(|c| oklab_dist_sq(*sample, *c))
                    .fold(f64::INFINITY, f64::min);
                if min_d > best_dist {
                    best_dist = min_d;
                    best_idx = i;
                }
            }
            if best_dist <= 1e-9 {
                break;
            }
            centroids.push(perimeter[best_idx]);
        }

        let k = centroids.len();
        let mut counts = vec![0usize; k];
        for _ in 0..7 {
            let mut sums = vec![[0.0_f64; 3]; k];
            counts.fill(0);
            for sample in &perimeter {
                let mut best_c = 0;
                let mut best_d = f64::INFINITY;
                for (ci, c) in centroids.iter().enumerate() {
                    let d = oklab_dist_sq(*sample, *c);
                    if d < best_d {
                        best_d = d;
                        best_c = ci;
                    }
                }
                counts[best_c] += 1;
                sums[best_c][0] += sample[0];
                sums[best_c][1] += sample[1];
                sums[best_c][2] += sample[2];
            }
            for ci in 0..k {
                if counts[ci] > 0 {
                    let cnt = counts[ci] as f64;
                    centroids[ci] = [sums[ci][0] / cnt, sums[ci][1] / cnt, sums[ci][2] / cnt];
                }
            }
        }

        // Pick the truly dominant perimeter cluster (weighted heavily by actual
        // pixel share so the edge melt matches reality, with only a gentle nudge
        // away from tiny pure-black letterbox strips).
        let n = perimeter.len() as f64;
        let mut best_lab = centroids[0];
        let mut best_score = f64::NEG_INFINITY;
        for (ci, lab) in centroids.iter().enumerate() {
            let share = counts[ci] as f64 / n;
            if share < 0.05 {
                continue;
            }
            let c = (lab[1] * lab[1] + lab[2] * lab[2]).sqrt();
            // Mildly prefer non-crushed tones when two clusters have similar share.
            let vitality = if lab[0] < 0.08 { 0.80 } else { 1.0 + c * 1.4 };
            let score = share * vitality;
            if score > best_score {
                best_score = score;
                best_lab = *lab;
            }
        }

        Some(calibrate_oklab(best_lab, avg_lum, avg_chroma))
    }
}

fn calibrate_oklab(lab: [f64; 3], avg_lum: f64, avg_chroma: f64) -> CanvasPalette {
    let l_in = lab[0];
    let c_in = (lab[1] * lab[1] + lab[2] * lab[2]).sqrt();
    let h_rad = lab[2].atan2(lab[1]);
    let h_deg = h_rad.to_degrees().rem_euclid(360.0);

    // Only genuinely high-key white/snowy neutral backdrops flip to a light
    // editorial canvas; normal daylight outdoor scenes stay rich & cinematic.
    let use_light = avg_lum > 0.64 && avg_chroma < 0.032 && l_in > 0.74;
    if use_light {
        let target_c = c_in.min(0.020);
        let mut target_l = l_in.clamp(0.78, 0.87);
        let dark_ink = relative_luminance(0.075, 0.082, 0.094);
        let mut rgb = oklab_to_srgb(target_l, target_c * h_rad.cos(), target_c * h_rad.sin());
        while contrast_ratio(relative_luminance(rgb.0, rgb.1, rgb.2), dark_ink) < 7.0
            && target_l < 0.92
        {
            target_l = (target_l + 0.02).min(0.92);
            rgb = oklab_to_srgb(target_l, target_c * h_rad.cos(), target_c * h_rad.sin());
        }
        return CanvasPalette {
            r: rgb.0 as f32,
            g: rgb.1 as f32,
            b: rgb.2 as f32,
            is_light: true,
        };
    }

    // Deep, rich cinematic dark canvas:
    // - Keep lightness genuinely deep (0.18..0.29) so backdrops melt into a
    //   luxurious dark ground rather than chalky mid-tones.
    // - Preserve bold chromatic hues (RDR2 crimson, Guardians berry, twilight navy)
    //   while keeping yellow-green / olive foliage refined dark slate-forest.
    let max_chroma = if (82.0..=142.0).contains(&h_deg) {
        0.026
    } else if (48.0..82.0).contains(&h_deg) {
        0.044
    } else {
        0.130
    };
    let target_c = c_in.min(max_chroma);
    let mut target_l = if l_in <= 0.28 {
        l_in.clamp(0.17, 0.28)
    } else {
        (0.22 + (l_in - 0.28) * 0.10).clamp(0.20, 0.29)
    };
    let mut rgb = oklab_to_srgb(target_l, target_c * h_rad.cos(), target_c * h_rad.sin());
    while contrast_ratio(1.0, relative_luminance(rgb.0, rgb.1, rgb.2)) < 7.5 && target_l > 0.16 {
        target_l = (target_l - 0.015).max(0.16);
        rgb = oklab_to_srgb(target_l, target_c * h_rad.cos(), target_c * h_rad.sin());
    }

    CanvasPalette {
        r: rgb.0 as f32,
        g: rgb.1 as f32,
        b: rgb.2 as f32,
        is_light: false,
    }
}

fn oklab_dist_sq(a: [f64; 3], b: [f64; 3]) -> f64 {
    let dl = a[0] - b[0];
    let da = a[1] - b[1];
    let db = a[2] - b[2];
    dl * dl + da * da + db * db
}

fn srgb_to_linear(c: f64) -> f64 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(c: f64) -> f64 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.0031308 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

fn srgb_to_oklab(r: f64, g: f64, b: f64) -> [f64; 3] {
    let lr = srgb_to_linear(r);
    let lg = srgb_to_linear(g);
    let lb = srgb_to_linear(b);

    let l = (0.4122214708 * lr + 0.5363325363 * lg + 0.0514459929 * lb).cbrt();
    let m = (0.2119034982 * lr + 0.6806995451 * lg + 0.1073969566 * lb).cbrt();
    let s = (0.0883024619 * lr + 0.2817188376 * lg + 0.6299787005 * lb).cbrt();

    [
        0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
        1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
        0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s,
    ]
}

fn oklab_to_srgb(l: f64, a: f64, b: f64) -> (f64, f64, f64) {
    let l_ = (l + 0.3963377774 * a + 0.2158037573 * b).powi(3);
    let m_ = (l - 0.1055613458 * a - 0.0638541728 * b).powi(3);
    let s_ = (l - 0.0894841775 * a - 1.2914855480 * b).powi(3);

    let lr = 4.0767416621 * l_ - 3.3077115913 * m_ + 0.2309699292 * s_;
    let lg = -1.2684380046 * l_ + 2.6097574011 * m_ - 0.3413193965 * s_;
    let lb = -0.0041960863 * l_ - 0.7034186147 * m_ + 1.7076147010 * s_;

    (linear_to_srgb(lr), linear_to_srgb(lg), linear_to_srgb(lb))
}

pub fn relative_luminance(r: f64, g: f64, b: f64) -> f64 {
    0.2126 * srgb_to_linear(r) + 0.7152 * srgb_to_linear(g) + 0.0722 * srgb_to_linear(b)
}

pub fn contrast_ratio(l1: f64, l2: f64) -> f64 {
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

/// Apply `.canvas-light` or `.canvas-dark` to `widget` according to `palette`.
/// Passing `None` removes both overrides so the widget inherits system theme colors.
pub fn apply_polarity_class(widget: &impl IsA<gtk::Widget>, palette: Option<CanvasPalette>) {
    match palette {
        Some(p) if p.is_light => {
            widget.remove_css_class("canvas-dark");
            widget.add_css_class("canvas-light");
        }
        Some(_) => {
            widget.remove_css_class("canvas-light");
            widget.add_css_class("canvas-dark");
        }
        None => {
            widget.remove_css_class("canvas-light");
            widget.remove_css_class("canvas-dark");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_rgba(r: u8, g: u8, b: u8) -> Vec<u8> {
        [r, g, b, 255].repeat(64 * 36)
    }

    #[test]
    fn crimson_backdrop_produces_rich_dark_canvas_with_aaa_white_contrast() {
        let palette = CanvasPalette::extract_from_rgba(&solid_rgba(186, 36, 26), 64, 36).unwrap();
        assert!(!palette.is_light);
        assert!(palette.r > palette.g * 1.6 && palette.r > palette.b * 1.6);
        let cr = contrast_ratio(
            1.0,
            relative_luminance(palette.r as f64, palette.g as f64, palette.b as f64),
        );
        assert!(cr >= 7.0, "white contrast ratio too low: {cr:.2}");
    }

    #[test]
    fn perimeter_matching_keeps_dark_edges_deep_and_seamless() {
        // Bright highlight in center, deep charcoal-slate around left and bottom edges.
        let mut buf = Vec::with_capacity(64 * 36 * 4);
        for y in 0..36 {
            for x in 0..64 {
                let on_edge = y >= 24 || x <= 18;
                if on_edge {
                    buf.extend_from_slice(&[24, 28, 36, 255]);
                } else {
                    buf.extend_from_slice(&[210, 90, 60, 255]);
                }
            }
        }
        let palette = CanvasPalette::extract_from_rgba(&buf, 64, 36).unwrap();
        assert!(!palette.is_light);
        assert!(
            palette.b >= palette.r,
            "canvas should match the cool dark perimeter rather than the warm center highlight: {palette:?}"
        );
        let cr = contrast_ratio(
            1.0,
            relative_luminance(palette.r as f64, palette.g as f64, palette.b as f64),
        );
        assert!(cr >= 7.5, "white contrast ratio too low: {cr:.2}");
    }

    #[test]
    fn snowy_misty_backdrop_selects_light_canvas_with_dark_ink_contrast() {
        let palette = CanvasPalette::extract_from_rgba(&solid_rgba(222, 228, 232), 64, 36).unwrap();
        assert!(palette.is_light);
        let dark_ink = relative_luminance(0.075, 0.082, 0.094);
        let cr = contrast_ratio(
            relative_luminance(palette.r as f64, palette.g as f64, palette.b as f64),
            dark_ink,
        );
        assert!(cr >= 7.0, "dark ink contrast ratio too low: {cr:.2}");
    }

    #[test]
    fn daylight_beige_outdoor_scene_stays_rich_dark_instead_of_blinding_putty() {
        let palette = CanvasPalette::extract_from_rgba(&solid_rgba(196, 186, 170), 64, 36).unwrap();
        assert!(
            !palette.is_light,
            "warm beige outdoor scene should stay dark editorial canvas: {palette:?}"
        );
    }

    #[test]
    fn pure_black_and_white_edge_cases_stay_finite_and_high_contrast() {
        let dark = CanvasPalette::extract_from_rgba(&solid_rgba(0, 0, 0), 64, 36).unwrap();
        assert!(!dark.is_light);
        assert!(dark.r.is_finite() && dark.g.is_finite() && dark.b.is_finite());

        let light = CanvasPalette::extract_from_rgba(&solid_rgba(255, 255, 255), 64, 36).unwrap();
        assert!(light.is_light);
        assert!(light.r.is_finite() && light.g.is_finite() && light.b.is_finite());
    }

    #[test]
    fn rgb_and_argb32_samplers_match_rgba_including_premultiplied_alpha() {
        let (w, h) = (96, 60);
        let (mut rgba, mut rgb, mut argb, mut argb_semi, mut rgba_semi) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for y in 0..h {
            for x in 0..w {
                let (r, g, b) = (
                    ((x * 2 + 20) & 255) as u8,
                    ((y * 3 + 40) & 255) as u8,
                    (((x + y) * 2 + 80) & 255) as u8,
                );
                rgba.extend_from_slice(&[r, g, b, 255]);
                rgb.extend_from_slice(&[r, g, b]);
                argb.extend_from_slice(
                    &((255u32 << 24) | ((r as u32) << 16) | ((g as u32) << 8) | b as u32)
                        .to_ne_bytes(),
                );

                let a = if (x + y) % 5 == 0 { 64u8 } else { 200u8 };
                let af = a as f32 / 255.0;
                let [pr, pg, pb] =
                    [r, g, b].map(|c| (c as f32 * af).round().clamp(0.0, 255.0) as u8);
                argb_semi.extend_from_slice(
                    &(((a as u32) << 24) | ((pr as u32) << 16) | ((pg as u32) << 8) | pb as u32)
                        .to_ne_bytes(),
                );
                let [ur, ug, ub] =
                    [pr, pg, pb].map(|c| (c as f32 / af).round().clamp(0.0, 255.0) as u8);
                rgba_semi.extend_from_slice(&[ur, ug, ub, a]);
            }
        }
        let from_rgba = CanvasPalette::extract_from_rgba(&rgba, w, h);
        assert_eq!(CanvasPalette::extract_from_rgb(&rgb, w, h), from_rgba);
        assert_eq!(
            CanvasPalette::extract_from_argb32_premultiplied(&argb, w, h, w * 4),
            from_rgba
        );
        assert_eq!(
            CanvasPalette::extract_from_argb32_premultiplied(&argb_semi, w, h, w * 4),
            CanvasPalette::extract_from_rgba(&rgba_semi, w, h)
        );
    }
}
