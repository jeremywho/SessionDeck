
use std::io::Cursor;

use base64::Engine as _;
use image::{DynamicImage, GenericImageView, ImageFormat, imageops::FilterType};

/// `chat.js` `MAX_SIDE` and `MAX_BYTES`: a paste here must reach a session as the web pane sends it.
pub const MAX_IMAGE_SIDE: u32 = 2000;
pub const MAX_IMAGE_BYTES: usize = 3_670_016;
pub const PREVIEW_SIDE: u32 = 512;
const JPEG_QUALITY: u8 = 85;
const MAX_DECODE_BMP_BYTES: usize = 128 * 1024 * 1024;
const MAX_IMAGE_DIMENSION: u32 = 16_384;

const PASS_THROUGH_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedImage {
    pub media_type: String,
    pub base64_data: String,
    pub preview_png: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardImage {
    pub bytes: Vec<u8>,
    pub media_type: &'static str,
}

pub fn detect_image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 54 && &bytes[0..2] == b"BM" {
        return Some("image/bmp");
    }
    None
}

fn image_format_for(media_type: &str) -> Option<ImageFormat> {
    match media_type {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/gif" => Some(ImageFormat::Gif),
        "image/webp" => Some(ImageFormat::WebP),
        "image/bmp" => Some(ImageFormat::Bmp),
        _ => None,
    }
}

pub fn prepare_image_attachment(raw_bytes: &[u8]) -> Result<PreparedImage, String> {
    prepare_image_with_limits(raw_bytes, MAX_IMAGE_SIDE, MAX_IMAGE_BYTES)
}

pub fn prepare_image_with_limits(raw_bytes: &[u8], max_side: u32, max_bytes: usize) -> Result<PreparedImage, String> {
    const UNREADABLE: &str = "This image could not be read";
    let media_type = detect_image_media_type(raw_bytes).ok_or_else(|| UNREADABLE.to_string())?;
    let format = image_format_for(media_type).ok_or_else(|| UNREADABLE.to_string())?;
    let decoded = image::load_from_memory_with_format(raw_bytes, format).map_err(|_| UNREADABLE.to_string())?;
    let (w, h) = decoded.dimensions();
    if w == 0 || h == 0 {
        return Err(UNREADABLE.to_string());
    }

    let scale = (f64::from(max_side) / f64::from(w.max(h))).min(1.0);
    let redraw = scale < 1.0 || raw_bytes.len() > max_bytes || !PASS_THROUGH_TYPES.contains(&media_type);
    if !redraw {
        return Ok(PreparedImage {
            media_type: media_type.to_string(),
            base64_data: base64::engine::general_purpose::STANDARD.encode(raw_bytes),
            preview_png: preview_png(&decoded)?,
            width: w,
            height: h,
        });
    }

    let drawn = if scale < 1.0 {
        let nw = ((f64::from(w) * scale).round() as u32).max(1);
        let nh = ((f64::from(h) * scale).round() as u32).max(1);
        decoded.resize_exact(nw, nh, FilterType::CatmullRom)
    } else {
        decoded
    };
    let (nw, nh) = drawn.dimensions();
    let mut out_type = "image/png";
    let mut bytes = encode(&drawn, ImageFormat::Png)?;
    if bytes.len() > max_bytes {
        bytes = encode_jpeg(&drawn)?;
        out_type = "image/jpeg";
    }
    Ok(PreparedImage {
        media_type: out_type.to_string(),
        base64_data: base64::engine::general_purpose::STANDARD.encode(&bytes),
        preview_png: preview_png(&drawn)?,
        width: nw,
        height: nh,
    })
}

fn encode(img: &DynamicImage, format: ImageFormat) -> Result<Vec<u8>, String> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, format).map_err(|e| format!("Failed to encode image: {e}"))?;
    Ok(out.into_inner())
}

fn encode_jpeg(img: &DynamicImage) -> Result<Vec<u8>, String> {
    let rgb = DynamicImage::ImageRgb8(img.to_rgb8());
    let mut out = Vec::new();
    rgb.write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY))
        .map_err(|e| format!("Failed to encode JPEG: {e}"))?;
    Ok(out)
}

fn preview_png(img: &DynamicImage) -> Result<Vec<u8>, String> {
    let (w, h) = img.dimensions();
    if w.max(h) <= PREVIEW_SIDE {
        return encode(img, ImageFormat::Png);
    }
    encode(&img.thumbnail(PREVIEW_SIDE, PREVIEW_SIDE), ImageFormat::Png)
}

