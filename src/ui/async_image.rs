use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use adw::glib;
use adw::gtk;
use adw::gtk::prelude::ObjectExt;
use async_channel::bounded;
use tokio::sync::Semaphore;
use tokio::task::AbortHandle;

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
    active_task: Rc<RefCell<Option<AbortHandle>>>,
}

impl AsyncImage {
    pub fn new() -> Self {
        let picture = gtk::Picture::new();
        picture.set_can_shrink(true);
        AsyncImage {
            picture,
            generation: Arc::new(AtomicU64::new(0)),
            active_task: Rc::new(RefCell::new(None)),
        }
    }

    fn replace_task(&self, next: Option<AbortHandle>) {
        let prev = std::mem::replace(&mut *self.active_task.borrow_mut(), next);
        if let Some(handle) = prev {
            handle.abort();
        }
    }

    pub fn clear(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.replace_task(None);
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
        let join = runtime().spawn(async move {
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
                    if let Some(scope) = &scope {
                        cache::write_bytes(
                            scope,
                            "images",
                            &[&item_id, &kind, tag_key, &width_key],
                            "img",
                            bytes.clone(),
                        )
                        .await;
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
        self.replace_task(Some(join.abort_handle()));

        apply_received_texture(
            rx,
            self.picture.downgrade(),
            self.generation.clone(),
            generation,
            api,
            session_generation,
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
        let join = runtime().spawn(async move {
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
        self.replace_task(Some(join.abort_handle()));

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
