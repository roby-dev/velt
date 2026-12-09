//! Zero-dependency native clipboard access (Win32 CF_UNICODETEXT/CF_DIB on Windows, pbcopy/pbpaste on macOS).

/// Downscaled clipboard image, as `0x00RRGGBB` pixels in top-down rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub pixels: Vec<u32>,
}

/// Returns true when the clipboard offers an image and no text.
pub fn has_only_image() -> bool {
    #[cfg(target_os = "windows")]
    unsafe {
        win32::IsClipboardFormatAvailable(win32::CF_DIB) != 0
            && win32::IsClipboardFormatAvailable(win32::CF_UNICODETEXT) == 0
    }
    #[cfg(target_os = "macos")]
    {
        // osascript is slow to start, so ask it only when there is no text to paste
        paste_text().is_none_or(|text| text.is_empty())
            && run_stdout("osascript", &["-e", "clipboard info"])
                .is_some_and(|info| info.contains("PNGf") || info.contains("TIFF"))
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        run_stdout("wl-paste", &["--list-types"])
            .or_else(|| {
                run_stdout("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"])
            })
            .is_some_and(|types| {
                types.contains("image/")
                    && !types.contains("text/plain")
                    && !types.contains("STRING")
            })
    }
}

/// Reads the clipboard image reduced to fit `max_w` x `max_h`. Only Windows exposes raw
/// pixels without an image decoder, so other platforms return `None`.
pub fn image_thumbnail(max_w: u32, max_h: u32) -> Option<Thumbnail> {
    #[cfg(target_os = "windows")]
    {
        win32_image_thumbnail(max_w, max_h)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (max_w, max_h);
        None
    }
}

/// Decodes an uncompressed 24/32-bpp DIB straight into a box-filtered thumbnail, without
/// materializing the full-size image.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn thumbnail_from_dib(data: &[u8], max_w: u32, max_h: u32) -> Option<Thumbnail> {
    const BI_RGB: u32 = 0;
    const BI_BITFIELDS: u32 = 3;
    const INFO_HEADER_LEN: usize = 40;

    let u32_at = |at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(data.get(at..at.checked_add(4)?)?.try_into().ok()?))
    };
    let header_len = u32_at(0)? as usize;
    let raw_width = u32_at(4)? as i32;
    let raw_height = u32_at(8)? as i32;
    let bpp = u32_at(12)? >> 16;
    let compression = u32_at(16)?;
    let palette_len = u32_at(32)? as usize;
    if header_len < INFO_HEADER_LEN || raw_width <= 0 || raw_height == 0 || max_w == 0 || max_h == 0
    {
        return None;
    }
    let masks_len = match (compression, bpp) {
        (BI_RGB, 24 | 32) => 0,
        (BI_BITFIELDS, 32) => {
            if (u32_at(40)?, u32_at(44)?, u32_at(48)?) != (0x00FF_0000, 0x0000_FF00, 0x0000_00FF) {
                return None;
            }
            // Larger headers (V4/V5) already contain the masks
            if header_len == INFO_HEADER_LEN { 12 } else { 0 }
        }
        _ => return None,
    };

    let (src_w, src_h) = (raw_width as usize, raw_height.unsigned_abs() as usize);
    let bytes_pp = (bpp / 8) as usize;
    let stride = src_w.checked_mul(bytes_pp)?.checked_add(3)? & !3;
    let offset = header_len
        .checked_add(masks_len)?
        .checked_add(palette_len.checked_mul(4)?)?;
    let body = data.get(offset..offset.checked_add(stride.checked_mul(src_h)?)?)?;

    let ratio = (max_w as f64 / src_w as f64)
        .min(max_h as f64 / src_h as f64)
        .min(1.0);
    let dst_w = ((src_w as f64 * ratio).round() as usize).max(1);
    let dst_h = ((src_h as f64 * ratio).round() as usize).max(1);

    let mut pixels = Vec::with_capacity(dst_w * dst_h);
    for dy in 0..dst_h {
        let (y0, y1) = (dy * src_h / dst_h, (dy + 1) * src_h / dst_h);
        for dx in 0..dst_w {
            let (x0, x1) = (dx * src_w / dst_w, (dx + 1) * src_w / dst_w);
            let mut sum = [0u64; 3];
            for y in y0..y1 {
                let row = if raw_height < 0 { y } else { src_h - 1 - y };
                let line = &body[row * stride + x0 * bytes_pp..row * stride + x1 * bytes_pp];
                for bgr in line.chunks_exact(bytes_pp) {
                    for (acc, &channel) in sum.iter_mut().zip(bgr) {
                        *acc += channel as u64;
                    }
                }
            }
            let count = ((y1 - y0) * (x1 - x0)) as u64;
            let [b, g, r] = sum.map(|total| (total / count) as u32);
            pixels.push((r << 16) | (g << 8) | b);
        }
    }
    Some(Thumbnail {
        width: dst_w as u32,
        height: dst_h as u32,
        source_width: src_w as u32,
        source_height: src_h as u32,
        pixels,
    })
}

