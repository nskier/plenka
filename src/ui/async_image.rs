use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;
use async_channel::bounded;

use crate::api::Api;
use crate::config::{cache_dir, cache_key, enforce_cache_limit, StoredConfig};
use crate::ui::runtime;

/// A wrapper around `gtk::Picture` that asynchronously loads an image from
/// the Jellyfin server (with auth) and applies it to the main thread.
#[derive(Clone)]
pub struct AsyncImage {
    pub picture: gtk::Picture,
    generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl AsyncImage {
    pub fn new() -> Self {
        let picture = gtk::Picture::new();
        picture.set_can_shrink(true);
        AsyncImage {
            picture,
            generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    pub fn clear(&self) {
        self.generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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
        let generation = self
                .generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
        let api = api.clone();
        let item_id = item_id.to_string();
        let kind = kind.to_string();
        let (session, session_generation) = api.snapshot_with_generation();
        let width_key = max_width.to_string();
        let cache_path = cache_dir().join("images").join(format!(
            "{}.img",
            cache_key(&[
                &session.base_url,
                session.user_id.as_deref().unwrap_or_default(),
                &item_id,
                &kind,
                tag.as_deref().unwrap_or_default(),
                &width_key,
            ])
        ));
        let (tx, rx) = bounded(1);
        let fetch_api = api.clone();
        runtime().spawn(async move {
            let result = match std::fs::read(&cache_path) {
                Ok(bytes) => Ok(bytes),
                Err(_) => {
                    let result = fetch_api
                        .image_bytes_with(&session, session_generation, &item_id, &kind, tag.as_deref(), max_width)
                        .await;
                    if let Ok(bytes) = &result {
                        if let Some(dir) = cache_path.parent() {
                            let _ = std::fs::create_dir_all(dir);
                            let _ = std::fs::write(&cache_path, bytes);
                            enforce_cache_limit(StoredConfig::load().cache_size_mb);
                        }
                    }
                    result
                }
            };
            let _ = tx.send(result).await;
        });

        let picture = self.picture.clone();
        let generation_ref = self.generation.clone();
        glib::spawn_future_local(async move {
            loop {
                match rx.recv().await {
                    Ok(Ok(bytes)) => {
                        if generation_ref.load(std::sync::atomic::Ordering::SeqCst) != generation || api.generation() != session_generation {
                            break;
                        }
                        if let Ok(texture) =
                            adw::gtk::gdk::Texture::from_bytes(&glib::Bytes::from(&bytes[..]))
                        {
                            picture.set_paintable(Some(&texture));
                        }
                        break;
                    }
                    _ => break,
                }
            }
        });
    }

    /// Load an arbitrary image from a full path fragment (e.g. trickplay
    /// tiles) on the server.
    pub fn load_path_image(&self, api: &Api, path: &str) {
        let api = api.clone();
        let path = path.to_string();
        let (tx, rx) = bounded(1);
        runtime().spawn(async move {
            let result = api.get_bytes(&path).await;
            let _ = tx.send(result).await;
        });
        let picture = self.picture.clone();
        glib::spawn_future_local(async move {
            loop {
                match rx.recv().await {
                    Ok(Ok(bytes)) => {
                        if let Ok(texture) =
                            adw::gtk::gdk::Texture::from_bytes(&glib::Bytes::from(&bytes[..]))
                        {
                            picture.set_paintable(Some(&texture));
                        }
                        break;
                    }
                    _ => break,
                }
            }
        });
    }
}

impl Default for AsyncImage {
    fn default() -> Self {
        Self::new()
    }
}
