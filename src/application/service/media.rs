//! Bounded in-memory image pipeline plus explicit, audited export.
//!
//! Media keys, direct paths, URLs and hashes never reach the index. Previews
//! live only in memory for the session. The only disk write is an explicit,
//! audited export of the downloaded original bytes to an owner-chosen
//! destination (see [`save_image`]); nothing else is persisted.
//!
//! Downloads are explicit, one at a time, capped by wire/plaintext limits and a
//! timeout, and decoded off the runtime thread with bounded dimensions and
//! allocation. Restricted content never reaches this module.

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::prelude::*;

use crate::application::session_owner::SessionOwner;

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
        Ok(Err(_)) => return Err(("Image download failed".to_owned(), true)),
        Ok(Ok(bytes)) => bytes,
    };
    tokio::task::spawn_blocking(move || decode_image(&bytes))
        .await
        .map_err(|err| (format!("Image decode task failed: {err}"), true))?
        .map_err(|reason| (reason, true))
}

/// Filename extension for a declared mimetype. The bytes are saved unchanged,
/// so this only labels the file; it never re-encodes or resizes.
pub fn extension_for(mimetype: &str) -> &'static str {
    match mimetype.split(';').next().unwrap_or(mimetype).trim() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "bin",
    }
}

/// Download the original bytes and write them to an explicit, owner-chosen
/// destination. Every attempt appends one audit line before the UI is told the
/// outcome; a missing audit log fails the export instead of writing unlogged.
pub(crate) async fn save_image(
    client: Arc<Client>,
    image: wa::message::ImageMessage,
    destination: PathBuf,
    chat: &str,
    id: &str,
) -> Result<u64, (String, bool)> {
    if let Err(reason) = check_declared_length(image.file_length) {
        return Err((reason, false));
    }
    if let Err(reason) = check_destination(&destination) {
        return Err((reason, false));
    }
    let limits = DownloadLimits::new(MAX_MEDIA_BYTES, MAX_MEDIA_BYTES);
    let downloaded = tokio::time::timeout(DOWNLOAD_TIMEOUT, client.download(&image, limits)).await;
    let bytes = match downloaded {
        Err(_) => return Err(("Image download timed out".to_owned(), true)),
        Ok(Err(_)) => return Err(("Image download failed".to_owned(), true)),
        Ok(Ok(bytes)) => bytes,
    };
    if bytes.len() as u64 > MAX_MEDIA_BYTES {
        return Err(("Image is larger than 10 MB".to_owned(), false));
    }
    let chat = chat.to_owned();
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || save_bytes(&chat, &id, &destination, &bytes))
        .await
        .map_err(|err| (format!("Save task failed: {err}"), true))?
        .map_err(|reason| (reason, false))
}

fn save_bytes(chat: &str, id: &str, destination: &Path, bytes: &[u8]) -> Result<u64, String> {
    let mut audit = open_audit()?;
    let length = bytes.len() as u64;
    match write_original(destination, bytes) {
        Ok(()) => {
            write_audit(&mut audit, chat, id, destination, length, "written").map_err(|err| {
                format!(
                    "Image written to {} but the audit record failed: {err}",
                    destination.display()
                )
            })?;
            Ok(length)
        }
        Err(reason) => {
            let _ = write_audit(&mut audit, chat, id, destination, length, "failed");
            Err(reason)
        }
    }
}

/// Validate an explicit export destination before downloading anything. The
/// folder must exist (or be creatable), be owned by the current user, be free
/// of group/other write permission, and the file must not exist or be a
/// symlink. Any failure is non-retryable until the owner changes the path.
pub(crate) fn check_destination(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("Destination must be an absolute path".to_owned());
    }
    if path.file_name().is_none() {
        return Err("Destination must name a file".to_owned());
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err("Destination is a symlink".to_owned());
        }
        Ok(_) => return Err("Destination already exists".to_owned()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("Destination is not accessible: {err}")),
    }
    let parent = path
        .parent()
        .ok_or_else(|| "Destination has no folder".to_owned())?;
    ensure_private_dir(parent)?;
    let meta = std::fs::symlink_metadata(parent)
        .map_err(|err| format!("Destination folder is not accessible: {err}"))?;
    if meta.file_type().is_symlink() {
        return Err("Destination folder is a symlink".to_owned());
    }
    if !meta.is_dir() {
        return Err("Destination folder is not a directory".to_owned());
    }
    if meta.uid() != effective_uid()? {
        return Err("Destination folder is not owned by you".to_owned());
    }
    if meta.mode() & 0o022 != 0 {
        return Err("Destination folder is writable by other users".to_owned());
    }
    Ok(())
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err("Destination folder is a symlink".to_owned());
            }
            if !meta.is_dir() {
                return Err("Destination folder is not a directory".to_owned());
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir)
                .map_err(|err| format!("Could not create destination folder: {err}"))?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|err| format!("Could not secure destination folder: {err}"))?;
            Ok(())
        }
        Err(err) => Err(format!("Destination folder is not accessible: {err}")),
    }
}