/// Copies UTF-8 text to the OS clipboard.
pub fn copy_text(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    #[cfg(target_os = "windows")]
    {
        win32_set_clipboard(text)
    }
    #[cfg(target_os = "macos")]
    {
        run_pipe_in("pbcopy", &[], text)
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        run_pipe_in("wl-copy", &[], text)
            || run_pipe_in("xclip", &["-selection", "clipboard"], text)
    }
}

/// Reads UTF-8 text from the OS clipboard.
pub fn paste_text() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        win32_get_clipboard()
    }
    #[cfg(target_os = "macos")]
    {
        run_stdout("pbpaste", &[])
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        run_stdout("wl-paste", &["--no-newline"])
            .or_else(|| run_stdout("xclip", &["-selection", "clipboard", "-o"]))
    }
}

#[cfg(not(target_os = "windows"))]
fn run_pipe_in(cmd: &str, args: &[&str], input: &str) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let Ok(mut child) = Command::new(cmd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

#[cfg(not(target_os = "windows"))]
fn run_stdout(cmd: &str, args: &[&str]) -> Option<String> {
    use std::process::Command;
    let out = Command::new(cmd).args(args).output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        None
    }
}

#[cfg(target_os = "windows")]
mod win32 {
    use std::ffi::c_void;

    pub const CF_DIB: u32 = 8;
    pub const CF_UNICODETEXT: u32 = 13;
    pub const GMEM_MOVEABLE: u32 = 0x0002;

    #[link(name = "user32")]
    extern "system" {
        pub fn OpenClipboard(hwnd: *mut c_void) -> i32;
        pub fn CloseClipboard() -> i32;
        pub fn IsClipboardFormatAvailable(format: u32) -> i32;
        pub fn EmptyClipboard() -> i32;
        pub fn GetClipboardData(format: u32) -> *mut c_void;
        pub fn SetClipboardData(format: u32, hmem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "kernel32")]
    extern "system" {
        pub fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
        pub fn GlobalLock(hmem: *mut c_void) -> *mut c_void;
        pub fn GlobalSize(hmem: *mut c_void) -> usize;
        pub fn GlobalUnlock(hmem: *mut c_void) -> i32;
        pub fn GlobalFree(hmem: *mut c_void) -> *mut c_void;
    }
}

#[cfg(target_os = "windows")]
fn win32_set_clipboard(text: &str) -> bool {
    use std::ptr;
    let clean: String = text.chars().filter(|&c| c != '\0').collect();
    let utf16: Vec<u16> = clean.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = utf16.len() * std::mem::size_of::<u16>();

    unsafe {
        if win32::OpenClipboard(ptr::null_mut()) == 0 {
            return false;
        }
        win32::EmptyClipboard();
        let hmem = win32::GlobalAlloc(win32::GMEM_MOVEABLE, byte_len);
        if hmem.is_null() {
            win32::CloseClipboard();
            return false;
        }
        let dst = win32::GlobalLock(hmem) as *mut u16;
        if dst.is_null() {
            win32::GlobalFree(hmem);
            win32::CloseClipboard();
            return false;
        }
        ptr::copy_nonoverlapping(utf16.as_ptr(), dst, utf16.len());
        win32::GlobalUnlock(hmem);
        let res = win32::SetClipboardData(win32::CF_UNICODETEXT, hmem);
        if res.is_null() {
            win32::GlobalFree(hmem);
            win32::CloseClipboard();
            return false;
        }
        win32::CloseClipboard();
        true
    }
}

