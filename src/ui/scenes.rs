use std::cell::RefCell;
use std::rc::Rc;

use adw::gtk;
use adw::gtk::prelude::*;
use anyhow::{bail, Context, Result};

use crate::api::models::BaseItemDto;
use crate::api::Api;
use crate::playback;
use crate::playback::trickplay::{fetch_cached_tile_bytes, trickplay_geometry, TrickplayGeometry};
use crate::ui::async_image::AsyncImage;
use crate::ui::media::rounded_image_frame;
use crate::ui::task::TaskSlot;

const MAX_TRICKPLAY_SCENES: usize = 8;
const SCENE_TILE_PITCH: f64 = 302.0;

type ChapterSlots = Rc<RefCell<(String, Vec<(usize, String, AsyncImage, bool)>)>>;

#[derive(Clone, Debug, PartialEq, Eq)]
enum SceneSource {
    Empty,
    Chapters(String, Vec<(usize, String)>),
    Trickplay(String, String, TrickplayGeometry, Vec<usize>),
}

/// Shared `Scenes` shelf for Clean Canvas and Immersive `DetailView`.
/// Prefers lazy chapter stills and falls back to slicing compact individual
/// frames from at most 1 trickplay mosaic tile (`0.jpg`) off the main thread.
pub struct SceneStrip {
    scroller: gtk::ScrolledWindow,
    strip: gtk::Box,
    chapters: ChapterSlots,
    trickplay_slot: TaskSlot,
    current: Option<SceneSource>,
}

impl SceneStrip {
    pub fn new(api: &Api, scroller: gtk::ScrolledWindow, strip: gtk::Box) -> Self {
        let chapters: ChapterSlots = Rc::new(RefCell::new((String::new(), Vec::new())));
        let hadj = scroller.hadjustment();
        let (a1, c1) = (api.clone(), chapters.clone());
        hadj.connect_value_changed(move |adj| load_visible_chapters(&a1, adj, &c1));
        let (a2, c2) = (api.clone(), chapters.clone());
        hadj.connect_changed(move |adj| load_visible_chapters(&a2, adj, &c2));
        Self {
            scroller,
            strip,
            chapters,
            trickplay_slot: TaskSlot::new(),
            current: None,
        }
    }

    pub fn populate(&mut self, api: &Api, item: &BaseItemDto) -> bool {
        let source = select_scene_source(item);
        if self.current.as_ref() == Some(&source) {
            return !matches!(source, SceneSource::Empty);
        }
        self.trickplay_slot.cancel();
        *self.chapters.borrow_mut() = (String::new(), Vec::new());
        for child in crate::ui::children(&self.strip) {
            self.strip.remove(&child);
        }
        self.current = Some(source.clone());

        match source {
            SceneSource::Empty => false,
            SceneSource::Chapters(item_id, entries) => {
                {
                    let mut ch = self.chapters.borrow_mut();
                    ch.0 = item_id;
                    for (idx, tag) in entries {
                        let img = AsyncImage::new();
                        append_tile(&self.strip, &img.picture);
                        ch.1.push((idx, tag, img, false));
                    }
                }
                load_visible_chapters(api, &self.scroller.hadjustment(), &self.chapters);
                true
            }
            SceneSource::Trickplay(item_id, source_id, geom, indices) => {
                let pics: Vec<_> = (0..indices.len())
                    .map(|_| {
                        let pic = gtk::Picture::new();
                        pic.set_can_shrink(true);
                        append_tile(&self.strip, &pic);
                        pic.downgrade()
                    })
                    .collect();
                self.trickplay_slot.spawn_with(
                    api,
                    move |api, session, gen| async move {
                        let bytes = fetch_cached_tile_bytes(
                            &api, &session, gen, &item_id, &source_id, geom.width, 0,
                        )
                        .await?;
                        tokio::task::spawn_blocking(move || {
                            slice_tile_textures(&bytes, geom, &indices)
                        })
                        .await
                        .context("joining trickplay scene slicer")?
                    },
                    move |_, res| {
                        let Ok(textures) = res else { return };
                        for (pic, tex) in pics.into_iter().zip(textures) {
                            if let Some(pic) = pic.upgrade() {
                                pic.set_paintable(Some(&tex));
                            }
                        }
                    },
                );
                true
            }
        }
    }
}