pub fn encoded_image_to_png(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let media_type = detect_image_media_type(bytes).ok_or("Unsupported image format.")?;
    if media_type == "image/png" {
        return Ok(bytes.to_vec());
    }
    if media_type == "image/bmp" {
        return bmp_to_png(bytes);
    }
    let format = image_format_for(media_type).ok_or("Unsupported image format.")?;
    let decoded = image::load_from_memory_with_format(bytes, format).map_err(|e| format!("Failed to decode image: {e}"))?;
    encode(&decoded, ImageFormat::Png)
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_i32_le(bytes: &[u8], offset: usize) -> Option<i32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn extract_masked_channel(word: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    if max_val == 0 {
        return 0;
    }
    let val = (word & mask) >> shift;
    if max_val == 255 {
        val as u8
    } else {
        ((u64::from(val) * 255 + u64::from(max_val / 2)) / u64::from(max_val)) as u8
    }
}

pub fn bmp_to_png(bmp: &[u8]) -> Result<Vec<u8>, String> {
    if bmp.len() < 54 || &bmp[0..2] != b"BM" {
        return Err("Invalid BMP header.".to_string());
    }
    let pixel_offset = read_u32_le(bmp, 10).ok_or_else(|| "Truncated BMP header.".to_string())?;
    let dib_pixel_offset = (pixel_offset as usize).checked_sub(14);
    dib_to_png_inner(&bmp[14..], dib_pixel_offset)
}

pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>, String> {
    dib_to_png_inner(dib, None)
}

fn dib_to_png_inner(dib: &[u8], explicit_pixel_offset: Option<usize>) -> Result<Vec<u8>, String> {
    if dib.len() < 40 {
        return Err("Clipboard bitmap header is truncated.".to_string());
    }
    if dib.len() > MAX_DECODE_BMP_BYTES {
        return Err("Clipboard image is too large to process.".to_string());
    }

    let header_size = read_u32_le(dib, 0).ok_or("Invalid DIB header size.")? as usize;
    if header_size < 40 || header_size > dib.len() {
        return Err("Unsupported DIB header size.".to_string());
    }

    let width_raw = read_i32_le(dib, 4).ok_or("Invalid DIB width.")?;
    let height_raw = read_i32_le(dib, 8).ok_or("Invalid DIB height.")?;
    let bit_count = read_u16_le(dib, 14).ok_or("Invalid DIB bit depth.")?;
    let compression = read_u32_le(dib, 16).ok_or("Invalid DIB compression.")?;
    let colors_used = read_u32_le(dib, 32).ok_or("Invalid DIB color count.")?;

    if width_raw <= 0 || height_raw == 0 {
        return Err("Clipboard bitmap has invalid dimensions.".to_string());
    }
    let width = width_raw as u32;
    let top_down = height_raw < 0;
    let height = height_raw.unsigned_abs();
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err("Clipboard image dimensions exceed supported limits.".to_string());
    }

    const BI_RGB: u32 = 0;
    const BI_BITFIELDS: u32 = 3;
    if compression != BI_RGB && compression != BI_BITFIELDS {
        return Err(format!("Unsupported clipboard bitmap compression ({compression})."));
    }

    // A BITMAPINFOHEADER with BI_BITFIELDS keeps its three masks after the header; V4/V5 headers
    // carry them inside, so the palette and pixels start right after the header there.
    let (r_mask, g_mask, b_mask, a_mask, extra_mask_bytes) = if compression == BI_BITFIELDS {
        if bit_count != 16 && bit_count != 32 {
            return Err("BI_BITFIELDS is only valid for 16-bit and 32-bit bitmaps.".to_string());
        }
        let masks_offset = 40usize;
        let r = read_u32_le(dib, masks_offset).ok_or("Missing red bitmask.")?;
        let g = read_u32_le(dib, masks_offset + 4).ok_or("Missing green bitmask.")?;
        let b = read_u32_le(dib, masks_offset + 8).ok_or("Missing blue bitmask.")?;
        let a = if header_size >= 56 { read_u32_le(dib, masks_offset + 12).unwrap_or(0) } else { 0 };
        let extra = if header_size == 40 { 12usize } else { 0usize };
        (r, g, b, a, extra)
    } else if bit_count == 16 {
        (0x7C00u32, 0x03E0u32, 0x001Fu32, 0u32, 0usize)
    } else {
        (0x00FF_0000u32, 0x0000_FF00u32, 0x0000_00FFu32, 0xFF00_0000u32, 0usize)
    };

    let palette_entries = if bit_count <= 8 {
        if colors_used == 0 { 1usize << bit_count } else { colors_used as usize }
    } else {
        colors_used as usize
    };
    let palette_offset = header_size + extra_mask_bytes;
    let palette_bytes = palette_entries.checked_mul(4).ok_or("Bitmap palette size overflow.")?;
    let computed_pixel_offset = palette_offset.checked_add(palette_bytes).ok_or("Bitmap pixel offset overflow.")?;
    let pixel_offset = explicit_pixel_offset.unwrap_or(computed_pixel_offset);
    if pixel_offset > dib.len() {
        return Err("Bitmap pixel data offset exceeds buffer size.".to_string());
    }

    let width_usize = width as usize;
    let height_usize = height as usize;
    let row_bits = width_usize.checked_mul(bit_count as usize).ok_or("Bitmap row size overflow.")?;
    let row_bytes = row_bits.div_ceil(8);
    let stride = (row_bytes + 3) & !3;
    let needed = stride
        .checked_mul(height_usize)
        .and_then(|n| pixel_offset.checked_add(n))
        .ok_or("Bitmap size overflow.")?;
    if needed > dib.len() {
        return Err("Clipboard bitmap pixel data is truncated.".to_string());
    }

    let pixels = &dib[pixel_offset..];
    let pixel_count = width_usize.checked_mul(height_usize).ok_or("Bitmap pixel count overflow.")?;
    let mut rgba = vec![0u8; pixel_count * 4];
    let mut any_nonzero_alpha = false;
    let mut any_transparent = false;

    match bit_count {
        32 => {
            for y in 0..height_usize {
                let src_y = if top_down { y } else { height_usize - 1 - y };
                let row = &pixels[src_y * stride..src_y * stride + width_usize * 4];
                for x in 0..width_usize {
                    let word = u32::from_le_bytes([row[x * 4], row[x * 4 + 1], row[x * 4 + 2], row[x * 4 + 3]]);
                    let (r, g, b, a) = if compression == BI_RGB {
                        (row[x * 4 + 2], row[x * 4 + 1], row[x * 4], row[x * 4 + 3])
                    } else {
                        (
                            extract_masked_channel(word, r_mask),
                            extract_masked_channel(word, g_mask),
                            extract_masked_channel(word, b_mask),
                            if a_mask != 0 { extract_masked_channel(word, a_mask) } else { 0xFF },
                        )
                    };
                    if a != 0 {
                        any_nonzero_alpha = true;
                    }
                    if a != 0xFF {
                        any_transparent = true;
                    }
                    let dst = (y * width_usize + x) * 4;
                    rgba[dst] = r;
                    rgba[dst + 1] = g;
                    rgba[dst + 2] = b;
                    rgba[dst + 3] = a;
                }
            }
        }
        24 => {
            for y in 0..height_usize {
                let src_y = if top_down { y } else { height_usize - 1 - y };
                let row = &pixels[src_y * stride..src_y * stride + width_usize * 3];
                for x in 0..width_usize {
                    let dst = (y * width_usize + x) * 4;
                    rgba[dst] = row[x * 3 + 2];
                    rgba[dst + 1] = row[x * 3 + 1];
                    rgba[dst + 2] = row[x * 3];
                    rgba[dst + 3] = 0xFF;
                }
            }
            any_nonzero_alpha = true;
        }
        16 => {
            for y in 0..height_usize {
                let src_y = if top_down { y } else { height_usize - 1 - y };
                let row = &pixels[src_y * stride..src_y * stride + width_usize * 2];
                for x in 0..width_usize {
                    let word = u32::from(u16::from_le_bytes([row[x * 2], row[x * 2 + 1]]));
                    let dst = (y * width_usize + x) * 4;
                    rgba[dst] = extract_masked_channel(word, r_mask);
                    rgba[dst + 1] = extract_masked_channel(word, g_mask);
                    rgba[dst + 2] = extract_masked_channel(word, b_mask);
                    rgba[dst + 3] = 0xFF;
                }
            }
            any_nonzero_alpha = true;
        }
        8 | 4 | 1 => {
            let palette_end = palette_offset.checked_add(palette_bytes).ok_or("Bitmap palette overflow.")?;
            let palette = dib.get(palette_offset..palette_end).ok_or("Bitmap color palette is truncated.")?;
            for y in 0..height_usize {
                let src_y = if top_down { y } else { height_usize - 1 - y };
                let row = &pixels[src_y * stride..src_y * stride + row_bytes];
                for x in 0..width_usize {
                    let idx = match bit_count {
                        8 => row[x] as usize,
                        4 => {
                            let byte = row[x / 2];
                            if x % 2 == 0 { (byte >> 4) as usize } else { (byte & 0x0F) as usize }
                        }
                        1 => {
                            let byte = row[x / 8];
                            ((byte >> (7 - (x % 8))) & 1) as usize
                        }
                        _ => 0,
                    };
                    let p_off = idx * 4;
                    let (r, g, b) = if p_off + 3 <= palette.len() {
                        (palette[p_off + 2], palette[p_off + 1], palette[p_off])
                    } else {
                        (0, 0, 0)
                    };
                    let dst = (y * width_usize + x) * 4;
                    rgba[dst] = r;
                    rgba[dst + 1] = g;
                    rgba[dst + 2] = b;
                    rgba[dst + 3] = 0xFF;
                }
            }
            any_nonzero_alpha = true;
        }
        other => {
            return Err(format!("Unsupported clipboard bitmap bit depth ({other})."));
        }
    }

    // Many apps leave the alpha byte of a 32-bit DIB at zero; only an image with real alpha keeps it.
    let use_alpha = a_mask != 0 && any_nonzero_alpha && any_transparent;
    encode_png(width, height, &rgba, use_alpha)
}

