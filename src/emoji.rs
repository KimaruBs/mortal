//! Exact Telegram Desktop Apple-style static emoji plus the curated animated WebP subset.
//!
//! The static sprites are Telegram Desktop's GPLv3 `Telegram/Resources/emoji` sheets, in the
//! order of its `emoji.txt` catalogue. Each cell is 72x72; we crop and resize on demand and
//! cache both decoded sheets and finished Slint images. Animated files are Telegram's TGS
//! animations pre-rendered by the telemoji project to WebP; Slint plays animated WebP itself.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

const STATIC_MAP: &str = include_str!("../assets/emoji_static_map.tsv");
const SHEETS: [&[u8]; 8] = [
    include_bytes!("../assets/emoji/static/emoji_1.webp"),
    include_bytes!("../assets/emoji/static/emoji_2.webp"),
    include_bytes!("../assets/emoji/static/emoji_3.webp"),
    include_bytes!("../assets/emoji/static/emoji_4.webp"),
    include_bytes!("../assets/emoji/static/emoji_5.webp"),
    include_bytes!("../assets/emoji/static/emoji_6.webp"),
    include_bytes!("../assets/emoji/static/emoji_7.webp"),
    include_bytes!("../assets/emoji/static/emoji_8.webp"),
];

thread_local! {
    static SHEET_CACHE: RefCell<HashMap<u8, image::RgbaImage>> = RefCell::new(HashMap::new());
    static IMAGE_CACHE: RefCell<HashMap<String, Image>> = RefCell::new(HashMap::new());
}

fn static_index() -> &'static HashMap<String, (u8, u16)> {
    static INDEX: OnceLock<HashMap<String, (u8, u16)>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut map = HashMap::new();
        for line in STATIC_MAP.lines() {
            let mut parts = line.split('\t');
            let Some(key) = parts.next() else { continue };
            let Some(sheet) = parts.next().and_then(|s| s.parse::<u8>().ok()) else { continue };
            let Some(index) = parts.next().and_then(|s| s.parse::<u16>().ok()) else { continue };
            map.insert(key.to_string(), (sheet, index));
            // Most keyboards include U+FE0F, while some fonts/catalogues omit it.
            let normalized = normalize_key(key);
            map.entry(normalized).or_insert((sheet, index));
        }
        map
    })
}

/// `U+1F389` style key used by the animated asset filenames.
pub fn key_for_text(text: &str) -> String {
    text.chars()
        .map(|c| format!("{:X}", c as u32))
        .collect::<Vec<_>>()
        .join("_")
}

/// Strip variation selectors so `❤` and `❤️` share one asset.
pub fn normalize_key(key: &str) -> String {
    key.split('_')
        .filter(|part| *part != "FE0F" && *part != "FE0E")
        .collect::<Vec<_>>()
        .join("_")
}

pub fn image_for_key(key: &str, size: u32) -> Option<Image> {
    let normalized = normalize_key(key);
    let cache_key = format!("{normalized}@{size}");
    if let Some(image) = IMAGE_CACHE.with(|cache| cache.borrow().get(&cache_key).cloned()) {
        return Some(image);
    }

    // Animated WebP is decoded by Slint's animated-image backend and loops by itself.
    let image = if let Some(bytes) = crate::emoji_assets::animated_bytes(&normalized) {
        Image::load_from_data(bytes, Some("webp"))
            .ok()
            .or_else(|| static_image(&normalized, size))
    } else {
        static_image(&normalized, size)
    }?;

    IMAGE_CACHE.with(|cache| {
        cache.borrow_mut().insert(cache_key, image.clone());
    });
    Some(image)
}

fn static_image(key: &str, size: u32) -> Option<Image> {
    let (sheet_number, index) = *static_index().get(key)?;
    if sheet_number == 0 || sheet_number as usize > SHEETS.len() {
        return None;
    }
    let sheet = SHEET_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(sheet) = cache.get(&sheet_number) {
            return Some(sheet.clone());
        }
        let bytes = SHEETS[(sheet_number - 1) as usize];
        let decoded = image::load_from_memory_with_format(bytes, image::ImageFormat::WebP)
            .ok()?
            .to_rgba8();
        cache.insert(sheet_number, decoded.clone());
        Some(decoded)
    })?;

    const CELL: u32 = 72;
    const COLS: u32 = 32;
    let cell_x = (index as u32 % COLS) * CELL;
    let cell_y = (index as u32 / COLS) * CELL;
    if cell_x + CELL > sheet.width() || cell_y + CELL > sheet.height() {
        return None;
    }
    let crop = image::imageops::crop_imm(&sheet, cell_x, cell_y, CELL, CELL).to_image();
    let resized = image::imageops::resize(
        &crop,
        size.max(1),
        size.max(1),
        image::imageops::FilterType::Lanczos3,
    );
    let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        resized.as_raw(),
        resized.width(),
        resized.height(),
    );
    Some(Image::from_rgba8(buffer))
}
