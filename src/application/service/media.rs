//! Bounded, in-memory image pipeline (W4b).
//!
//! The SDK image message is the only thing kept between a click and a preview.
//! It lives in memory for the current session, never on disk: media keys,
//! direct paths, URLs and hashes never reach the index, a file or a log.
//! Downloads are explicit, one at a time, capped by wire/plaintext limits and a
//! timeout, and decoded off the runtime thread with bounded dimensions and
//! allocation. Restricted content never reaches this module.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::prelude::*;

/// Maximum accepted wire and plaintext size for one image download.
pub(crate) const MAX_MEDIA_BYTES: u64 = 10 * 1024 * 1024;
/// Descriptors kept for the live session, oldest evicted first.
pub(crate) const MAX_DESCRIPTORS: usize = 512;
/// Largest edge accepted by the decoder.
pub(crate) const MAX_DECODE_EDGE: u32 = 4096;
/// Allocation ceiling for one decode.
pub(crate) const MAX_DECODE_ALLOC: u64 = 64 * 1024 * 1024;
/// Largest edge of the RGBA preview sent to the UI.
pub(crate) const MAX_PREVIEW_EDGE: u32 = 1600;
/// A click must not pin the pipeline indefinitely.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// Live-session descriptors, keyed by `(chat, id)`. Value is the SDK image
/// message, which is all `Client::download` needs. Eviction is insertion-order
/// (FIFO), so a long session cannot grow without bound.
pub(crate) struct MediaCache {
    inner: Mutex<MediaCacheInner>,
}

struct MediaCacheInner {
    entries: HashMap<(String, String), wa::message::ImageMessage>,
    order: VecDeque<(String, String)>,
}

impl MediaCache {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(MediaCacheInner {
                entries: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    pub(crate) fn insert(&self, chat: &str, id: &str, image: wa::message::ImageMessage) {
        let mut inner = self.inner.lock().expect("media cache poisoned");
        let key = (chat.to_owned(), id.to_owned());
        if inner.entries.insert(key.clone(), image).is_none() {
            inner.order.push_back(key);
        }
        while inner.order.len() > MAX_DESCRIPTORS {
            if let Some(oldest) = inner.order.pop_front() {
                inner.entries.remove(&oldest);
            }
        }
    }

    pub(crate) fn get(&self, chat: &str, id: &str) -> Option<wa::message::ImageMessage> {
        let inner = self.inner.lock().expect("media cache poisoned");
        inner
            .entries
            .get(&(chat.to_owned(), id.to_owned()))
            .cloned()
    }

    pub(crate) fn remove_message(&self, chat: &str, id: &str) {
        let mut inner = self.inner.lock().expect("media cache poisoned");
        let key = (chat.to_owned(), id.to_owned());
        if inner.entries.remove(&key).is_some() {
            inner.order.retain(|entry| entry != &key);
        }
    }

    pub(crate) fn remove_chat(&self, chat: &str) {
        let mut inner = self.inner.lock().expect("media cache poisoned");
        inner
            .entries
            .retain(|(entry_chat, _), _| entry_chat != chat);
        inner.order.retain(|(entry_chat, _)| entry_chat != chat);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner
            .lock()
            .expect("media cache poisoned")
            .entries
            .len()
    }
}

/// RGBA preview ready for Slint. Bounded by [`MAX_PREVIEW_EDGE`].
pub(crate) struct DecodedImage {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgba: Vec<u8>,
}

/// Fail before touching the network when the message already advertises an
/// over-budget payload.
pub(crate) fn check_declared_length(length: Option<u64>) -> Result<(), String> {
    match length {
        Some(length) if length > MAX_MEDIA_BYTES => Err(format!(
            "Image is larger than {} MB",
            MAX_MEDIA_BYTES / (1024 * 1024)
        )),
        _ => Ok(()),
    }
}

/// Decode and downscale one image. Pure and synchronous so it can run inside
/// `spawn_blocking`. Neither the input nor the error carries a URL or key.
pub(crate) fn decode_image(bytes: &[u8]) -> Result<DecodedImage, String> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| format!("Image format could not be read: {err}"))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_EDGE);
    limits.max_image_height = Some(MAX_DECODE_EDGE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|err| format!("Image could not be decoded: {err}"))?;
    // `thumbnail` can upscale, so only shrink when an edge is actually too big.
    let scaled = if decoded.width() > MAX_PREVIEW_EDGE || decoded.height() > MAX_PREVIEW_EDGE {
        decoded.thumbnail(MAX_PREVIEW_EDGE, MAX_PREVIEW_EDGE)
    } else {
        decoded
    };
    let rgba = scaled.to_rgba8();
    let (width, height) = rgba.dimensions();
    Ok(DecodedImage {
        width,
        height,
        rgba: rgba.into_raw(),
    })
}

