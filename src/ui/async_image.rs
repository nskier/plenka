use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use adw::glib;
use adw::gtk;
use adw::gtk::prelude::ObjectExt;
use async_channel::bounded;
use tokio::sync::Semaphore;

use crate::api::Api;
use crate::ui::cache::{self, CacheScope};
use crate::ui::runtime;

const MAX_CONCURRENT_IMAGE_FETCHES: usize = 10;
const MAX_CONCURRENT_IMAGE_DECODES: usize = 4;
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
        let item_id = item_id.to_string();
        let kind = kind.to_string();
        let tag_key = tag.clone().unwrap_or_default();
        let cache_parts = vec![
            item_id.clone(),
            kind.clone(),
            tag_key,
            max_width.to_string(),
        ];
        self.load_cached_image(api, cache_parts, move |api, session, gen| async move {
            api.image_bytes_with(&session, gen, &item_id, &kind, tag.as_deref(), max_width)
                .await
                .ok()
        });
    }

    /// Load a chapter still (`/Items/{id}/Images/Chapter/{chapter_index}`)
    /// with account-scoped disk caching and off-main-thread decoding.
    pub fn load_chapter_image(
        &self,
        api: &Api,
        item_id: &str,
        chapter_index: usize,
        tag: Option<String>,
        max_width: u32,
    ) {
        let item_id = item_id.to_string();
        let tag_key = tag.clone().unwrap_or_default();
        let cache_parts = vec![
            item_id.clone(),
            "Chapter".to_string(),
            chapter_index.to_string(),
            tag_key,
            max_width.to_string(),
        ];
        self.load_cached_image(api, cache_parts, move |api, session, gen| async move {
            api.chapter_image_bytes_with(
                &session,
                gen,
                &item_id,
                chapter_index,
                tag.as_deref(),
                max_width,
            )
            .await
            .ok()
        });
    }

    fn load_cached_image<F, Fut>(&self, api: &Api, cache_parts: Vec<String>, fetch: F)
    where
        F: FnOnce(Api, crate::api::Session, u64) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Option<Vec<u8>>> + Send + 'static,
    {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let api = api.clone();
        let (session, session_generation) = api.snapshot_with_generation();
        let scope = CacheScope::from_session(&session);
        let (tx, rx) = bounded(1);
        let fetch_api = api.clone();
        let generation_check = self.generation.clone();
        runtime().spawn(async move {
            let key_refs: Vec<&str> = cache_parts.iter().map(String::as_str).collect();
            let cached = match &scope {
                Some(scope) => cache::read_bytes(scope, "images", &key_refs, "img").await,
                None => None,
            };
            let bytes = match cached {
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
                    let Some(bytes) = fetch(fetch_api.clone(), session, session_generation).await
                    else {
                        return;
                    };
                    if let Some(scope) = &scope {
                        cache::write_bytes(scope, "images", &key_refs, "img", bytes.clone()).await;
                    }
                    bytes
                }
            };
            if let Some(texture) = decode_texture_if_current(
                bytes,
                &generation_check,
                generation,
                &fetch_api,
                session_generation,
            )
            .await
            {
                let _ = tx.send(texture).await;
            }
        });

        apply_received_texture(
            rx,
            self.picture.downgrade(),
            self.generation.clone(),
            generation,
            api,
            session_generation,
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

/// Decode encoded image bytes into an immutable `gdk::Texture` on Tokio's
/// blocking thread pool so the GLib main thread only binds the finished texture.
pub(crate) async fn decode_texture_off_main_thread(bytes: Vec<u8>) -> Option<gtk::gdk::Texture> {
    runtime()
        .spawn_blocking(move || gtk::gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes)).ok())
        .await
        .ok()
        .flatten()
}

async fn decode_texture_if_current(
    bytes: Vec<u8>,
    generation_ref: &AtomicU64,
    generation: u64,
    api: &Api,
    session_generation: u64,
) -> Option<gtk::gdk::Texture> {
    if !is_current(generation_ref, generation, api, session_generation) {
        return None;
    }
    let Ok(_permit) = IMAGE_DECODE_SEMAPHORE.acquire().await else {
        return None;
    };
    if !is_current(generation_ref, generation, api, session_generation) {
        return None;
    }
    decode_texture_off_main_thread(bytes).await
}

fn apply_received_texture(
    rx: async_channel::Receiver<gtk::gdk::Texture>,
    picture: glib::WeakRef<gtk::Picture>,
    generation_ref: Arc<AtomicU64>,
    generation: u64,
    api: Api,
    session_generation: u64,
) {
    glib::spawn_future_local(async move {
        if let Ok(texture) = rx.recv().await {
            if !is_current(&generation_ref, generation, &api, session_generation) {
                return;
            }
            let Some(picture) = picture.upgrade() else {
                return;
            };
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
    async fn decodes_png_texture_off_calling_thread() {
        // Minimal valid 1x1 RGBA PNG.
        let png: Vec<u8> = vec![
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99,
            0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        let caller_thread = std::thread::current().id();
        let (decode_thread, texture) = runtime()
            .spawn_blocking(move || {
                (
                    std::thread::current().id(),
                    gtk::gdk::Texture::from_bytes(&glib::Bytes::from_owned(png)).unwrap(),
                )
            })
            .await
            .unwrap();
        assert_ne!(decode_thread, caller_thread);
        assert_eq!(texture.width(), 1);
        assert_eq!(texture.height(), 1);

        // Also test the production helper directly.
        let invalid = decode_texture_off_main_thread(b"not an image".to_vec()).await;
        assert!(invalid.is_none());
    }
}
