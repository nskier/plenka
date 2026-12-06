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
static IMAGE_FETCH_SEMAPHORE: Semaphore = Semaphore::const_new(MAX_CONCURRENT_IMAGE_FETCHES);

/// A wrapper around `gtk::Picture` that asynchronously loads an image from
/// the Jellyfin server (with auth) and applies it to the main thread.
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
            if let Some(scope) = &scope {
                if let Some(bytes) = cache::read_bytes(
                    scope,
                    "images",
                    &[&item_id, &kind, tag_key, &width_key],
                    "img",
                )
                .await
                {
                    let _ = tx.send(Ok(bytes)).await;
                    return;
                }
            }

            let Ok(_permit) = IMAGE_FETCH_SEMAPHORE.acquire().await else {
                return;
            };
            if generation_check.load(Ordering::SeqCst) != generation
                || fetch_api.generation() != session_generation
            {
                return;
            }

            let result = fetch_api
                .image_bytes_with(
                    &session,
                    session_generation,
                    &item_id,
                    &kind,
                    tag.as_deref(),
                    max_width,
                )
                .await;
            if let Ok(bytes) = &result {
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
            }
            let _ = tx.send(result).await;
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

    /// Load an arbitrary image from a full path fragment (e.g. trickplay
    /// tiles) on the server.
    pub fn load_path_image(&self, api: &Api, path: &str) {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let api = api.clone();
        let session_generation = api.generation();
        let path = path.to_string();
        let (tx, rx) = bounded(1);
        let fetch_api = api.clone();
        let generation_check = self.generation.clone();
        runtime().spawn(async move {
            let Ok(_permit) = IMAGE_FETCH_SEMAPHORE.acquire().await else {
                return;
            };
            if generation_check.load(Ordering::SeqCst) != generation
                || fetch_api.generation() != session_generation
            {
                return;
            }
            let result = fetch_api.get_bytes(&path).await;
            let _ = tx.send(result).await;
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

fn apply_received_texture(
    rx: async_channel::Receiver<anyhow::Result<Vec<u8>>>,
    picture: glib::WeakRef<gtk::Picture>,
    generation_ref: Arc<AtomicU64>,
    generation: u64,
    api: Api,
    session_generation: u64,
) {
    glib::spawn_future_local(async move {
        if let Ok(Ok(bytes)) = rx.recv().await {
            if generation_ref.load(Ordering::SeqCst) != generation
                || api.generation() != session_generation
            {
                return;
            }
            let Some(picture) = picture.upgrade() else {
                return;
            };
            if let Ok(texture) = gtk::gdk::Texture::from_bytes(&glib::Bytes::from(&bytes[..])) {
                picture.set_paintable(Some(&texture));
            }
        }
    });
}

impl Default for AsyncImage {
    fn default() -> Self {
        Self::new()
    }
}
