// src/client/gdi.rs
// The Windows implementation of the `font` module (see mod.rs; font.rs is every other platform's):
// the text of the hand-drawn dialogs in Segoe UI, the font Windows' own dialogs use, rasterized by
// GDI at the exact size the display's scale factor asks for. The interface is the same as font.rs'.
//
// GDI cannot draw into softbuffer's framebuffer, so each string is drawn white on black into a
// bitmap of its own, whose pixels are then the glyphs' coverage - one value per colour channel,
// which is what lets ClearType through - and get blended into the framebuffer in the wanted colour.

use std::ffi::c_void;
use std::ptr::null_mut;

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, SIZE};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, GdiFlush,
    GetTextExtentPoint32W, SelectObject, SetBkMode, SetTextColor, TextOutW, BITMAPINFO,
    BITMAPINFOHEADER, DEFAULT_CHARSET, DEFAULT_QUALITY, DIB_RGB_COLORS, FW_NORMAL, HDC, HFONT,
    TRANSPARENT,
};

// 9 points, the size of the standard Windows dialog font, in the pixels of a 100% display.
const EM: f64 = 12.0;
// room around the string in its bitmap, since glyphs (and ClearType's filter) may reach slightly
// outside of the width GDI reports.
const OVERHANG: i32 = 4;

pub struct Font {
    dc: HDC,
    font: HFONT,
}

impl Font {
    // `scale` is the number of physical pixels per logical one.
    pub fn new(scale: f64) -> Self {
        // a negative height selects by em size rather than by line height. `DEFAULT_QUALITY` is
        // the user's own font smoothing setting.
        let em = -(EM * scale).round() as i32;
        unsafe {
            let dc = CreateCompatibleDC(None);
            let font = CreateFontW(
                em, 0, 0, 0, FW_NORMAL.0 as i32, 0, 0, 0, DEFAULT_CHARSET.0 as u32, 0, 0,
                DEFAULT_QUALITY.0 as u32, 0, w!("Segoe UI"),
            );
            SelectObject(dc, font);
            SetTextColor(dc, COLORREF(0x00FF_FFFF));
            SetBkMode(dc, TRANSPARENT);
            Font { dc, font }
        }
    }

    fn extent(&self, text: &str) -> SIZE {
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let mut size = SIZE::default();
        unsafe {
            let _ = GetTextExtentPoint32W(self.dc, &utf16, &mut size);
        }
        size
    }

    // the height of a line of text, in pixels.
    pub fn height(&self) -> i32 {
        self.extent("X").cy
    }

    // the width of `text`, in pixels.
    pub fn width(&self, text: &str) -> i32 {
        self.extent(text).cx
    }

    // Draw `text` into `fb` (a `fb_width`-wide 0x00RRGGBB framebuffer) at top-left (x, y), in
    // `color`. Pixels outside the framebuffer are clipped.
    pub fn draw(&self, fb: &mut [u32], fb_width: usize, x: i32, y: i32, text: &str, color: u32) {
        if text.is_empty() || fb_width == 0 {
            return;
        }
        let fb_height = (fb.len() / fb_width) as i32;
        let size = self.extent(text);
        let (w, h) = (size.cx + 2 * OVERHANG, size.cy);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let mut bits: *mut c_void = null_mut();
        unsafe {
            // zero-initialized, i.e. black:
            let Ok(bitmap) = CreateDIBSection(self.dc, &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
                return;
            };
            let previous = SelectObject(self.dc, bitmap);
            let _ = TextOutW(self.dc, OVERHANG, 0, &utf16);
            // GDI batches its drawing: it has to be done before the pixels are read.
            let _ = GdiFlush();
            let coverage = std::slice::from_raw_parts(bits as *const u32, (w * h) as usize);
            for (i, &c) in coverage.iter().enumerate() {
                let px = x - OVERHANG + i as i32 % w;
                let py = y + i as i32 / w;
                if c != 0 && px >= 0 && px < fb_width as i32 && py >= 0 && py < fb_height {
                    let pixel = &mut fb[py as usize * fb_width + px as usize];
                    *pixel = blend(*pixel, color, c);
                }
            }
            SelectObject(self.dc, previous);
            let _ = DeleteObject(bitmap);
        }
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        unsafe {
            // the DC goes first: a font cannot be deleted while it is selected into one.
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.font);
        }
    }
}

// Mix `fg` into `bg` (all 0x00RRGGBB), by the amount `coverage` gives for each channel.
fn blend(bg: u32, fg: u32, coverage: u32) -> u32 {
    [16, 8, 0].iter().fold(0, |pixel, shift| {
        let channel = |value: u32| (value >> shift) & 0xFF;
        let c = channel(coverage);
        pixel | ((channel(fg) * c + channel(bg) * (255 - c) + 127) / 255) << shift
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blends_each_channel_by_its_own_coverage() {
        assert_eq!(blend(0x0020_2020, 0x00E0_E0E0, 0), 0x0020_2020);
        assert_eq!(blend(0x0020_2020, 0x00E0_E0E0, 0x00FF_FFFF), 0x00E0_E0E0);
        assert_eq!(blend(0x0000_0000, 0x00FF_FFFF, 0x00FF_8000), 0x00FF_8000);
    }

    #[test]
    fn text_follows_the_display_scale() {
        let (normal, scaled) = (Font::new(1.0), Font::new(1.5));
        let ratio = scaled.width("Protocol") as f64 / normal.width("Protocol") as f64;
        assert!((1.35..1.65).contains(&ratio), "150% text is {ratio} times as wide");
        assert!(scaled.height() > normal.height());
    }

    #[test]
    fn draws_the_text_and_clips_it() {
        let font = Font::new(1.0);
        let (w, h) = (40usize, 20usize);
        let mut fb = vec![0u32; w * h];
        font.draw(&mut fb, w, 2, 2, "", 0x00FF_FFFF);
        assert!(fb.iter().all(|p| *p == 0));
        font.draw(&mut fb, w, 2, 2, "X", 0x00FF_FFFF);
        assert!(fb.iter().any(|p| *p != 0));
        // hanging off every edge must not wrap around or panic:
        font.draw(&mut fb, w, -10, -5, "a string wider than this", 0x00FF_FFFF);
        font.draw(&mut fb, w, 30, 15, "a string wider than this", 0x00FF_FFFF);
    }
}