fn encode_png(width: u32, height: u32, rgba: &[u8], use_alpha: bool) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(Cursor::new(&mut out), width, height);
        encoder.set_depth(png::BitDepth::Eight);
        if use_alpha {
            encoder.set_color(png::ColorType::Rgba);
            let mut writer = encoder.write_header().map_err(|e| format!("Failed to write PNG header: {e}"))?;
            writer.write_image_data(rgba).map_err(|e| format!("Failed to encode PNG data: {e}"))?;
        } else {
            encoder.set_color(png::ColorType::Rgb);
            let mut rgb = Vec::with_capacity((rgba.len() / 4) * 3);
            for px in rgba.as_chunks::<4>().0 {
                rgb.extend_from_slice(&px[0..3]);
            }
            let mut writer = encoder.write_header().map_err(|e| format!("Failed to write PNG header: {e}"))?;
            writer.write_image_data(&rgb).map_err(|e| format!("Failed to encode PNG data: {e}"))?;
        }
    }
    Ok(out)
}

/// What a chat paste puts in the box: text when there is any (a copy from a document carries an image too), else
/// files copied in Explorer that a chat can attach, else an image as PNG.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardPaste {
    Text(String),
    Files(Vec<std::path::PathBuf>),
    ImagePng(Vec<u8>),
    Empty,
}

