pub mod ask;
pub mod auth_dialog;
pub mod audio;
pub mod client;
pub mod clipboard;
pub mod connect_dialog;
pub mod cursor;
pub mod dock;
pub mod draw_decoder;
pub mod field;
// what the dialogs draw their text with: the native font on Windows, a built-in bitmap one elsewhere.
#[cfg(not(windows))]
pub mod font;
#[cfg(windows)]
#[path = "gdi.rs"]
pub mod font;
pub mod keymap;
pub mod link;
pub mod mmap;
pub mod paint;
pub mod pinentry;
pub mod place;
pub mod remote_logging;
pub mod scaling;
pub mod signals;
#[cfg(windows)]
pub mod mediafoundation;
#[cfg(windows)]
pub mod windows_audio;
#[cfg(windows)]
pub mod tray;
pub mod window;
#[cfg(target_os = "linux")]
pub mod x11_hints;
