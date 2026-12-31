// src/client/cursor.rs
// The pointer over a remote window: the user's own wherever the server names a shape that exists
// here, so that it is the size and the theme they chose, and otherwise the server's picture of it
// at that same size.
use winit::window::CursorIcon;

/// The local pointer for an X cursor name. None for the names that are not a common shape, and for
/// those Windows has no pointer for, which it would show as a plain arrow.
pub fn icon(name: &str) -> Option<CursorIcon> {
    let name = name.to_ascii_lowercase();
    // toolkits use either the css names, which winit knows, or those of the X cursor font and of Qt
    let css = match name.as_str() {
        "left_ptr" | "arrow" | "top_left_arrow" => "default",
        "xterm" | "ibeam" => "text",
        "hand" | "hand1" | "hand2" | "pointing_hand" => "pointer",
        "watch" => "wait",
        "left_ptr_watch" | "half-busy" => "progress",
        "cross" | "tcross" | "cross_reverse" => "crosshair",
        "fleur" | "size_all" => "move",
        "question_arrow" | "whats_this" => "help",
        "crossed_circle" | "forbidden" => "not-allowed",
        "sb_h_double_arrow" | "h_double_arrow" | "size_hor" | "split_h" | "left_side" | "right_side" => "ew-resize",
        "sb_v_double_arrow" | "v_double_arrow" | "size_ver" | "split_v" | "top_side" | "bottom_side" => "ns-resize",
        "size_fdiag" | "top_left_corner" | "bottom_right_corner" => "nwse-resize",
        "size_bdiag" | "top_right_corner" | "bottom_left_corner" => "nesw-resize",
        "alias" | "copy" | "cell" | "context-menu" | "zoom-in" | "zoom-out" => return None,
        name => name,
    };
    css.parse().ok()
}

/// How much to enlarge a `w`x`h` picture of a pointer: as much as the windows, and as the user has
/// enlarged their own pointer, whose size at 100% is `pointer` (32 by default). A picture that is
/// larger than that already is brought down to it.
pub fn image_scale(w: u32, h: u32, scale: f64, pointer: u32) -> f64 {
    scale * pointer as f64 / w.max(h).max(32) as f64
}

/// The "pointer size" of the accessibility settings. Read every time, since it can change.
#[cfg(windows)]
pub fn pointer_size() -> Option<u32> {
    use windows::core::w;
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    let mut size = 0u32;
    let mut len = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, w!("Control Panel\\Cursors"), w!("CursorBaseSize"), RRF_RT_REG_DWORD,
            None, Some(&mut size as *mut u32 as *mut _), Some(&mut len))
    };
    // not there on a system where it was never changed
    Some(if status.is_ok() && size > 0 { size } else { 32 })
}

#[cfg(not(windows))]
pub fn pointer_size() -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_shapes_are_the_local_ones() {
        for (name, expected) in [
            ("left_ptr", CursorIcon::Default), ("xterm", CursorIcon::Text), ("text", CursorIcon::Text),
            ("hand2", CursorIcon::Pointer), ("col-resize", CursorIcon::ColResize), ("SIZE_FDIAG", CursorIcon::NwseResize),
        ] {
            assert_eq!(icon(name), Some(expected), "{name}");
        }
        for name in ["", "my-brush", "zoom-in"] {
            assert_eq!(icon(name), None, "{name}");
        }
    }

    #[test]
    fn a_picture_follows_the_size_of_the_pointer() {
        assert_eq!(image_scale(24, 24, 1.0, 32), 1.0);
        assert_eq!(image_scale(24, 24, 1.5, 64), 3.0);
        // one drawn too large ends up as large as the pointer: 64 at 150%
        assert_eq!(image_scale(96, 96, 1.5, 64) * 96.0, 96.0);
    }
}