/// Download and decode one image under every application bound. The boolean in
/// the error says whether retrying can help (timeouts and transient download
/// failures) or not (declared oversize).
pub(crate) async fn load_image(
    client: Arc<Client>,
    image: wa::message::ImageMessage,
) -> Result<DecodedImage, (String, bool)> {
    if let Err(reason) = check_declared_length(image.file_length) {
        return Err((reason, false));
    }
    let limits = DownloadLimits::new(MAX_MEDIA_BYTES, MAX_MEDIA_BYTES);
    let downloaded = tokio::time::timeout(DOWNLOAD_TIMEOUT, client.download(&image, limits)).await;
    let bytes = match downloaded {
        Err(_) => return Err(("Image download timed out".to_owned(), true)),
        Ok(Err(err)) => return Err((format!("Image download failed: {err}"), true)),
        Ok(Ok(bytes)) => bytes,
    };
    tokio::task::spawn_blocking(move || decode_image(&bytes))
        .await
        .map_err(|err| (format!("Image decode task failed: {err}"), true))?
        .map_err(|reason| (reason, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, ImageBuffer, ImageFormat, Rgb, Rgba};

    fn encode(format: ImageFormat) -> Vec<u8> {
        let image = if format == ImageFormat::Jpeg {
            DynamicImage::ImageRgb8(ImageBuffer::from_pixel(4, 3, Rgb([10, 20, 30])))
        } else {
            DynamicImage::ImageRgba8(ImageBuffer::from_pixel(4, 3, Rgba([10, 20, 30, 255])))
        };
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, format).unwrap();
        bytes.into_inner()
    }

    #[test]
    fn decodes_png_and_jpeg_within_bounds() {
        let png = decode_image(&encode(ImageFormat::Png)).unwrap();
        assert_eq!((png.width, png.height), (4, 3));
        assert_eq!(png.rgba.len(), 4 * 3 * 4);

        let jpeg = decode_image(&encode(ImageFormat::Jpeg)).unwrap();
        assert_eq!((jpeg.width, jpeg.height), (4, 3));
        assert_eq!(jpeg.rgba.len(), 4 * 3 * 4);
    }

    #[test]
    fn rejects_corrupt_bytes_without_panicking() {
        assert!(decode_image(b"not an image").is_err());
        assert!(decode_image(&[]).is_err());
    }

    #[test]
    fn rejects_declared_oversize_before_download() {
        assert_eq!(check_declared_length(None), Ok(()));
        assert_eq!(check_declared_length(Some(MAX_MEDIA_BYTES)), Ok(()));
        let reason = check_declared_length(Some(MAX_MEDIA_BYTES + 1)).unwrap_err();
        assert!(reason.contains("10 MB"));
    }

    #[test]
    fn descriptor_cache_evicts_oldest_and_drops_a_chat() {
        let cache = MediaCache::new();
        for index in 0..=MAX_DESCRIPTORS {
            cache.insert(
                "chat",
                &index.to_string(),
                wa::message::ImageMessage::default(),
            );
        }
        assert_eq!(cache.len(), MAX_DESCRIPTORS);
        assert!(cache.get("chat", "0").is_none());
        assert!(cache.get("chat", &MAX_DESCRIPTORS.to_string()).is_some());

        let other = (MAX_DESCRIPTORS + 1).to_string();
        cache.insert("other", &other, wa::message::ImageMessage::default());
        cache.remove_chat("other");
        assert!(cache.get("other", &other).is_none());
        // The new insert evicted the oldest chat descriptor first.
        assert_eq!(cache.len(), MAX_DESCRIPTORS - 1);
    }
}