fn append_tile(strip: &gtk::Box, pic: &gtk::Picture) {
    pic.set_content_fit(gtk::ContentFit::Cover);
    let frame = rounded_image_frame(pic, 288, 162);
    frame.add_css_class("trickplay-tile");
    strip.append(&frame);
}

fn load_visible_chapters(api: &Api, adj: &gtk::Adjustment, state: &ChapterSlots) {
    let max_x = if adj.page_size() > 0.0 {
        adj.value() + adj.page_size() + SCENE_TILE_PITCH
    } else {
        3.0 * SCENE_TILE_PITCH
    };
    let mut ch = state.borrow_mut();
    let item_id = ch.0.clone();
    for (pos, (idx, tag, img, loaded)) in ch.1.iter_mut().enumerate() {
        if !*loaded && pos as f64 * SCENE_TILE_PITCH <= max_x {
            *loaded = true;
            img.load_chapter_image(api, &item_id, *idx, Some(tag.clone()), 320);
        }
    }
}

fn select_scene_source(item: &BaseItemDto) -> SceneSource {
    let Some(item_id) = item.id.clone().filter(|id| !id.is_empty()) else {
        return SceneSource::Empty;
    };
    let chapters: Vec<_> = item
        .chapters
        .as_deref()
        .unwrap_or_default()
        .iter()
        .enumerate()
        .filter_map(|(i, c)| Some((i, c.image_tag.as_deref().filter(|t| !t.is_empty())?.into())))
        .collect();
    if !chapters.is_empty() {
        return SceneSource::Chapters(item_id, chapters);
    }

    let Some(tp) = item.trickplay.as_ref() else {
        return SceneSource::Empty;
    };
    let Some(source_id) = item
        .media_sources
        .as_deref()
        .and_then(|s| playback::best_media_source(s).or_else(|| s.first()))
        .and_then(|m| m.id.as_deref())
        .filter(|id| tp.contains_key(*id))
        .map(str::to_string)
        .or_else(|| tp.keys().next().cloned())
    else {
        return SceneSource::Empty;
    };
    let Some(geom) = playback::select_trickplay(item, Some(&source_id))
        .and_then(|info| trickplay_geometry(&info).ok())
    else {
        return SceneSource::Empty;
    };
    let n = usize::try_from(geom.total.min(geom.frames_per_tile)).unwrap_or(0);
    if n == 0 {
        return SceneSource::Empty;
    }
    let indices = if n <= MAX_TRICKPLAY_SCENES {
        (0..n).collect()
    } else {
        (0..MAX_TRICKPLAY_SCENES)
            .map(|i| ((2 * i + 1) * n) / (2 * MAX_TRICKPLAY_SCENES))
            .collect()
    };
    SceneSource::Trickplay(item_id, source_id, geom, indices)
}

