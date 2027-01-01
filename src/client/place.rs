// src/client/place.rs
// Where a window goes, so that all of it can be seen. The application places it on the server's
// screen, where it has no title bar and nothing like our taskbar takes up any room, and may also
// have done so for another screen than this one.
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::monitor::MonitorHandle;
use winit::window::Window;

use super::scaling;
use super::window::XpraWindow;

// left, top, width and height
pub type Area = (i32, i32, u32, u32);

impl XpraWindow {
    /// Puts the client area there, or as close to it as it can be seen from. Returns where that is,
    /// which the server has to be told if it is somewhere else. All in server pixels.
    pub fn put(&self, wanted: Area) -> Area {
        self.apply(wanted, true)
    }

    /// The same for a window that is there already. Unless the application moves it, one that the
    /// user left partly off the screen stays where it is.
    pub fn change(&self, wanted: Area) -> Area {
        let now = self.get_geometry();
        let physical = self.to_physical(now);
        let moves = (wanted.0, wanted.1) != (now.0, now.1);
        self.apply(wanted, moves || self.fit(physical) == physical)
    }

    fn apply(&self, wanted: Area, movable: bool) -> Area {
        let physical = self.to_physical(wanted);
        let mut fitted = self.fit(physical);
        if !movable {
            (fitted.0, fitted.1) = (physical.0, physical.1);
        }
        let (x, y, w, h) = fitted;
        let here = self.window.inner_position().is_ok_and(|now| now == PhysicalPosition::new(x, y));
        if let Some(outer) = self.to_outer_position(x, y).filter(|_| !here) {
            self.window.set_outer_position(outer);
        }
        let _ = self.window.request_inner_size(PhysicalSize::new(w, h));
        if fitted == physical {
            return wanted;
        }
        let s = self.scale();
        (scaling::to_server(x, s), scaling::to_server(y, s), scaling::to_server_size(w, s), scaling::to_server_size(h, s))
    }

    fn to_physical(&self, (x, y, w, h): Area) -> Area {
        let s = self.scale();
        (scaling::to_local(x, s), scaling::to_local(y, s), scaling::to_local_size(w, s), scaling::to_local_size(h, s))
    }

    fn fit(&self, wanted: Area) -> Area {
        let window = &self.window;
        // a menu goes where the application wants it, and the system places the others
        if self.override_redirect || window.is_maximized() || window.fullscreen().is_some()
            || window.is_minimized() == Some(true) {
            return wanted;
        }
        // none on Wayland, where the compositor places every window
        let (Ok(outer), Ok(inner)) = (window.outer_position(), window.inner_position()) else {
            return wanted;
        };
        let Some(monitor) = monitor_of(window, wanted) else {
            return wanted;
        };
        let (whole, client) = (window.outer_size(), window.inner_size());
        let frame = (inner.x - outer.x, inner.y - outer.y,
                     whole.width.saturating_sub(client.width), whole.height.saturating_sub(client.height));
        let (w, h) = self.minimum.unwrap_or((1, 1));
        let minimum = (scaling::to_local_size(w, self.scale()), scaling::to_local_size(h, self.scale()));
        fit(wanted, frame, minimum, work_area(&monitor).unwrap_or_else(|| bounds(&monitor)))
    }
}

// The monitor that has the most of it, or else the one the window is on.
fn monitor_of(window: &Window, wanted: Area) -> Option<MonitorHandle> {
    window.available_monitors()
        .map(|monitor| (overlap(wanted, bounds(&monitor)), monitor))
        .filter(|(shared, _)| *shared > 0)
        .max_by_key(|(shared, _)| *shared)
        .map(|(_, monitor)| monitor)
        .or_else(|| window.current_monitor())
        .or_else(|| window.primary_monitor())
}

fn bounds(monitor: &MonitorHandle) -> Area {
    let (at, size) = (monitor.position(), monitor.size());
    (at.x, at.y, size.width, size.height)
}

/// The part of a monitor that the taskbar leaves free.
#[cfg(windows)]
fn work_area(monitor: &MonitorHandle) -> Option<Area> {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
    use winit::platform::windows::MonitorHandleExtWindows;

    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: it only writes to `info`, and fails for a monitor that is gone
    let known = unsafe { GetMonitorInfoW(HMONITOR(monitor.hmonitor() as _), &mut info) }.as_bool();
    let free = info.rcWork;
    known.then(|| (free.left, free.top, (free.right - free.left) as u32, (free.bottom - free.top) as u32))
}

