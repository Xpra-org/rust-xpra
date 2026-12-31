// The two rectangle primitives the hand-drawn dialogs share (auth_dialog, connect_dialog), and
// `create_centred`, which puts them on screen, and the colours they have in common. There
// is no widget toolkit in this project - windows are server-rendered pixels - so the dialogs are
// blitted by hand into a softbuffer framebuffer, with `font` for the text and these for the
// boxes around it. Coordinates are in framebuffer pixels and everything is clipped to it, so a
// caller may hand over a rectangle that hangs off the edge.

#[cfg(windows)]
use winit::dpi::PhysicalSize;
use winit::dpi::PhysicalPosition;
use winit::error::OsError;
use winit::event_loop::ActiveEventLoop;
#[cfg(windows)]
use winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};
#[cfg(windows)]
use winit::window::Icon;
use winit::window::{Window, WindowAttributes, WindowButtons};

pub const BG: u32 = 0x0020_2020;
pub const FG: u32 = 0x00E0_E0E0;
pub const HINT: u32 = 0x0090_9090;

#[derive(Clone, Copy)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(&self, (px, py): (i32, i32)) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

// Create a dialog's window in the middle of the primary monitor. It is created hidden, since its
// real size (title bar included) is only known afterwards, and already on that monitor, since the
// size depends on its scale factor. Wayland has no primary monitor and places windows itself.
pub fn create_centred(event_loop: &ActiveEventLoop, attrs: WindowAttributes) -> Result<Window, OsError> {
    // the dialogs have a fixed size, so there is nothing to maximize.
    let attrs = attrs.with_enabled_buttons(WindowButtons::CLOSE | WindowButtons::MINIMIZE);
    let Some(monitor) = event_loop.primary_monitor() else {
        return event_loop.create_window(attrs);
    };
    // the icon build.rs embeds, at the sizes of the title bar and of the taskbar. Without the
    // resource the window just gets the generic one.
    #[cfg(windows)]
    let attrs = {
        let icon = |size: f64| {
            let size = (size * monitor.scale_factor()).round() as u32;
            Icon::from_resource(super::tray::ICON_RESOURCE_ID as u16, Some(PhysicalSize::new(size, size))).ok()
        };
        attrs.with_window_icon(icon(16.0)).with_taskbar_icon(icon(32.0))
    };
    let window = event_loop.create_window(attrs.with_visible(false).with_position(monitor.position()))?;
    let (origin, screen, size) = (monitor.position(), monitor.size(), window.outer_size());
    window.set_outer_position(PhysicalPosition::new(
        origin.x + (screen.width as i32 - size.width as i32) / 2,
        origin.y + (screen.height as i32 - size.height as i32) / 2,
    ));
    window.set_visible(true);
    Ok(window)
}

// Fill a rectangle in a `fbw`-wide 0x00RRGGBB framebuffer.
pub fn fill_rect(fb: &mut [u32], fbw: usize, x: i32, y: i32, w: i32, h: i32, color: u32) {
    if fbw == 0 {
        return;
    }
    let fbh = (fb.len() / fbw) as i32;
    for py in y.max(0)..(y + h).min(fbh) {
        let row = py as usize * fbw;
        for px in x.max(0)..(x + w).min(fbw as i32) {
            fb[row + px as usize] = color;
        }
    }
}

// Draw a 1px rectangle outline in a `fbw`-wide 0x00RRGGBB framebuffer.
pub fn outline(fb: &mut [u32], fbw: usize, x: i32, y: i32, w: i32, h: i32, color: u32) {
    if fbw == 0 || w <= 0 || h <= 0 {
        return;
    }
    let fbh = (fb.len() / fbw) as i32;
    let mut put = |px: i32, py: i32| {
        if px >= 0 && px < fbw as i32 && py >= 0 && py < fbh {
            fb[py as usize * fbw + px as usize] = color;
        }
    };
    for px in x..x + w {
        put(px, y);
        put(px, y + h - 1);
    }
    for py in y..y + h {
        put(x, py);
        put(x + w - 1, py);
    }
}