/// Explorer can copy thousands of files; a chat takes a handful.
pub const MOST_PASTED_FILES: usize = 32;

/// The copied files a chat attaches: pictures and PDFs, each once, in the order copied. A folder or any other
/// kind of file is left out.
pub fn attachable_paths(paths: impl IntoIterator<Item = std::path::PathBuf>) -> Vec<std::path::PathBuf> {
    let mut kept: Vec<std::path::PathBuf> = Vec::new();
    for path in paths {
        let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
        if matches!(ext.as_deref(), Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "pdf")) && !kept.contains(&path) {
            kept.push(path);
        }
        if kept.len() == MOST_PASTED_FILES {
            break;
        }
    }
    kept
}

/// The whole paste from one `OpenClipboard`, retried while another process holds the clipboard. Reading it in
/// several opens, each tried once, lost dictated text whenever a clipboard-history reader held it for a moment.
pub fn read_clipboard_paste() -> ClipboardPaste {
    #[cfg(windows)]
    {
        win::read_paste()
    }
    #[cfg(not(windows))]
    {
        ClipboardPaste::Empty
    }
}

pub fn read_terminal_paste() -> sd_terminal::PasteContent {
    #[cfg(windows)]
    {
        win::read_terminal_paste()
    }
    #[cfg(not(windows))]
    {
        sd_terminal::PasteContent::Empty
    }
}

/// gpui's own `text()` reads a list of files as their paths run together, so text is taken from text entries only.
pub fn paste_from_item(item: Option<&gpui_kit::ClipboardItem>) -> ClipboardPaste {
    let Some(item) = item else { return ClipboardPaste::Empty };
    let text: String = item
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            gpui_kit::ClipboardEntry::String(s) => Some(s.text().as_str()),
            _ => None,
        })
        .collect();
    if !text.is_empty() {
        return ClipboardPaste::Text(text);
    }
    let files = attachable_paths(item.entries().iter().flat_map(|entry| match entry {
        gpui_kit::ClipboardEntry::ExternalPaths(paths) => paths.paths().to_vec(),
        _ => Vec::new(),
    }));
    if !files.is_empty() {
        return ClipboardPaste::Files(files);
    }
    item.entries()
        .iter()
        .find_map(|entry| match entry {
            gpui_kit::ClipboardEntry::Image(image) => encoded_image_to_png(&image.bytes).ok(),
            _ => None,
        })
        .map_or(ClipboardPaste::Empty, ClipboardPaste::ImagePng)
}