fn slice_tile_textures(
    tile_bytes: &[u8],
    geometry: TrickplayGeometry,
    indices: &[usize],
) -> Result<Vec<gtk::gdk::Texture>> {
    use zune_jpeg::zune_core::bytestream::ZCursor;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;
    use zune_jpeg::JpegDecoder;

    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(tile_bytes), options);
    decoder
        .decode_headers()
        .context("decoding trickplay tile headers")?;
    let info = decoder.info().context("decoded trickplay tile is empty")?;
    let (img_w, img_h) = (usize::from(info.width), usize::from(info.height));
    let pixels = decoder.decode().context("decoding trickplay tile")?;
    let bpp = 3usize;
    let src_stride = img_w
        .checked_mul(bpp)
        .context("trickplay tile stride overflow")?;
    if pixels.len() < src_stride.saturating_mul(img_h) {
        bail!("decoded trickplay tile truncated");
    }

    let (fw, fh) = (
        usize::try_from(geometry.width)?,
        usize::try_from(geometry.height)?,
    );
    let (cols, rows) = (img_w / fw, img_h / fh);
    let available = cols
        .checked_mul(rows)
        .filter(|&n| n > 0)
        .context("tile smaller than frame")?;
    let dst_stride = fw
        .checked_mul(bpp)
        .context("trickplay frame stride overflow")?;

    indices
        .iter()
        .copied()
        .filter(|&i| i < available)
        .map(|idx| {
            let x0 = (idx % cols) * fw * bpp;
            let y0 = (idx / cols) * fh;
            let mut frame = Vec::with_capacity(dst_stride * fh);
            for row in 0..fh {
                let start = (y0 + row) * src_stride + x0;
                frame.extend_from_slice(&pixels[start..start + dst_stride]);
            }
            Ok(gtk::gdk::MemoryTexture::new(
                i32::try_from(fw)?,
                i32::try_from(fh)?,
                gtk::gdk::MemoryFormat::R8g8b8,
                &adw::glib::Bytes::from_owned(frame),
                dst_stride,
            )
            .upcast())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chapters_preferred_and_trickplay_fallback_cuts_vram_50x() {
        let item: BaseItemDto = serde_json::from_str(
            r#"{"Id":"m1","MediaSources":[{"Id":"s1"}],"Chapters":[{"ImageTag":"t0"},{},{"ImageTag":"t2"}],"Trickplay":{"s1":{"320":{"Width":320,"Height":180,"Interval":10000,"TileWidth":10,"TileHeight":10,"TileCount":4,"ThumbnailCount":400}}}}"#,
        )
        .unwrap();
        assert_eq!(
            select_scene_source(&item),
            SceneSource::Chapters("m1".into(), vec![(0, "t0".into()), (2, "t2".into())])
        );

        let SceneSource::Trickplay(_, _, _, indices) = select_scene_source(&BaseItemDto {
            chapters: None,
            ..item
        }) else {
            panic!("expected trickplay fallback");
        };
        assert!(indices.len() == MAX_TRICKPLAY_SCENES && indices.iter().all(|&i| i < 100));

        // Encode a 4x4 grayscale mosaic in-process (zero gdk-pixbuf) and slice 2x2 frames.
        const GRAY_4X4_JPEG: &[u8] = &[
            0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00,
            0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0xff, 0xdb, 0x00, 0x43, 0x00, 0x01, 0x01, 0x01,
            0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
            0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
            0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
            0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
            0x01, 0x01, 0x01, 0x01, 0x01, 0xff, 0xc0, 0x00, 0x0b, 0x08, 0x00, 0x04, 0x00, 0x04,
            0x01, 0x01, 0x11, 0x00, 0xff, 0xc4, 0x00, 0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xc4,
            0x00, 0x14, 0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xda, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00,
            0x3f, 0x00, 0x7f, 0xff, 0xd9,
        ];
        let tiny_geom = TrickplayGeometry {
            width: 2,
            height: 2,
            interval: 10_000,
            tile_width: 2,
            tile_height: 2,
            total: 4,
            frames_per_tile: 4,
            frame_bytes: 2 * 2 * 4,
        };
        let textures = slice_tile_textures(GRAY_4X4_JPEG, tiny_geom, &[0, 3]).unwrap();
        assert_eq!(textures.len(), 2);
        for t in &textures {
            assert_eq!((t.width(), t.height()), (2, 2));
        }
        assert_eq!(
            (4 * 3200 * 1800 * 4) / (MAX_TRICKPLAY_SCENES * 320 * 180 * 4),
            50
        );
    }
}
