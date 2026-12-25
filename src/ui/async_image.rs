use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use adw::glib;
use adw::gtk;
use adw::gtk::prelude::{Cast, ObjectExt};
use async_channel::bounded;
use bytes::Bytes;
use tokio::sync::Semaphore;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::api::Api;
use crate::ui::cache::{self, CacheScope};
use crate::ui::palette::CanvasPalette;
use crate::ui::runtime;

const MAX_CONCURRENT_IMAGE_FETCHES: usize = 10;
const MAX_CONCURRENT_IMAGE_DECODES: usize = 4;
const MAX_IMAGE_DIMENSION: u32 = 16_384;
const MAX_DECODED_IMAGE_BYTES: usize = 256 * 1024 * 1024;
static IMAGE_FETCH_SEMAPHORE: Semaphore = Semaphore::const_new(MAX_CONCURRENT_IMAGE_FETCHES);
static IMAGE_DECODE_SEMAPHORE: Semaphore = Semaphore::const_new(MAX_CONCURRENT_IMAGE_DECODES);

/// A wrapper around `gtk::Picture` that asynchronously loads and decodes an
/// image off the GLib main thread before applying the resulting `gdk::Texture`.
#[derive(Clone)]
pub struct AsyncImage {
    pub picture: gtk::Picture,
    generation: Arc<AtomicU64>,
}