/// Effective uid without `libc`, via `/proc` because the app is Linux-only.
fn effective_uid() -> Result<u32, String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|err| format!("Could not read process ownership: {err}"))?;
    status
        .lines()
        .find(|line| line.starts_with("Uid:"))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| "Could not determine process ownership".to_owned())
}

fn write_original(path: &Path, bytes: &[u8]) -> Result<(), String> {
    // Re-check immediately before creating: `O_CREAT|O_EXCL` also refuses an
    // existing file or a symlink at this exact path.
    check_destination(path)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|err| format!("Could not create destination: {err}"))?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(format!("Could not write destination: {err}"));
    }
    Ok(())
}

fn audit_log_path() -> PathBuf {
    Path::new(SessionOwner::SESSION_DB)
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("audit.log")
}

fn open_audit() -> Result<std::fs::File, String> {
    let path = audit_log_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|err| format!("Audit log folder is not accessible: {err}"))?;
    }
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(&path)
        .inspect(|_| {
            // Tighten an already existing log if it was created loosely.
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        })
        .map_err(|err| format!("Audit log is not writable: {err}"))
}

fn write_audit(
    audit: &mut std::fs::File,
    chat: &str,
    id: &str,
    destination: &Path,
    bytes: u64,
    result: &str,
) -> Result<(), String> {
    let destination = destination
        .display()
        .to_string()
        .replace(['\t', '\n', '\r'], "_");
    let line = format!(
        "{}\tmedia_export\tchat={:016x}\tmessage={:016x}\tbytes={bytes}\tdestination={}\tresult={result}\n",
        chrono::Utc::now().to_rfc3339(),
        fnv1a(chat),
        fnv1a(id),
        destination
    );
    audit
        .write_all(line.as_bytes())
        .and_then(|()| audit.sync_data())
        .map_err(|err| format!("Audit record could not be written: {err}"))
}

/// Stable 64-bit FNV-1a: the audit log correlates events without storing a raw
/// chat JID or message id, and does not depend on `DefaultHasher` stability.
fn fnv1a(value: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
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

    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::path::PathBuf;

    fn temp_dir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "wsrustico-media-{}-{unique}-{label}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[test]
    fn maps_mimetypes_to_extensions() {
        assert_eq!(extension_for("image/jpeg"), "jpg");
        assert_eq!(extension_for("image/jpeg; charset=binary"), "jpg");
        assert_eq!(extension_for("image/png"), "png");
        assert_eq!(extension_for("image/webp"), "webp");
        assert_eq!(extension_for("application/pdf"), "bin");
    }

    #[test]
    fn writes_private_original_and_refuses_overwrite() {
        let dir = temp_dir("write");
        let path = dir.join("photo.png");
        write_original(&path, b"\x89PNG").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"\x89PNG");
        let mode = std::fs::symlink_metadata(&path).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let reason = write_original(&path, b"again").unwrap_err();
        assert!(reason.contains("already exists"), "{reason}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_symlink_destination() {
        let dir = temp_dir("symlink");
        let target = dir.join("target.png");
        let link = dir.join("link.png");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let reason = write_original(&link, b"x").unwrap_err();
        assert!(reason.contains("symlink"), "{reason}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_shared_destination_folder() {
        let dir = temp_dir("shared");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let reason = write_original(&dir.join("a.png"), b"x").unwrap_err();
        assert!(reason.contains("writable by other users"), "{reason}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn creates_missing_destination_folder_private() {
        let dir = temp_dir("nested");
        let nested = dir.join("exports");
        let path = nested.join("a.png");
        write_original(&path, b"x").unwrap();
        let mode = std::fs::symlink_metadata(&nested).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o700);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn audit_lines_are_append_only_and_hash_identifiers() {
        let dir = temp_dir("audit");
        let log = dir.join("audit.log");
        let destination = dir.join("a.png");
        for result in ["written", "failed"] {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .open(&log)
                .unwrap();
            write_audit(
                &mut file,
                "chat@s.whatsapp.net",
                "msg-id",
                &destination,
                3,
                result,
            )
            .unwrap();
        }
        let text = std::fs::read_to_string(&log).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("result=written"));
        assert!(text.contains("result=failed"));
        assert!(!text.contains("chat@s.whatsapp.net"));
        assert!(!text.contains("msg-id"));
        assert!(text.contains("a.png"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
