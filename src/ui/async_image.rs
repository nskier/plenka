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
    build_memory_texture(pixels, width, height, has_alpha, extract_palette)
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
    use adw::gtk::gdk::prelude::TextureExt;

    #[tokio::test]
    async fn decodes_png_and_webp_with_palette_off_calling_thread() {
        // Minimal valid 1x1 RGBA PNG.
        let png = Bytes::from_static(&[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99,
            0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ]);
        let caller_thread = std::thread::current().id();
        let (decode_thread, texture) = runtime()
            .spawn_blocking(move || {
                (
                    std::thread::current().id(),
                    decode_texture_in_process(png, false).unwrap().0,
                )
            })
            .await
            .unwrap();
        assert_ne!(decode_thread, caller_thread);
        assert_eq!((texture.width(), texture.height()), (1, 1));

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

        assert!(decode_texture_with_palette_off_main_thread(
            Bytes::from_static(b"not an image"),
            false
        )
        .await
        .is_none());
    }
}