#[cfg(target_os = "windows")]
fn win32_get_clipboard() -> Option<String> {
    use std::ptr;
    unsafe {
        if win32::OpenClipboard(ptr::null_mut()) == 0 {
            return None;
        }
        let hmem = win32::GetClipboardData(win32::CF_UNICODETEXT);
        if hmem.is_null() {
            win32::CloseClipboard();
            return None;
        }
        let src = win32::GlobalLock(hmem) as *const u16;
        if src.is_null() {
            win32::CloseClipboard();
            return None;
        }
        let max_units = win32::GlobalSize(hmem) / std::mem::size_of::<u16>();
        let mut len = 0usize;
        while len < max_units && *src.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(src, len);
        let text = String::from_utf16_lossy(slice);
        win32::GlobalUnlock(hmem);
        win32::CloseClipboard();
        Some(text)
    }
}

#[cfg(target_os = "windows")]
fn win32_image_thumbnail(max_w: u32, max_h: u32) -> Option<Thumbnail> {
    unsafe {
        if win32::OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let mut thumbnail = None;
        let hmem = win32::GetClipboardData(win32::CF_DIB);
        if !hmem.is_null() {
            let src = win32::GlobalLock(hmem) as *const u8;
            if !src.is_null() {
                let data = std::slice::from_raw_parts(src, win32::GlobalSize(hmem));
                thumbnail = thumbnail_from_dib(data, max_w, max_h);
                win32::GlobalUnlock(hmem);
            }
        }
        win32::CloseClipboard();
        thumbnail
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a `BITMAPINFOHEADER` DIB; `height` is negative for top-down rows.
    fn dib(width: i32, height: i32, bpp: u16, compression: u32, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&bpp.to_le_bytes());
        out.extend_from_slice(&compression.to_le_bytes());
        out.extend_from_slice(&[0u8; 20]);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn dib_24bpp_bottom_up_rows_are_padded_and_flipped() {
        // Bottom row first: blue, then the top row: red (each padded to 4 bytes)
        let data = dib(1, 2, 24, 0, &[255, 0, 0, 0, 0, 0, 255, 0]);
        let thumb = thumbnail_from_dib(&data, 10, 10).unwrap();
        assert_eq!((thumb.width, thumb.height), (1, 2));
        assert_eq!(thumb.pixels, vec![0xFF0000, 0x0000FF]);
    }

    #[test]
    fn dib_32bpp_bitfields_top_down_skips_masks() {
        let mut body = Vec::new();
        for mask in [0x00FF0000u32, 0x0000FF00, 0x000000FF] {
            body.extend_from_slice(&mask.to_le_bytes());
        }
        body.extend_from_slice(&[1, 2, 3, 0, 4, 5, 6, 0]);
        let thumb = thumbnail_from_dib(&dib(2, -1, 32, 3, &body), 10, 10).unwrap();
        assert_eq!(thumb.pixels, vec![0x030201, 0x060504]);
    }

    #[test]
    fn thumbnail_keeps_aspect_ratio_averages_and_remembers_source_size() {
        // 4x2 image: left half black, right half white, reduced to 2x1
        let row = [0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 0, 255, 255, 255, 0];
        let data = dib(4, 2, 32, 0, &[row, row].concat());
        let thumb = thumbnail_from_dib(&data, 2, 2).unwrap();
        assert_eq!((thumb.width, thumb.height), (2, 1));
        assert_eq!((thumb.source_width, thumb.source_height), (4, 2));
        assert_eq!(thumb.pixels, vec![0x000000, 0xFFFFFF]);
    }

    #[test]
    fn malformed_or_unsupported_dibs_are_rejected() {
        assert!(thumbnail_from_dib(&[], 10, 10).is_none());
        assert!(thumbnail_from_dib(&dib(2, 2, 32, 0, &[0; 4]), 10, 10).is_none());
        assert!(thumbnail_from_dib(&dib(0, 2, 32, 0, &[0; 8]), 10, 10).is_none());
        assert!(thumbnail_from_dib(&dib(1, 1, 8, 0, &[0; 8]), 10, 10).is_none());
        assert!(thumbnail_from_dib(&dib(i32::MAX, i32::MIN, 32, 0, &[0; 8]), 10, 10).is_none());
    }
}