pub fn read_clipboard_text() -> Option<String> {
    #[cfg(windows)]
    {
        win::read_text()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

pub fn write_clipboard_text(text: &str) -> bool {
    #[cfg(windows)]
    {
        win::write_text(text)
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        false
    }
}

/// An image and no text: a chat paste attaches it (a copy from a document carries both, and is text).
pub fn clipboard_has_image_without_text() -> bool {
    #[cfg(windows)]
    {
        !win::has_text() && win::has_image()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Something other than text and no text: a terminal `Ctrl+V` then sends the bare `0x16`, so the CLI
/// reads the clipboard itself (`deck.html` `paste`).
pub fn has_non_text_clipboard() -> bool {
    #[cfg(windows)]
    {
        !win::has_text() && win::has_any()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::OnceLock;

    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, CountClipboardFormats, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable,
        OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
    use windows::Win32::System::Ole::{CF_BITMAP, CF_DIB, CF_DIBV5, CF_HDROP, CF_OEMTEXT, CF_TEXT, CF_UNICODETEXT};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    use windows::core::PCWSTR;

    use sd_terminal::PasteContent;

    use super::{ClipboardImage, ClipboardPaste, attachable_paths, detect_image_media_type, dib_to_png, encoded_image_to_png};
    use crate::panic_log::trace_paste;

    struct ClipboardGuard;

    const OPEN_ATTEMPTS: u32 = 20;

    impl ClipboardGuard {
        /// Another process can hold the clipboard for a moment; retry briefly rather than fail. Gives the attempt
        /// that opened it, counted from 1.
        fn open() -> Option<(Self, u32)> {
            let mut attempt = 1;
            loop {
                if unsafe { OpenClipboard(None) }.is_ok() {
                    return Some((Self, attempt));
                }
                let err = std::io::Error::last_os_error();
                if attempt == OPEN_ATTEMPTS {
                    trace_paste(&format!("clipboard open_failed attempts={OPEN_ATTEMPTS} err={err}"));
                    return None;
                }
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            let _ = unsafe { CloseClipboard() };
        }
    }

    struct LockedGlobal {
        handle: HGLOBAL,
        ptr: *const u8,
        len: usize,
    }

    impl LockedGlobal {
        fn lock(handle: HGLOBAL) -> Option<Self> {
            let len = unsafe { GlobalSize(handle) };
            if len == 0 {
                return None;
            }
            let ptr = unsafe { GlobalLock(handle) };
            if ptr.is_null() {
                return None;
            }
            Some(Self { handle, ptr: ptr.cast::<u8>(), len })
        }

        fn bytes(&self) -> &[u8] {
            unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
        }
    }

    impl Drop for LockedGlobal {
        fn drop(&mut self) {
            let _ = unsafe { GlobalUnlock(self.handle) };
        }
    }

    fn reg_fmt(cell: &OnceLock<u32>, name: &str) -> u32 {
        *cell.get_or_init(|| {
            let wide: Vec<u16> = OsStr::new(name).encode_wide().chain(std::iter::once(0)).collect();
            unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
        })
    }

    fn encoded_formats() -> [u32; 6] {
        static FMT_PNG: OnceLock<u32> = OnceLock::new();
        static FMT_IMAGE_PNG: OnceLock<u32> = OnceLock::new();
        static FMT_IMAGE_WEBP: OnceLock<u32> = OnceLock::new();
        static FMT_JFIF: OnceLock<u32> = OnceLock::new();
        static FMT_IMAGE_JPEG: OnceLock<u32> = OnceLock::new();
        static FMT_GIF: OnceLock<u32> = OnceLock::new();
        [
            reg_fmt(&FMT_PNG, "PNG"),
            reg_fmt(&FMT_IMAGE_PNG, "image/png"),
            reg_fmt(&FMT_IMAGE_WEBP, "image/webp"),
            reg_fmt(&FMT_JFIF, "JFIF"),
            reg_fmt(&FMT_IMAGE_JPEG, "image/jpeg"),
            reg_fmt(&FMT_GIF, "GIF"),
        ]
    }

    fn available(fmt: u32) -> bool {
        fmt != 0 && unsafe { IsClipboardFormatAvailable(fmt) }.is_ok()
    }

    fn read_format(fmt: u32) -> Option<Vec<u8>> {
        if !available(fmt) {
            return None;
        }
        let handle = unsafe { GetClipboardData(fmt) }.ok()?;
        let locked = LockedGlobal::lock(HGLOBAL(handle.0))?;
        Some(locked.bytes().to_vec())
    }

    enum RawImage {
        Encoded(ClipboardImage),
        Dib(Vec<u8>),
    }

    impl RawImage {
        /// Decoding a bitmap is slow, so it is done after the clipboard is closed again.
        fn finish(self) -> Option<ClipboardImage> {
            match self {
                RawImage::Encoded(image) => Some(image),
                RawImage::Dib(dib) => Some(ClipboardImage { bytes: dib_to_png(&dib).ok()?, media_type: "image/png" }),
            }
        }
    }

    /// Needs the clipboard open.
    fn image_in_open_clipboard() -> Option<RawImage> {
        for fmt in encoded_formats() {
            if let Some(bytes) = read_format(fmt)
                && let Some(media_type) = detect_image_media_type(&bytes)
            {
                return Some(RawImage::Encoded(ClipboardImage { bytes, media_type }));
            }
        }
        [CF_DIBV5.0 as u32, CF_DIB.0 as u32].into_iter().find_map(read_format).map(RawImage::Dib)
    }

    /// Needs the clipboard open.
    fn text_in_open_clipboard() -> Option<String> {
        let bytes = read_format(CF_UNICODETEXT.0 as u32)?;
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|&[a, b]| u16::from_le_bytes([a, b])).collect();
        let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
        let text = String::from_utf16_lossy(&units[..end]);
        (!text.is_empty()).then_some(text)
    }

    /// Needs the clipboard open. The files Explorer put there, read through the shell so the list's layout is its own.
    fn files_in_open_clipboard() -> Vec<std::path::PathBuf> {
        use std::os::windows::ffi::OsStringExt;
        if !available(CF_HDROP.0 as u32) {
            return Vec::new();
        }
        let Ok(handle) = (unsafe { GetClipboardData(CF_HDROP.0 as u32) }) else { return Vec::new() };
        let drop = HDROP(handle.0);
        let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
        let names = (0..count).filter_map(|i| {
            let len = unsafe { DragQueryFileW(drop, i, None) } as usize;
            if len == 0 {
                return None;
            }
            let mut buf = vec![0u16; len + 1];
            let got = (unsafe { DragQueryFileW(drop, i, Some(&mut buf)) } as usize).min(len);
            (got > 0).then(|| std::path::PathBuf::from(std::ffi::OsString::from_wide(&buf[..got])))
        });
        attachable_paths(names)
    }

    pub fn read_text() -> Option<String> {
        let (_guard, _) = ClipboardGuard::open()?;
        text_in_open_clipboard()
    }

    enum Found {
        Text(String),
        Files(Vec<std::path::PathBuf>),
        Image(RawImage),
        Nothing { has_text: bool, has_image: bool },
    }

    /// Everything a paste needs from one open. The guard is dropped on return, so callers log with the clipboard
    /// already closed again.
    fn read_once(want_image: bool) -> Option<(Found, u32)> {
        let (_guard, attempts) = ClipboardGuard::open()?;
        if let Some(text) = text_in_open_clipboard() {
            return Some((Found::Text(text), attempts));
        }
        if want_image {
            let files = files_in_open_clipboard();
            if !files.is_empty() {
                return Some((Found::Files(files), attempts));
            }
        }
        let (has_text, has_image) = (has_text(), has_image());
        if want_image
            && !has_text
            && let Some(raw) = image_in_open_clipboard()
        {
            return Some((Found::Image(raw), attempts));
        }
        Some((Found::Nothing { has_text, has_image }, attempts))
    }

    pub fn read_paste() -> ClipboardPaste {
        let Some((found, attempts)) = read_once(true) else { return ClipboardPaste::Empty };
        let empty = |has_text: bool, has_image: bool| {
            trace_paste(&format!("clipboard read_paste empty attempts={attempts} has_text={has_text} has_image={has_image}"));
            ClipboardPaste::Empty
        };
        match found {
            Found::Text(text) => {
                trace_paste(&format!("clipboard read_paste ok attempts={attempts} kind=text chars={}", text.chars().count()));
                ClipboardPaste::Text(text)
            }
            Found::Files(files) => {
                trace_paste(&format!("clipboard read_paste ok attempts={attempts} kind=files count={}", files.len()));
                ClipboardPaste::Files(files)
            }
            Found::Image(raw) => match raw.finish().and_then(|image| encoded_image_to_png(&image.bytes).ok()) {
                Some(png) => {
                    trace_paste(&format!("clipboard read_paste ok attempts={attempts} kind=image bytes={}", png.len()));
                    ClipboardPaste::ImagePng(png)
                }
                None => empty(false, true),
            },
            Found::Nothing { has_text, has_image } => empty(has_text, has_image),
        }
    }

    pub fn read_terminal_paste() -> PasteContent {
        let Some((found, attempts)) = read_once(false) else { return PasteContent::Empty };
        match found {
            Found::Text(text) => {
                trace_paste(&format!("clipboard read_terminal_paste ok attempts={attempts} kind=text chars={}", text.chars().count()));
                PasteContent::Text(text)
            }
            Found::Image(_) | Found::Files(_) | Found::Nothing { has_text: false, has_image: true } => {
                trace_paste(&format!("clipboard read_terminal_paste ok attempts={attempts} kind=image"));
                PasteContent::NonTextImage
            }
            Found::Nothing { has_text, has_image } => {
                trace_paste(&format!("clipboard read_terminal_paste empty attempts={attempts} has_text={has_text} has_image={has_image}"));
                PasteContent::Empty
            }
        }
    }

    pub fn write_text(text: &str) -> bool {
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let byte_len = wide.len() * 2;
        let Some((_guard, _)) = ClipboardGuard::open() else { return false };
        unsafe {
            let Ok(hglobal) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else { return false };
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                let _ = GlobalFree(Some(hglobal));
                return false;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), ptr.cast::<u8>(), byte_len);
            let _ = GlobalUnlock(hglobal);
            if EmptyClipboard().is_err() {
                let _ = GlobalFree(Some(hglobal));
                return false;
            }
            // On success the clipboard owns the memory; it is freed only when the handoff fails.
            if SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hglobal.0))).is_err() {
                let _ = GlobalFree(Some(hglobal));
                return false;
            }
        }
        true
    }

    pub fn has_text() -> bool {
        [CF_UNICODETEXT.0, CF_TEXT.0, CF_OEMTEXT.0].into_iter().any(|f| available(u32::from(f)))
    }

    pub fn has_image() -> bool {
        [CF_DIB.0, CF_DIBV5.0, CF_BITMAP.0].into_iter().any(|f| available(u32::from(f)))
            || encoded_formats().into_iter().any(available)
    }

    pub fn has_any() -> bool {
        unsafe { CountClipboardFormats() > 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba, RgbaImage};
    use std::path::PathBuf;

    #[test]
    fn pasted_files_keep_pictures_and_pdfs_once_each_in_order() {
        let paths = ["C:\\a\\shot.PNG", "C:\\a\\notes.txt", "C:\\a\\folder", "C:\\a\\doc.pdf", "C:\\a\\shot.PNG", "C:\\a\\x.JpEg", "C:\\a\\y.gif", "C:\\a\\z.webp", "C:\\a\\old.bmp", "C:\\a\\song.mp3"];
        let kept = attachable_paths(paths.iter().map(PathBuf::from));
        let names: Vec<_> = kept.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["shot.PNG", "doc.pdf", "x.JpEg", "y.gif", "z.webp"]);
        assert!(attachable_paths(Vec::<PathBuf>::new()).is_empty());
        assert!(attachable_paths([PathBuf::from("C:\\a\\pdf")]).is_empty(), "a name is not an extension");
    }

    #[test]
    fn a_paste_of_thousands_of_files_attaches_a_handful() {
        let many = (0..1000).map(|i| PathBuf::from(format!("C:\\a\\{i}.png")));
        let kept = attachable_paths(many);
        assert_eq!(kept.len(), MOST_PASTED_FILES);
        assert_eq!(kept[0], PathBuf::from("C:\\a\\0.png"));
    }

    #[test]
    fn a_gpui_paste_of_files_is_files_and_text_still_wins() {
        let files = gpui_kit::ClipboardEntry::ExternalPaths(gpui_kit::ExternalPaths(vec![PathBuf::from("a.pdf"), PathBuf::from("b.exe")].into()));
        let item = gpui_kit::ClipboardItem { entries: vec![files.clone()] };
        assert_eq!(paste_from_item(Some(&item)), ClipboardPaste::Files(vec![PathBuf::from("a.pdf")]));
        let with_text = gpui_kit::ClipboardItem { entries: vec![gpui_kit::ClipboardEntry::String(gpui_kit::ClipboardString::new("words".into())), files] };
        assert_eq!(paste_from_item(Some(&with_text)), ClipboardPaste::Text("words".into()));
        let nothing_usable = gpui_kit::ClipboardItem { entries: vec![gpui_kit::ClipboardEntry::ExternalPaths(gpui_kit::ExternalPaths(vec![PathBuf::from("b.exe")].into()))] };
        assert_eq!(paste_from_item(Some(&nothing_usable)), ClipboardPaste::Empty);
    }

    fn decode_png_rgba(png_bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        let img = image::load_from_memory_with_format(png_bytes, ImageFormat::Png).expect("valid PNG");
        let (w, h) = img.dimensions();
        (w, h, img.to_rgba8().into_raw())
    }

    fn make_dib_header(header_size: u32, width: i32, height: i32, bit_count: u16, compression: u32) -> Vec<u8> {
        let mut h = vec![0u8; header_size as usize];
        h[0..4].copy_from_slice(&header_size.to_le_bytes());
        h[4..8].copy_from_slice(&width.to_le_bytes());
        h[8..12].copy_from_slice(&height.to_le_bytes());
        h[12..14].copy_from_slice(&1u16.to_le_bytes());
        h[14..16].copy_from_slice(&bit_count.to_le_bytes());
        h[16..20].copy_from_slice(&compression.to_le_bytes());
        h
    }

    fn png_of(img: RgbaImage) -> Vec<u8> {
        encode(&DynamicImage::ImageRgba8(img), ImageFormat::Png).unwrap()
    }

    fn decoded(prepared: &PreparedImage) -> DynamicImage {
        let bytes = base64::engine::general_purpose::STANDARD.decode(&prepared.base64_data).unwrap();
        image::load_from_memory(&bytes).unwrap()
    }

    #[test]
    fn a_2x2_bitmapinfoheader_dib_converts_bottom_up_with_zero_alpha_as_opaque() {
        let mut dib = make_dib_header(40, 2, 2, 32, 0);
        dib.extend_from_slice(&[255, 0, 0, 0, 255, 255, 255, 0]);
        dib.extend_from_slice(&[0, 0, 255, 0, 0, 255, 0, 0]);

        let png = dib_to_png(&dib).expect("32bpp DIB should convert");
        let (w, h, rgba) = decode_png_rgba(&png);
        assert_eq!((w, h), (2, 2));
        assert_eq!(&rgba[0..4], &[255, 0, 0, 255]);
        assert_eq!(&rgba[4..8], &[0, 255, 0, 255]);
        assert_eq!(&rgba[8..12], &[0, 0, 255, 255]);
        assert_eq!(&rgba[12..16], &[255, 255, 255, 255]);
    }

    #[test]
    fn a_2x2_bitmapv5header_dib_reads_its_bitfields_and_keeps_real_alpha() {
        let mut v5 = make_dib_header(124, 2, -2, 32, 3);
        v5[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        v5[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        v5[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        v5[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes());
        v5.extend_from_slice(&0x80C8_0A14u32.to_le_bytes());
        v5.extend_from_slice(&0xFF00_00FFu32.to_le_bytes());
        v5.extend_from_slice(&0xFF00_FF00u32.to_le_bytes());
        v5.extend_from_slice(&0x40FF_0000u32.to_le_bytes());

        let png = dib_to_png(&v5).expect("BITMAPV5HEADER DIB should convert");
        let (w, h, rgba) = decode_png_rgba(&png);
        assert_eq!((w, h), (2, 2));
        assert_eq!(&rgba[0..4], &[200, 10, 20, 128]);
        assert_eq!(&rgba[4..8], &[0, 0, 255, 255]);
        assert_eq!(&rgba[8..12], &[0, 255, 0, 255]);
        assert_eq!(&rgba[12..16], &[255, 0, 0, 64]);
    }

    #[test]
    fn a_bitfields_infoheader_skips_its_trailing_masks() {
        let mut dib = make_dib_header(40, 1, 1, 32, 3);
        dib.extend_from_slice(&0x00FF_0000u32.to_le_bytes());
        dib.extend_from_slice(&0x0000_FF00u32.to_le_bytes());
        dib.extend_from_slice(&0x0000_00FFu32.to_le_bytes());
        dib.extend_from_slice(&0x0011_2233u32.to_le_bytes());
        let (_, _, rgba) = decode_png_rgba(&dib_to_png(&dib).unwrap());
        assert_eq!(&rgba[0..4], &[0x11, 0x22, 0x33, 255]);
    }

    #[test]
    fn a_24bpp_bmp_with_row_padding_converts() {
        let mut dib = make_dib_header(40, 1, 2, 24, 0);
        dib.extend_from_slice(&[0, 200, 10, 0]);
        dib.extend_from_slice(&[5, 20, 240, 0]);
        let mut bmp = Vec::new();
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&((14 + dib.len()) as u32).to_le_bytes());
        bmp.extend_from_slice(&[0u8; 4]);
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&dib);

        let (w, h, rgba) = decode_png_rgba(&encoded_image_to_png(&bmp).unwrap());
        assert_eq!((w, h), (1, 2));
        assert_eq!(&rgba[0..4], &[240, 20, 5, 255]);
        assert_eq!(&rgba[4..8], &[10, 200, 0, 255]);
    }

    #[test]
    fn truncated_or_unsupported_dibs_are_errors() {
        assert!(dib_to_png(&[0u8; 10]).is_err());
        let mut dib = make_dib_header(40, 4, 4, 32, 0);
        dib.extend_from_slice(&[0u8; 8]);
        assert!(dib_to_png(&dib).is_err());
        assert!(dib_to_png(&make_dib_header(40, 1, 1, 32, 1)).is_err());
    }

    #[test]
    fn an_oversized_png_is_redrawn_to_2000_px_keeping_its_aspect() {
        let img: RgbaImage = ImageBuffer::from_fn(2400, 1200, |x, y| Rgba([(x % 256) as u8, (y % 256) as u8, 90, 255]));
        let prepared = prepare_image_attachment(&png_of(img)).unwrap();
        assert_eq!((prepared.width, prepared.height), (2000, 1000));
        assert_eq!(prepared.media_type, "image/png");
        assert_eq!(decoded(&prepared).dimensions(), (2000, 1000));
        let preview = image::load_from_memory(&prepared.preview_png).unwrap();
        assert_eq!(preview.dimensions(), (512, 256));
    }

    #[test]
    fn a_small_supported_image_passes_through_byte_for_byte() {
        let png = png_of(ImageBuffer::from_pixel(30, 20, Rgba([1, 2, 3, 255])));
        let prepared = prepare_image_attachment(&png).unwrap();
        assert_eq!(prepared.media_type, "image/png");
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(&prepared.base64_data).unwrap(), png);
        assert_eq!((prepared.width, prepared.height), (30, 20));
    }

    #[test]
    fn a_bmp_is_redrawn_as_png_at_full_size() {
        let mut bmp_bytes = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(ImageBuffer::from_pixel(8, 6, Rgba([9, 8, 7, 255])))
            .write_to(&mut bmp_bytes, ImageFormat::Bmp)
            .unwrap();
        let prepared = prepare_image_attachment(bmp_bytes.get_ref()).unwrap();
        assert_eq!(prepared.media_type, "image/png");
        assert_eq!((prepared.width, prepared.height), (8, 6));
    }

    #[test]
    fn a_png_still_too_big_after_redrawing_falls_back_to_jpeg() {
        let noise: RgbaImage = ImageBuffer::from_fn(64, 64, |x, y| {
            let v = x.wrapping_mul(2_654_435_761).wrapping_add(y.wrapping_mul(40_503)) as u8;
            Rgba([v, v.wrapping_mul(7), v.wrapping_mul(13), 255])
        });
        let png = png_of(noise);
        let prepared = prepare_image_with_limits(&png, 2000, 1024).unwrap();
        assert_eq!(prepared.media_type, "image/jpeg");
        assert_eq!(decoded(&prepared).dimensions(), (64, 64));
    }

    #[test]
    fn something_that_is_not_an_image_is_refused() {
        assert_eq!(prepare_image_attachment(b"hello world").unwrap_err(), "This image could not be read");
        assert!(prepare_image_attachment(b"\x89PNG\r\n\x1a\nbroken").is_err());
        assert_eq!(detect_image_media_type(b"RIFF\x10\x00\x00\x00WEBP"), Some("image/webp"));
        assert_eq!(detect_image_media_type(b"GIF89a\x01\x00"), Some("image/gif"));
    }

    #[test]
    fn a_paste_takes_text_over_an_image_and_turns_an_image_into_png() {
        use gpui_kit::{ClipboardEntry, ClipboardItem, ClipboardString, Image as GpuiImage, ImageFormat as GpuiFormat};
        assert_eq!(paste_from_item(None), ClipboardPaste::Empty);
        assert_eq!(paste_from_item(Some(&ClipboardItem::new_string("hello".into()))), ClipboardPaste::Text("hello".into()));
        assert_eq!(paste_from_item(Some(&ClipboardItem::new_string(String::new()))), ClipboardPaste::Empty);

        let png = png_of(ImageBuffer::from_pixel(3, 2, Rgba([4, 5, 6, 255])));
        let mut bmp = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(ImageBuffer::from_pixel(3, 2, Rgba([4, 5, 6, 255]))).write_to(&mut bmp, ImageFormat::Bmp).unwrap();
        let image = |format, bytes: Vec<u8>| ClipboardEntry::Image(GpuiImage::from_bytes(format, bytes));
        let both = ClipboardItem { entries: vec![image(GpuiFormat::Png, png.clone()), ClipboardEntry::String(ClipboardString::new("caption".into()))] };
        assert_eq!(paste_from_item(Some(&both)), ClipboardPaste::Text("caption".into()));
        let only_png = ClipboardItem { entries: vec![image(GpuiFormat::Png, png.clone())] };
        assert_eq!(paste_from_item(Some(&only_png)), ClipboardPaste::ImagePng(png));
        let only_bmp = ClipboardItem { entries: vec![image(GpuiFormat::Bmp, bmp.into_inner())] };
        let ClipboardPaste::ImagePng(converted) = paste_from_item(Some(&only_bmp)) else { panic!("a bitmap is pasted as PNG") };
        assert_eq!(decode_png_rgba(&converted).0, 3);
    }
}
