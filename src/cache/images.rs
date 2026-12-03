//! Image cache.
//!
//! Implements the brief's point B directly:
//!   - thumbnails and full-size images are two SEPARATE caches with separate (small) byte
//!     budgets, so a chat list full of thumbnails can't starve out the one or two full-size
//!     photos someone actually opened, or vice versa.
//!   - full-size images are fetched/decoded only when actually opened, never pre-fetched for
//!     the whole visible chat list.
//!   - GIFs and video are explicitly NOT handled here - decoding every frame of an animated
//!     sticker just because it scrolled past would blow the memory budget for nothing; those
//!     get a static preview frame (first video thumbnail TDLib already gives you) until the
//!     user actually opens them, at which point a dedicated player (not built yet - see
//!     README roadmap stage 4) would stream rather than fully decode up front.
//!   - old entries fall off via the byte-bounded LRU in cache::lru, not a manual size check
//!     scattered through this file.

use serde_json::{json, Value};

use super::lru::ByteBoundedLru;
use crate::telegram::TdClient;

const THUMB_CACHE_BYTES: usize = 4 * 1024 * 1024; // ~8MB of chat-list thumbnails
const FULL_CACHE_BYTES: usize = 48 * 1024 * 1024; // ~48MB of opened full-size images

/// A decoded, ready-to-paint image. Kept as raw RGBA8 + dimensions rather than re-decoding on
/// every paint; `image::RgbaImage` already stores it this way, we just keep the type local so
/// `cache/mod.rs` callers don't need the `image` crate in scope.
#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba8: Vec<u8>,
}

impl DecodedImage {
    fn size_bytes(&self) -> usize {
        self.rgba8.len()
    }
}

pub struct ImageCache {
    client: TdClient,
    thumbnails: ByteBoundedLru<i32, DecodedImage>, // keyed by TDLib file_id
    full_size: ByteBoundedLru<i32, DecodedImage>,
}

impl ImageCache {
    pub fn new(client: TdClient) -> Self {
        Self {
            client,
            thumbnails: ByteBoundedLru::new(THUMB_CACHE_BYTES),
            full_size: ByteBoundedLru::new(FULL_CACHE_BYTES),
        }
    }

    /// Minithumbnails are tiny (a few hundred bytes of JPEG) and come embedded directly in chat
    /// list responses (see telegram::chats) - no TDLib round-trip, just decode-and-cache.
    pub fn decode_minithumbnail(&mut self, file_id: i32, jpeg_bytes: &[u8]) -> Option<&DecodedImage> {
        if !self.thumbnails.contains(&file_id) {
            let decoded = decode_bytes(jpeg_bytes)?;
            let size = decoded.size_bytes();
            self.thumbnails.put(file_id, decoded, size);
        }
        self.thumbnails.get(&file_id)
    }

    /// Fetches and decodes a full-size image by TDLib file id, only called when the user has
    /// actually opened the message (never for list-scrolling). Downloads through TDLib
    /// (`downloadFile`) rather than any direct HTTP call - TDLib owns the actual transfer,
    /// retry, and on-disk file management.
    pub async fn load_full_size(&mut self, file_id: i32) -> Result<&DecodedImage, String> {
        if self.full_size.contains(&file_id) {
            return Ok(self.full_size.get(&file_id).expect("just checked contains"));
        }

        let local_path = self.download(file_id).await?;
        let bytes = tokio::fs::read(&local_path).await.map_err(|e| e.to_string())?;
        let decoded = decode_bytes(&bytes).ok_or("failed to decode downloaded image")?;
        let size = decoded.size_bytes();
        self.full_size.put(file_id, decoded, size);
        Ok(self.full_size.get(&file_id).expect("just inserted"))
    }

    async fn download(&self, file_id: i32) -> Result<String, String> {
        let resp = self
            .client
            .call(
                "downloadFile",
                json!({
                    "file_id": file_id,
                    "priority": 32,
                    "offset": 0,
                    "limit": 0,
                    "synchronous": true,
                }),
                std::time::Duration::from_secs(60),
            )
            .await
            .map_err(|e| e.to_string())?;

        resp.get("local")
            .and_then(|l| l.get("path"))
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .ok_or_else(|| "downloadFile did not return a local path".to_string())
    }

    pub fn memory_usage_bytes(&self) -> usize {
        self.thumbnails.current_bytes() + self.full_size.current_bytes()
    }
}

fn decode_bytes(bytes: &[u8]) -> Option<DecodedImage> {
    decode_image_bytes(bytes)
}

pub fn encode_png(image: &DecodedImage) -> Option<Vec<u8>> {
    let rgba = image::RgbaImage::from_raw(image.width, image.height, image.rgba8.clone())?;
    let dynamic = image::DynamicImage::ImageRgba8(rgba);
    let mut bytes = Vec::new();
    dynamic
        .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
        .ok()?;
    Some(bytes)
}

/// Decode JPEG/PNG/WebP bytes into raw RGBA8. Used for TDLib minithumbnails (chat avatars and
/// message photo previews), which arrive as base64 JPEG directly in `getChat`/`getChatHistory`
/// responses - no download round-trip needed.
pub fn decode_image_bytes(bytes: &[u8]) -> Option<DecodedImage> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Some(DecodedImage { width, height, rgba8: img.into_raw() })
}

/// Decode TDLib's base64 `minithumbnail.data` field.
pub fn decode_base64_image(data: &str) -> Option<DecodedImage> {
    let bytes = base64_decode(data)?;
    decode_image_bytes(&bytes)
}

/// Minimal standard-alphabet base64 decoder (padding optional).
pub(crate) fn base64_decode(input: &str) -> Option<Vec<u8>> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut rev = [255u8; 256];
    for (i, &c) in TABLE.iter().enumerate() {
        rev[c as usize] = i as u8;
    }

    let bytes: Vec<u8> = input.bytes().filter(|&b| b != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4 + 3);
    for chunk in bytes.chunks(4) {
        let n = chunk.len();
        let mut vals = [0u8; 4];
        for (i, &b) in chunk.iter().enumerate() {
            let v = rev[b as usize];
            if v == 255 {
                return None;
            }
            vals[i] = v;
        }
        if n >= 2 {
            out.push((vals[0] << 2) | (vals[1] >> 4));
        }
        if n >= 3 {
            out.push((vals[1] << 4) | (vals[2] >> 2));
        }
        if n == 4 {
            out.push((vals[2] << 6) | vals[3]);
        }
    }
    Some(out)
}