// winit does not say
#[cfg(not(windows))]
fn work_area(_: &MonitorHandle) -> Option<Area> {
    None
}

fn overlap(a: Area, b: Area) -> u64 {
    let axis = |a: i32, along: u32, b: i32, blong: u32| {
        ((a as i64 + along as i64).min(b as i64 + blong as i64) - a.max(b) as i64).max(0) as u64
    };
    axis(a.0, a.2, b.0, b.2) * axis(a.1, a.3, b.1, b.3)
}

// The place closest to `wanted` that leaves the window and its frame inside `free`. `frame` is how far
// the client area is from the corner of the frame, and how much larger the frame is. What is too
// large shrinks, though never below `minimum`, and then it is the title bar that stays in view.
fn fit(wanted: Area, frame: Area, minimum: (u32, u32), free: Area) -> Area {
    let axis = |at: i32, size: u32, before: i32, extra: u32, minimum: u32, start: i32, room: u32| {
        let size = size.min(room.saturating_sub(extra).max(minimum));
        let last = start + (room as i32 - (size + extra) as i32).max(0);
        ((at - before).clamp(start, last) + before, size)
    };
    let (x, w) = axis(wanted.0, wanted.2, frame.0, frame.2, minimum.0, free.0, free.2);
    let (y, h) = axis(wanted.1, wanted.3, frame.1, frame.3, minimum.1, free.1, free.3);
    (x, y, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    // a notebook at 150%, with its taskbar, and the frame that Windows puts around a window there
    const FREE: Area = (0, 0, 1920, 1128);
    const FRAME: Area = (11, 45, 22, 56);
    const ANY: (u32, u32) = (1, 1);

    fn fitted(wanted: Area) -> Area {
        fit(wanted, FRAME, ANY, FREE)
    }

    #[test]
    fn a_window_that_fits_is_left_alone() {
        assert_eq!(fitted((300, 200, 800, 600)), (300, 200, 800, 600));
        assert_eq!(fitted((11, 45, 1898, 1072)), (11, 45, 1898, 1072));
    }

    // the application puts the client area in the corner, which leaves the title bar above the screen
    #[test]
    fn the_title_bar_is_brought_back_down() {
        assert_eq!(fitted((0, 0, 800, 800)), (11, 45, 800, 800));
    }

    #[test]
    fn a_window_behind_the_taskbar_is_pulled_up() {
        assert_eq!(fitted((1500, 900, 800, 600)), (1920 - 11 - 800, 1128 - 11 - 600, 800, 600));
    }

    // the java Notepad
    #[test]
    fn a_window_larger_than_the_screen_shrinks_to_what_is_free() {
        assert_eq!(fitted((0, 0, 1000, 1200)), (11, 45, 1000, 1072));
        assert_eq!(fitted((-500, -400, 2560, 1600)), (11, 45, 1898, 1072));
    }

    #[test]
    fn one_that_cannot_shrink_keeps_its_title_bar_in_view() {
        assert_eq!(fit((0, 300, 1000, 1200), FRAME, (1000, 1200), FREE), (11, 45, 1000, 1200));
        // the minimum does not enlarge it
        assert_eq!(fit((50, 50, 400, 300), FRAME, (1000, 1200), FREE), (50, 50, 400, 300));
    }

    // a second monitor does not start at (0,0), and may start at a negative coordinate
    #[test]
    fn the_monitors_own_origin_is_what_bounds_it() {
        assert_eq!(fit((-1930, -230, 800, 600), FRAME, ANY, (-1920, -200, 1920, 1200)), (-1909, -155, 800, 600));
    }

    #[test]
    fn the_monitor_is_the_one_with_most_of_the_window() {
        let window = (1800, 100, 800, 600);
        assert_eq!(overlap(window, (0, 0, 1920, 1200)), 120 * 600);
        assert_eq!(overlap(window, (1920, 0, 1920, 1080)), 680 * 600);
        assert_eq!(overlap(window, (-1920, 0, 1920, 1080)), 0);
    }
}