impl AsyncImage {
    pub fn new() -> Self {
        let picture = gtk::Picture::new();
        picture.set_can_shrink(true);
        AsyncImage {
            picture,
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn clear(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.picture.set_paintable(gtk::gdk::Paintable::NONE);
    }

    /// Load an item image. `kind` is e.g. "Primary". Out-of-order responses
    /// (a newer request completing before an older one) are dropped.
    pub fn load_item_image(
        &self,
        api: &Api,
        item_id: &str,
        kind: &str,
        tag: Option<String>,
        max_width: u32,
    ) {
        self.load_item_image_inner(api, item_id, kind, tag, max_width, None);
    }

    /// Load an item image and extract its `CanvasPalette` off the GLib main
    /// thread right after decoding, invoking `on_palette` on the main thread
    /// immediately before applying the texture.
    pub fn load_item_image_with_palette<F>(
        &self,
        api: &Api,
        item_id: &str,
        kind: &str,
        tag: Option<String>,
        max_width: u32,
        on_palette: F,
    ) where
        F: FnOnce(Option<CanvasPalette>) + 'static,
    {
        self.load_item_image_inner(
            api,
            item_id,
            kind,
            tag,
            max_width,
            Some(Box::new(on_palette)),
        );
    }

    fn load_item_image_inner(
        &self,
        api: &Api,
        item_id: &str,
        kind: &str,
        tag: Option<String>,
        max_width: u32,
        on_palette: Option<Box<dyn FnOnce(Option<CanvasPalette>)>>,
    ) {
        let extract_palette = on_palette.is_some();
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let api = api.clone();
        let item_id = item_id.to_string();
        let kind = kind.to_string();
        let (session, session_generation) = api.snapshot_with_generation();
        let scope = CacheScope::from_session(&session);
        let width_key = max_width.to_string();
        let (tx, rx) = bounded(1);
        let fetch_api = api.clone();
        let generation_check = self.generation.clone();
        runtime().spawn(async move {
            let tag_key = tag.as_deref().unwrap_or_default();
            let bytes = if let Some(scope) = &scope {
                cache::read_bytes(
                    scope,
                    "images",
                    &[&item_id, &kind, tag_key, &width_key],
                    "img",
                )
                .await
            } else {
                None
            };

            let bytes = match bytes {
                Some(bytes) => bytes,
                None => {
                    let Ok(_permit) = IMAGE_FETCH_SEMAPHORE.acquire().await else {
                        return;
                    };
                    if !is_current(
                        &generation_check,
                        generation,
                        &fetch_api,
                        session_generation,
                    ) {
                        return;
                    }
                    let Ok(bytes) = fetch_api
                        .image_bytes_with(
                            &session,
                            session_generation,
                            &item_id,
                            &kind,
                            tag.as_deref(),
                            max_width,
                        )
                        .await
                    else {
                        return;
                    };
                    if let Some(scope) = scope {
                        let cache_bytes = bytes.clone();
                        let cache_tag = tag_key.to_string();
                        runtime().spawn(async move {
                            cache::write_bytes(
                                &scope,
                                "images",
                                &[&item_id, &kind, &cache_tag, &width_key],
                                "img",
                                cache_bytes,
                            )
                            .await;
                        });
                    }
                    bytes
                }
            };

            if let Some(decoded) = decode_texture_if_current(
                bytes,
                extract_palette,
                &generation_check,
                generation,
                &fetch_api,
                session_generation,
            )
            .await
            {
                let _ = tx.send(decoded).await;
            }
        });

        apply_received_texture(
            rx,
            self.picture.downgrade(),
            self.generation.clone(),
            generation,
            api,
            session_generation,
            on_palette,
        );
    }

    /// Load an arbitrary image from a full path fragment (e.g. trickplay
    /// tiles) on the server.
    pub fn load_path_image(&self, api: &Api, path: &str) {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let api = api.clone();
        let (session, session_generation) = api.snapshot_with_generation();
        let path = path.to_string();
        let (tx, rx) = bounded(1);
        let fetch_api = api.clone();
        let generation_check = self.generation.clone();
        runtime().spawn(async move {
            let Ok(_permit) = IMAGE_FETCH_SEMAPHORE.acquire().await else {
                return;
            };
            if !is_current(
                &generation_check,
                generation,
                &fetch_api,
                session_generation,
            ) {
                return;
            }
            let Ok(bytes) = fetch_api
                .get_bytes_with(&session, session_generation, &path)
                .await
            else {
                return;
            };
            if let Some(decoded) = decode_texture_if_current(
                bytes,
                false,
                &generation_check,
                generation,
                &fetch_api,
                session_generation,
            )
            .await
            {
                let _ = tx.send(decoded).await;
            }
        });

        apply_received_texture(
            rx,
            self.picture.downgrade(),
            self.generation.clone(),
            generation,
            api,
            session_generation,
            None,
        );
    }
}

fn is_current(
    generation_ref: &AtomicU64,
    generation: u64,
    api: &Api,
    session_generation: u64,
) -> bool {
    generation_ref.load(Ordering::SeqCst) == generation && api.generation() == session_generation
}

/// Decode encoded image bytes in-process on Tokio's blocking thread pool,
/// optionally extracting `CanvasPalette` directly from decoded pixels before
/// returning the finished `gdk::Texture`.
pub(crate) async fn decode_texture_with_palette_off_main_thread(
    bytes: Bytes,
    extract_palette: bool,
) -> Option<(gtk::gdk::Texture, Option<CanvasPalette>)> {
    runtime()
        .spawn_blocking(move || decode_texture_in_process(bytes, extract_palette))
        .await
        .ok()
        .flatten()
}

fn webp_exif_orientation(bytes: &[u8]) -> Option<u16> {
    let mut pos = 12usize;
    let raw = loop {
        let len = u32::from_le_bytes(bytes.get(pos + 4..pos + 8)?.try_into().ok()?) as usize;
        let end = pos.checked_add(8)?.checked_add(len)?;
        if end > bytes.len() {
            return None;
        }
        if &bytes[pos..pos + 4] == b"EXIF" {
            break &bytes[pos + 8..end];
        }
        pos = end.checked_add(len & 1)?;
    };
    let tiff = raw.strip_prefix(b"Exif\0\0").unwrap_or(raw);
    let le = match tiff.get(0..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_at = |o: usize| -> Option<u16> {
        let b: [u8; 2] = tiff.get(o..o + 2)?.try_into().ok()?;
        Some(if le {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    };
    let u32_at = |o: usize| -> Option<u32> {
        let b: [u8; 4] = tiff.get(o..o + 4)?.try_into().ok()?;
        Some(if le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    };
    if u16_at(2)? != 0x002A {
        return None;
    }
    let ifd0 = usize::try_from(u32_at(4)?).ok()?;
    for i in 0..usize::from(u16_at(ifd0)?) {
        let e = ifd0.checked_add(2)?.checked_add(i.checked_mul(12)?)?;
        if e.checked_add(12)? > tiff.len() {
            break;
        }
        if u16_at(e)? == 0x0112 {
            let v = (u16_at(e + 2)? == 3 && u32_at(e + 4)? >= 1)
                .then(|| u16_at(e + 8))
                .flatten()?;
            return (1..=8).contains(&v).then_some(v);
        }
    }
    None
}

fn apply_exif_orientation(
    pixels: Vec<u8>,
    w: usize,
    h: usize,
    bpp: usize,
    orientation: u16,
) -> (Vec<u8>, usize, usize) {
    if !(2..=8).contains(&orientation) {
        return (pixels, w, h);
    }
    let (ow, oh) = if orientation >= 5 { (h, w) } else { (w, h) };
    let mut out = vec![0u8; ow * oh * bpp];
    for y in 0..h {
        for x in 0..w {
            let (dx, dy) = match orientation {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (h - 1 - y, x),
                7 => (h - 1 - y, w - 1 - x),
                _ => (y, w - 1 - x),
            };
            let (s, d) = ((y * w + x) * bpp, (dy * ow + dx) * bpp);
            out[d..d + bpp].copy_from_slice(&pixels[s..s + bpp]);
        }
    }
    (out, ow, oh)
}

fn decode_texture_in_process(
    bytes: Bytes,
    extract_palette: bool,
) -> Option<(gtk::gdk::Texture, Option<CanvasPalette>)> {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return decode_webp_in_process(&bytes, extract_palette);
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return decode_jpeg_in_process(&bytes, extract_palette);
    }
    // Restrict GDK decoding to its native in-process loaders (PNG / TIFF) so
    // malformed or unsupported formats never fall back to gdk-pixbuf/bwrap.
    if !(bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"II*\0")
        || bytes.starts_with(b"MM\0*"))
    {
        return None;
    }
    let texture = gtk::gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes)).ok()?;
    let palette = extract_palette
        .then(|| CanvasPalette::extract_from_texture(&texture))
        .flatten();
    Some((texture, palette))
}

fn decode_webp_in_process(
    bytes: &[u8],
    extract_palette: bool,
) -> Option<(gtk::gdk::Texture, Option<CanvasPalette>)> {
    let mut features = std::mem::MaybeUninit::<libwebp_sys::WebPBitstreamFeatures>::zeroed();
    // SAFETY: `bytes` is valid read-only memory; `features` is valid writable storage.
    let status =
        unsafe { libwebp_sys::WebPGetFeatures(bytes.as_ptr(), bytes.len(), features.as_mut_ptr()) };
    if status != libwebp_sys::VP8StatusCode::VP8_STATUS_OK {
        return None;
    }
    let features = unsafe { features.assume_init() };
    let width = usize::try_from(features.width).ok()?;
    let height = usize::try_from(features.height).ok()?;
    if features.has_animation != 0
        || width == 0
        || height == 0
        || width > MAX_IMAGE_DIMENSION as usize
        || height > MAX_IMAGE_DIMENSION as usize
    {
        return None;
    }
    let has_alpha = features.has_alpha != 0;
    let stride = width.checked_mul(if has_alpha { 4 } else { 3 })?;
    let buf_size = stride.checked_mul(height)?;
    if buf_size == 0 || buf_size > MAX_DECODED_IMAGE_BYTES {
        return None;
    }
    let stride_i32 = i32::try_from(stride).ok()?;
    let mut pixels = vec![0u8; buf_size];
    let decode = if has_alpha {
        libwebp_sys::WebPDecodeRGBAInto
    } else {
        libwebp_sys::WebPDecodeRGBInto
    };
    // SAFETY: `pixels` holds `buf_size` writable bytes matching `stride_i32 * height`.
    let out = unsafe {
        decode(
            bytes.as_ptr(),
            bytes.len(),
            pixels.as_mut_ptr(),
            buf_size,
            stride_i32,
        )
    };
    if out.is_null() {
        return None;
    }
    let bpp = if has_alpha { 4 } else { 3 };
    let (pixels, ow, oh) = apply_exif_orientation(
        pixels,
        width,
        height,
        bpp,
        webp_exif_orientation(bytes).unwrap_or(1),
    );
    build_memory_texture(pixels, ow, oh, has_alpha, extract_palette)
}

fn decode_jpeg_in_process(
    bytes: &[u8],
    extract_palette: bool,
) -> Option<(gtk::gdk::Texture, Option<CanvasPalette>)> {
    let options = DecoderOptions::default()
        .set_max_width(MAX_IMAGE_DIMENSION as usize)
        .set_max_height(MAX_IMAGE_DIMENSION as usize)
        .jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode_headers().ok()?;
    let info = decoder.info()?;
    let width = usize::from(info.width);
    let height = usize::from(info.height);
    let out_bytes = width.checked_mul(height)?.checked_mul(3)?;
    if width == 0
        || height == 0
        || width > MAX_IMAGE_DIMENSION as usize
        || height > MAX_IMAGE_DIMENSION as usize
        || out_bytes > MAX_DECODED_IMAGE_BYTES
    {
        return None;
    }
    let pixels = decoder.decode().ok()?;
    if pixels.len() != out_bytes {
        return None;
    }
    build_memory_texture(pixels, width, height, false, extract_palette)
}

fn build_memory_texture(
    pixels: Vec<u8>,
    width: usize,
    height: usize,
    has_alpha: bool,
    extract_palette: bool,
) -> Option<(gtk::gdk::Texture, Option<CanvasPalette>)> {
    let palette = extract_palette
        .then(|| {
            if has_alpha {
                CanvasPalette::extract_from_rgba(&pixels, width, height)
            } else {
                CanvasPalette::extract_from_rgb(&pixels, width, height)
            }
        })
        .flatten();
    let (channels, format) = if has_alpha {
        (4usize, gtk::gdk::MemoryFormat::R8g8b8a8)
    } else {
        (3usize, gtk::gdk::MemoryFormat::R8g8b8)
    };
    let stride = width.checked_mul(channels)?;
    let texture = gtk::gdk::MemoryTexture::new(
        i32::try_from(width).ok()?,
        i32::try_from(height).ok()?,
        format,
        &glib::Bytes::from_owned(pixels),
        stride,
    )
    .upcast::<gtk::gdk::Texture>();
    Some((texture, palette))
}

async fn decode_texture_if_current(
    bytes: Bytes,
    extract_palette: bool,
    generation_ref: &AtomicU64,
    generation: u64,
    api: &Api,
    session_generation: u64,
) -> Option<(gtk::gdk::Texture, Option<CanvasPalette>)> {
    if !is_current(generation_ref, generation, api, session_generation) {
        return None;
    }
    let Ok(_permit) = IMAGE_DECODE_SEMAPHORE.acquire().await else {
        return None;
    };
    if !is_current(generation_ref, generation, api, session_generation) {
        return None;
    }
    decode_texture_with_palette_off_main_thread(bytes, extract_palette).await
}

fn apply_received_texture(
    rx: async_channel::Receiver<(gtk::gdk::Texture, Option<CanvasPalette>)>,
    picture: glib::WeakRef<gtk::Picture>,
    generation_ref: Arc<AtomicU64>,
    generation: u64,
    api: Api,
    session_generation: u64,
    on_palette: Option<Box<dyn FnOnce(Option<CanvasPalette>)>>,
) {
    glib::spawn_future_local(async move {
        if let Ok((texture, palette)) = rx.recv().await {
            if !is_current(&generation_ref, generation, &api, session_generation) {
                return;
            }
            let Some(picture) = picture.upgrade() else {
                return;
            };
            if let Some(on_palette) = on_palette {
                on_palette(palette);
            }
            picture.set_paintable(Some(&texture));
        }
    });
}

impl Default for AsyncImage {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adw::gtk::gdk::prelude::{TextureExt, TextureExtManual};

    // Tiny checked-in fixtures: 1x1 RGBA PNG, 2x2 lossy VP8X+ALPH RGBA (alpha 0/128/255),
    // 3x2 odd-width RGB VP8L (last pixel 160,170,180), and 3x2 RGBA VP8L with EXIF
    // orientation 6 (little-endian II; byte 90 is orientation) and 8 (Exif\0\0 + MM).
    const PNG_1X1: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\rIDATx\x9cc\xf8\xcf\xc0\xf0\x1f\x00\x05\x00\x01\xff\x89\x99=\x1d\x00\x00\x00\x00IEND\xaeB`\x82";
    const LOSSY_RGBA: &[u8] = b"RIFF\x6c\x00\x00\x00WEBPVP8X\x0a\x00\x00\x00\x10\x00\x00\x00\x01\x00\x00\x01\x00\x00ALPH\x05\x00\x00\x00\x00\x00\x80\xff\xff\x00VP8 \x40\x00\x00\x00\xd0\x01\x00\x9d\x01\x2a\x02\x00\x02\x00\x01\x00\x1c\x25\x94\x02\x74\x01\x0e\xfd\xc2\xc4\x00\x00\xfe\xf4\x17\xff\x94\xc7\x4f\x47\xd5\x3f\xcd\xc7\xff\xdd\x7e\xff\x5f\xb2\xd2\xab\x4d\xf6\x7c\x41\x9d\x89\x81\x63\xaa\xa9\xeb\xe9\xae\x04\x95\xab\x30\x80\x00\x00";
    const ODD_RGB: &[u8] = b"RIFF\x30\x00\x00\x00WEBPVP8L\x23\x00\x00\x00\x2f\x02\x40\x00\x00\x2f\x20\x16\x4c\x24\x76\xe7\xef\x99\xc4\x15\x3c\xea\x31\xff\xc9\x1a\x6a\xda\x36\x60\x43\x9d\x7f\x39\x35\xa2\xff\x31\xbd\x00";
    const EXIF_6_II: &[u8] = b"RIFF\x5a\x00\x00\x00WEBPVP8X\x0a\x00\x00\x00\x18\x00\x00\x00\x02\x00\x00\x01\x00\x00VP8L\x19\x00\x00\x00\x2f\x02\x40\x00\x00\x2f\x10\x55\x88\xf9\x8f\x00\x6a\xda\x36\x60\x43\x9d\x7f\x39\x35\xa2\xff\x31\xbd\x00EXIF\x1a\x00\x00\x00II*\x00\x08\x00\x00\x00\x01\x00\x12\x01\x03\x00\x01\x00\x00\x00\x06\x00\x00\x00\x00\x00\x00\x00";
    const EXIF_8_MM: &[u8] = b"RIFF\x60\x00\x00\x00WEBPVP8X\x0a\x00\x00\x00\x18\x00\x00\x00\x02\x00\x00\x01\x00\x00VP8L\x19\x00\x00\x00\x2f\x02\x40\x00\x00\x2f\x10\x55\x88\xf9\x8f\x00\x6a\xda\x36\x60\x43\x9d\x7f\x39\x35\xa2\xff\x31\xbd\x00EXIF\x20\x00\x00\x00Exif\x00\x00MM\x00*\x00\x00\x00\x08\x00\x01\x01\x12\x00\x03\x00\x00\x00\x01\x00\x08\x00\x00\x00\x00\x00\x00";

    fn download_pixels(tex: &gtk::gdk::Texture) -> Vec<(u8, u8, u8, u8)> {
        let (w, h) = (tex.width() as usize, tex.height() as usize);
        let mut buf = vec![0u8; w * h * 4];
        tex.download(&mut buf, w * 4);
        buf.as_chunks::<4>()
            .0
            .iter()
            .map(|&c| {
                let p = u32::from_ne_bytes(c);
                (
                    ((p >> 16) & 255) as u8,
                    ((p >> 8) & 255) as u8,
                    (p & 255) as u8,
                    (p >> 24) as u8,
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn decodes_png_and_webp_in_process_with_alpha_exif_and_palette() {
        let caller = std::thread::current().id();
        let (tid, tex) = runtime()
            .spawn_blocking(|| {
                (
                    std::thread::current().id(),
                    decode_texture_in_process(Bytes::from_static(PNG_1X1), false)
                        .unwrap()
                        .0,
                )
            })
            .await
            .unwrap();
        assert_ne!(tid, caller);
        assert_eq!((tex.width(), tex.height()), (1, 1));
        assert!(decode_texture_with_palette_off_main_thread(
            Bytes::from_static(b"not an image"),
            false
        )
        .await
        .is_none());
        assert!(decode_texture_with_palette_off_main_thread(
            Bytes::from_static(b"RIFF\x10\x00\x00\x00WEBPcorrupt!!"),
            false
        )
        .await
        .is_none());

        let (logo, _) =
            decode_texture_with_palette_off_main_thread(Bytes::from_static(LOSSY_RGBA), false)
                .await
                .unwrap();
        let px = download_pixels(&logo);
        assert_eq!((px[0].3, px[1].3, px[2].3), (0, 128, 255));

        let (odd, _) =
            decode_texture_with_palette_off_main_thread(Bytes::from_static(ODD_RGB), false)
                .await
                .unwrap();
        assert_eq!((odd.width(), odd.height()), (3, 2));
        assert_eq!(download_pixels(&odd)[5], (160, 170, 180, 255));

        let [a, b, c, d, e, f] = [10, 20, 30, 40, 50, 60].map(|r| (r, 0, 0, 255));
        let mut exif_2 = EXIF_6_II.to_vec();
        exif_2[90] = 2;
        for (bytes, dims, exp) in [
            (exif_2, (3, 2), [c, b, a, f, e, d]),
            (EXIF_6_II.to_vec(), (2, 3), [d, a, e, b, f, c]),
            (EXIF_8_MM.to_vec(), (2, 3), [c, f, b, e, a, d]),
        ] {
            let (tex, _) = decode_texture_with_palette_off_main_thread(Bytes::from(bytes), false)
                .await
                .unwrap();
            assert_eq!((tex.width(), tex.height()), dims);
            assert_eq!(download_pixels(&tex), exp);
        }

        // Verify in-process WebP decode + off-thread palette extraction parity.
        let pixels = [186u8, 36, 26, 255].repeat(64 * 36);
        let mut out_ptr: *mut u8 = std::ptr::null_mut();
        let len = unsafe {
            libwebp_sys::WebPEncodeLosslessRGBA(pixels.as_ptr(), 64, 36, 64 * 4, &mut out_ptr)
        };
        assert!(len > 0 && !out_ptr.is_null());
        let encoded = unsafe { std::slice::from_raw_parts(out_ptr, len) }.to_vec();
        unsafe { libwebp_sys::WebPFree(out_ptr.cast()) };

        let (webp_tex, palette) =
            decode_texture_with_palette_off_main_thread(Bytes::from(encoded), true)
                .await
                .unwrap();
        assert_eq!((webp_tex.width(), webp_tex.height()), (64, 36));
        assert_eq!(palette, CanvasPalette::extract_from_rgba(&pixels, 64, 36));
    }
}
