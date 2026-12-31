// The connection dialog, shown when the client is started with no target on the command line. It
// collects everything `net::uri::parse_target` would otherwise get from argv - protocol, host, port
// and (for ssh) the username and display - plus an optional password to answer the server's
// authentication challenge with, and hands the lot back as a URI in exactly the form the command
// line accepts.
//
// Like AuthDialog, and for the same reason (there is no widget toolkit here - windows are
// server-rendered pixels), it is a plain winit window painted through softbuffer, with its text
// drawn by the `font` module and its boxes by `paint`. winit allows a single event loop per
// process, so this cannot be a throwaway dialog run *before* the client's own loop: main.rs runs it
// as the first state of the application handler and switches to the XpraClient once connected.

use std::num::NonZeroU32;
use std::rc::Rc;

use log::error;
use softbuffer::{Context, Surface};
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, KeyEvent, MouseButton};
use winit::event_loop::{ActiveEventLoop, OwnedDisplayHandle};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Window};

use super::field::{Field, Kind};
use super::font::Font;
use super::paint::{create_centred, fill_rect, outline, Rect, BG, FG, HINT};

// The transports `parse_target` accepts, each with the port to pre-fill when it is picked: xpra's
// default bind port for the tcp-based ones, and ssh's own well-known port.
const PROTOCOLS: [(&str, u16); 5] = [
    ("tcp", 10000),
    ("ssl", 10000),
    ("ws", 10000),
    ("wss", 10000),
    ("ssh", 22),
];

// What the user did with the dialog, reported back to the application handler in main.rs.
pub enum ConnectAction {
    None,                    // still editing: keep the dialog open
    Cancel,                  // Escape, the Cancel button, or the window closed: give up
    Connect(ConnectDetails), // Connect (or Enter) with a valid host and port
}

// Everything the dialog collects, in the forms the rest of the client already consumes: `uri` is
// what `parse_target` takes on the command line (and what names the session in the Windows tray),
// while the username and password are handed to XpraClient for its `hello` and for answering an
// authentication challenge without prompting a second time.
#[derive(Clone, Debug)]
pub struct ConnectDetails {
    pub uri: String,
    pub username: Option<String>,
    pub password: Option<String>,
}

// The status line under the fields.
enum Status {
    None,
    Error(String),
    // a connection attempt is in flight (it runs on a worker thread - see main.rs), which freezes
    // the fields: only cancelling is still possible.
    Connecting(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Focus {
    Protocol,
    Host,
    Port,
    Display, // ssh only: which of the user's sessions on that host to attach to
    Username,
    Password,
    Cancel,
    Connect,
}

// Tab order, which is also the top-to-bottom, left-to-right order things are drawn in.
const FOCUS_ORDER: [Focus; 8] = [
    Focus::Protocol,
    Focus::Host,
    Focus::Port,
    Focus::Display,
    Focus::Username,
    Focus::Password,
    Focus::Cancel,
    Focus::Connect,
];

impl Focus {
    // the editable text fields, as opposed to the drop-down and the two buttons: only these
    // take typed characters (and so only these treat Space as text rather than as "activate").
    fn text_field(self) -> bool {
        matches!(self, Focus::Host | Focus::Port | Focus::Display | Focus::Username | Focus::Password)
    }
}

// The rows of the text fields; row 0 is the protocol drop-down. The display shares the port's row.
const TEXT_ROWS: [(i32, Focus); 5] = [
    (1, Focus::Host),
    (2, Focus::Port),
    (2, Focus::Display),
    (3, Focus::Username),
    (4, Focus::Password),
];

// The dialog is laid out in the units of a 100% display and scaled to physical pixels through
// `px()`, since softbuffer hands us a physical-pixel framebuffer. Only the design *width* is fixed:
// widths and the button row are measured from the actual window size so the layout survives a
// window manager handing us something other than what we asked for. The row heights leave room for
// one line of text, which is 16 units high in either of the `font` implementations.
const DESIGN_W: i32 = 420;
const DESIGN_H: i32 = 270;
const MARGIN: i32 = 16;
const LABEL_X: i32 = 16;
const FIELD_X: i32 = 96; // past the widest label ("Protocol"/"Username"/"Password", 8 characters)
const PORT_W: i32 = 110; // the port field when the display is beside it
const DISPLAY_LABEL_X: i32 = FIELD_X + PORT_W + 16;
const DISPLAY_X: i32 = DISPLAY_LABEL_X + 64;
const ROW_Y: i32 = 44;
const ROW_H: i32 = 32;
const FIELD_H: i32 = 24;
const ITEM_H: i32 = 22; // one row of the open drop-down
const BUTTON_W: i32 = 80;
const BUTTON_H: i32 = 26;
const PAD: i32 = 6; // text inset inside a field/button
const PORT_X: i32 = 48; // the ports' column in the open drop-down, past the widest protocol name

const FIELD_BG: u32 = 0x0018_1818;
const BUTTON_BG: u32 = 0x002E_2E2E;
const BORDER: u32 = 0x0050_5050;
const ACCENT: u32 = 0x0059_9EFF;
const ERROR: u32 = 0x00FF_6B6B;

pub struct ConnectDialog {
    pub window: Rc<Window>,
    surface: Surface<OwnedDisplayHandle, Rc<Window>>,
    framebuffer: Vec<u32>,
    width: u32,
    height: u32,
    // physical pixels per design unit, refreshed from the window on every draw so a move to a
    // differently-scaled monitor is picked up.
    scale: f64,
    font: Font, // at `scale`
    protocol: usize,
    dropdown: bool,
    host: Field,
    port: Field,
    display: Field,
    username: Field,
    password: Field,
    focus: Focus,
    // tracked here (rather than read from the key event), since winit reports modifier state in
    // its own event.
    modifiers: ModifiersState,
    // the last pointer position, kept because winit's MouseInput carries no coordinates.
    pointer: (i32, i32),
    // the pointer is selecting text in the focused field.
    dragging: bool,
    status: Status,
}

impl ConnectDialog {
    pub fn new(
        event_loop: &ActiveEventLoop,
        context: &Context<OwnedDisplayHandle>,
    ) -> Result<Self, String> {
        // a logical size, so that it comes out the same *apparent* size on a HiDPI display.
        let attrs = Window::default_attributes()
            .with_title("Connect to an Xpra server")
            .with_inner_size(LogicalSize::new(DESIGN_W, DESIGN_H))
            .with_resizable(false);
        let window = create_centred(event_loop, attrs)
            .map_err(|e| format!("failed to create the connection dialog window: {e:?}"))?;
        let window = Rc::new(window);
        let size = window.inner_size();
        let (width, height) = (size.width.max(1), size.height.max(1));
        let mut surface = Surface::new(context, window.clone())
            .map_err(|e| format!("failed to create the connection dialog surface: {e:?}"))?;
        surface
            .resize(NonZeroU32::new(width).unwrap(), NonZeroU32::new(height).unwrap())
            .map_err(|e| format!("failed to size the connection dialog surface: {e:?}"))?;
        let mut dialog = ConnectDialog {
            window,
            surface,
            framebuffer: vec![BG; (width * height) as usize],
            width,
            height,
            scale: 1.0,
            font: Font::new(1.0),
            protocol: 0,
            dropdown: false,
            host: Field::new(Kind::Text, ""),
            port: Field::new(Kind::Port, &PROTOCOLS[0].1.to_string()),
            display: Field::new(Kind::Text, ""),
            username: Field::new(Kind::Text, ""),
            password: Field::new(Kind::Password, ""),
            // the host is the one thing the user must type, so start there.
            focus: Focus::Host,
            modifiers: ModifiersState::empty(),
            pointer: (-1, -1),
            dragging: false,
            status: Status::None,
        };
        dialog.draw();
        Ok(dialog)
    }

    // --- geometry (all in physical pixels, so hit-testing and drawing cannot drift apart) -------

    fn px(&self, design: i32) -> i32 {
        (design as f64 * self.scale).round() as i32
    }

    // the y a single line of text starts at to sit centred in `rect`.
    fn centre_y(&self, rect: &Rect) -> i32 {
        rect.y + (rect.h - self.font.height()) / 2
    }

    fn field_rect(&self, row: i32) -> Rect {
        let x = self.px(FIELD_X);
        Rect {
            x,
            y: self.px(ROW_Y + ROW_H * row),
            w: (self.width as i32 - self.px(MARGIN) - x).max(self.px(60)),
            h: self.px(FIELD_H),
        }
    }

    // the text fields on show: only ssh has a display to choose.
    fn text_fields(&self) -> impl Iterator<Item = (i32, Focus)> + use<> {
        let ssh = self.ssh();
        TEXT_ROWS.into_iter().filter(move |(_, focus)| ssh || *focus != Focus::Display)
    }

    fn text_rect(&self, row: i32, focus: Focus) -> Rect {
        let mut rect = self.field_rect(row);
        match focus {
            Focus::Port if self.ssh() => rect.w = self.px(PORT_W),
            Focus::Display => {
                let x = self.px(DISPLAY_X);
                rect.w -= x - rect.x;
                rect.x = x;
            }
            _ => {}
        }
        rect
    }

    // the line of text inside a field.
    fn text_area(&self, rect: &Rect) -> Rect {
        let pad = self.px(PAD);
        Rect { x: rect.x + pad, y: self.centre_y(rect), w: rect.w - 2 * pad, h: self.font.height() }
    }

    // one row of the open protocol drop-down, drawn as an overlay below the protocol field.
    fn item_rect(&self, index: usize) -> Rect {
        let field = self.field_rect(0);
        Rect {
            x: field.x,
            y: field.y + field.h + self.px(ITEM_H) * index as i32,
            w: field.w,
            h: self.px(ITEM_H),
        }
    }

    // the buttons hang off the bottom right corner of the window, not off the design height.
    fn button_rect(&self, connect: bool) -> Rect {
        let (w, h) = (self.px(BUTTON_W), self.px(BUTTON_H));
        let right = self.width as i32 - self.px(MARGIN);
        Rect {
            x: if connect { right - w } else { right - 2 * w - self.px(12) },
            y: self.height as i32 - self.px(MARGIN) - h,
            w,
            h,
        }
    }

    fn status_y(&self) -> i32 {
        self.button_rect(true).y - self.px(6) - self.font.height()
    }

    // --- painting -------------------------------------------------------------------------------

    pub fn draw(&mut self) {
        // the compositor may hand us a different (e.g. HiDPI-scaled) inner size than requested;
        // keep the framebuffer and surface matched to it so present() never has to skip - see
        // window::draw_screen and auth_dialog::draw for the same guard.
        let scale = self.window.scale_factor().max(0.1);
        if scale != self.scale {
            self.scale = scale;
            self.font = Font::new(scale);
        }
        let size = self.window.inner_size();
        let (w, h) = (size.width.max(1), size.height.max(1));
        if w != self.width || h != self.height {
            self.width = w;
            self.height = h;
            self.framebuffer = vec![BG; (w * h) as usize];
            if let (Some(nw), Some(nh)) = (NonZeroU32::new(w), NonZeroU32::new(h)) {
                let _ = self.surface.resize(nw, nh);
            }
        }
        for pixel in self.framebuffer.iter_mut() {
            *pixel = BG;
        }

        self.text(LABEL_X, 14, "Connect to an Xpra server", FG);
        let rect = self.field_rect(0);
        self.draw_box(&rect, LABEL_X, "Protocol", Focus::Protocol);
        let area = self.text_area(&rect);
        self.text_px(area.x, area.y, PROTOCOLS[self.protocol].0, FG);
        self.draw_arrow();
        for (row, focus) in self.text_fields() {
            self.draw_field(row, focus);
        }

        self.draw_status();
        self.draw_button(false, "Cancel");
        self.draw_button(true, "Connect");
        // the keyboard hints go beside the buttons, on the free half of the bottom row:
        let hint_y = self.centre_y(&self.button_rect(true));
        self.text_px(self.px(LABEL_X), hint_y, "Enter=connect  Esc=cancel", HINT);
        // the drop-down is an overlay: it is painted last so it covers the rows underneath.
        if self.dropdown {
            self.draw_dropdown();
        }
        self.present();
    }

    fn draw_box(&mut self, rect: &Rect, label_x: i32, label: &str, focus: Focus) {
        self.text_px(self.px(label_x), self.centre_y(rect), label, FG);
        fill_rect(&mut self.framebuffer, self.width as usize, rect.x, rect.y, rect.w, rect.h, FIELD_BG);
        let border = if self.focus == focus { ACCENT } else { BORDER };
        outline(&mut self.framebuffer, self.width as usize, rect.x, rect.y, rect.w, rect.h, border);
    }

    fn draw_field(&mut self, row: i32, focus: Focus) {
        let (label, placeholder) = match focus {
            Focus::Host => ("Host", "hostname or IP address"),
            Focus::Port => ("Port", ""),
            Focus::Display => ("Display", "optional"),
            Focus::Username => ("Username", "optional"),
            _ => ("Password", "optional"),
        };
        let label_x = if focus == Focus::Display { DISPLAY_LABEL_X } else { LABEL_X };
        let rect = self.text_rect(row, focus);
        self.draw_box(&rect, label_x, label, focus);
        let area = self.text_area(&rect);
        let field = match focus {
            Focus::Host => &mut self.host,
            Focus::Port => &mut self.port,
            Focus::Display => &mut self.display,
            Focus::Username => &mut self.username,
            _ => &mut self.password,
        };
        let focused = self.focus == focus;
        field.draw(&mut self.framebuffer, self.width as usize, &self.font, &area, focused, placeholder);
    }

    // the little triangle that marks the protocol field as a drop-down.
    fn draw_arrow(&mut self) {
        let rect = self.field_rect(0);
        let size = self.px(9).max(3);
        let cx = rect.x + rect.w - self.px(PAD) - size / 2;
        let top = rect.y + (rect.h - size / 2) / 2;
        let color = if self.dropdown { ACCENT } else { FG };
        for row in 0..size / 2 {
            let half = size / 2 - row;
            fill_rect(&mut self.framebuffer, self.width as usize, cx - half, top + row, 2 * half + 1, 1, color);
        }
    }

    fn draw_dropdown(&mut self) {
        for index in 0..PROTOCOLS.len() {
            let rect = self.item_rect(index);
            let selected = index == self.protocol;
            let bg = if selected { ACCENT } else { FIELD_BG };
            let fg = if selected { BG } else { FG };
            fill_rect(&mut self.framebuffer, self.width as usize, rect.x, rect.y, rect.w, rect.h, bg);
            outline(&mut self.framebuffer, self.width as usize, rect.x, rect.y, rect.w, rect.h, BORDER);
            let (name, port) = PROTOCOLS[index];
            let (x, y) = (rect.x + self.px(PAD), self.centre_y(&rect));
            self.text_px(x, y, name, fg);
            self.text_px(x + self.px(PORT_X), y, &format!("(port {port})"), fg);
        }
    }

    fn draw_button(&mut self, connect: bool, label: &str) {
        let rect = self.button_rect(connect);
        let focused = self.focus == if connect { Focus::Connect } else { Focus::Cancel };
        fill_rect(&mut self.framebuffer, self.width as usize, rect.x, rect.y, rect.w, rect.h, BUTTON_BG);
        let border = if focused { ACCENT } else { BORDER };
        outline(&mut self.framebuffer, self.width as usize, rect.x, rect.y, rect.w, rect.h, border);
        let x = rect.x + (rect.w - self.font.width(label)) / 2;
        let y = self.centre_y(&rect);
        self.text_px(x, y, label, FG);
    }

    fn draw_status(&mut self) {
        let (message, color) = match &self.status {
            Status::None => return,
            Status::Error(message) => (message.clone(), ERROR),
            Status::Connecting(uri) => (format!("connecting to {uri} ..."), HINT),
        };
        // errors from the network layer are long; clip rather than wrap or spill over the edge.
        let width = self.width as i32 - 2 * self.px(MARGIN);
        let message = clip(&message, |text| self.font.width(text) <= width);
        let y = self.status_y();
        self.text_px(self.px(LABEL_X), y, &message, color);
    }

    // text at a design-unit position (`text_px` takes physical pixels, which is what the layout
    // helpers above return).
    fn text(&mut self, x: i32, y: i32, text: &str, color: u32) {
        let (px, py) = (self.px(x), self.px(y));
        self.text_px(px, py, text, color);
    }

    fn text_px(&mut self, x: i32, y: i32, text: &str, color: u32) {
        self.font.draw(&mut self.framebuffer, self.width as usize, x, y, text, color);
    }

    fn present(&mut self) {
        let mut buffer = match self.surface.buffer_mut() {
            Ok(buffer) => buffer,
            Err(e) => {
                error!("failed to get the connection dialog buffer: {:?}", e);
                return;
            }
        };
        if buffer.len() != self.framebuffer.len() {
            return;
        }
        buffer.copy_from_slice(&self.framebuffer);
        if let Err(e) = buffer.present() {
            error!("failed to present the connection dialog: {:?}", e);
        }
    }

    // --- state reported by main.rs --------------------------------------------------------------

    // show why a connection attempt failed (or why the fields are not usable) and re-enable input.
    pub fn set_error(&mut self, message: String) {
        self.status = Status::Error(message);
        self.draw();
    }

    // freeze the dialog while the connection is being made on a worker thread.
    pub fn set_connecting(&mut self, uri: &str) {
        self.status = Status::Connecting(uri.to_string());
        self.draw();
    }

    fn connecting(&self) -> bool {
        matches!(self.status, Status::Connecting(_))
    }

    // --- input ----------------------------------------------------------------------------------

    pub fn set_modifiers(&mut self, modifiers: ModifiersState) {
        self.modifiers = modifiers;
    }

    pub fn set_pointer(&mut self, position: PhysicalPosition<f64>) {
        self.pointer = (position.x as i32, position.y as i32);
        if self.dragging {
            let x = self.pointer.0;
            if let Some(field) = self.field_mut() {
                field.drag(x);
            }
            self.draw();
            return;
        }
        let over_text = !self.dropdown
            && !self.connecting()
            && self.text_fields().any(|(row, focus)| self.text_rect(row, focus).contains(self.pointer));
        self.window.set_cursor(if over_text { CursorIcon::Text } else { CursorIcon::Default });
    }

    pub fn handle_mouse(&mut self, state: ElementState, button: MouseButton) -> ConnectAction {
        if button != MouseButton::Left {
            return ConnectAction::None;
        }
        if state != ElementState::Pressed {
            self.dragging = false;
            return ConnectAction::None;
        }
        let action = self.click();
        self.draw();
        action
    }

    fn click(&mut self) -> ConnectAction {
        let pointer = self.pointer;
        // while connecting, the only live control is Cancel:
        if self.connecting() {
            return if self.button_rect(false).contains(pointer) {
                ConnectAction::Cancel
            } else {
                ConnectAction::None
            };
        }
        if self.dropdown {
            for index in 0..PROTOCOLS.len() {
                if self.item_rect(index).contains(pointer) {
                    self.set_protocol(index);
                    break;
                }
            }
            // a click anywhere else just closes the drop-down, as a native one would - it does not
            // also activate whatever is underneath.
            self.dropdown = false;
            return ConnectAction::None;
        }
        if self.field_rect(0).contains(pointer) {
            self.focus = Focus::Protocol;
            self.dropdown = true;
            return ConnectAction::None;
        }
        for (row, focus) in self.text_fields() {
            if self.text_rect(row, focus).contains(pointer) {
                // shift extends the selection of the field being edited, not of another one:
                let extend = self.modifiers.shift_key() && self.focus == focus;
                self.focus = focus;
                self.dragging = self.field_mut().is_some_and(|field| field.press(pointer.0, extend));
                return ConnectAction::None;
            }
        }
        if self.button_rect(false).contains(pointer) {
            return ConnectAction::Cancel;
        }
        if self.button_rect(true).contains(pointer) {
            self.focus = Focus::Connect;
            return self.submit();
        }
        ConnectAction::None
    }

    pub fn handle_key(&mut self, event: &KeyEvent) -> ConnectAction {
        if event.state != ElementState::Pressed {
            return ConnectAction::None;
        }
        let action = self.key(event);
        self.draw();
        action
    }

    fn key(&mut self, event: &KeyEvent) -> ConnectAction {
        // the fields are frozen while a connection attempt is in flight, but giving up is not:
        if self.connecting() {
            return match event.logical_key {
                Key::Named(NamedKey::Escape) => ConnectAction::Cancel,
                _ => ConnectAction::None,
            };
        }
        match &event.logical_key {
            Key::Named(NamedKey::Escape) => {
                if self.dropdown {
                    self.dropdown = false;
                    return ConnectAction::None;
                }
                return ConnectAction::Cancel;
            }
            Key::Named(NamedKey::Enter) => {
                // the drop-down selection follows the arrow keys, so Enter only has to close it:
                if self.dropdown {
                    self.dropdown = false;
                    return ConnectAction::None;
                }
                return match self.focus {
                    Focus::Cancel => ConnectAction::Cancel,
                    _ => self.submit(),
                };
            }
            Key::Named(NamedKey::Tab) => {
                self.dropdown = false;
                self.step(if self.modifiers.shift_key() { -1 } else { 1 });
            }
            // up/down walk the protocol list when that is what is being edited, and the fields
            // otherwise (a plain alternative to Tab):
            Key::Named(NamedKey::ArrowDown) => self.step_or_protocol(1),
            Key::Named(NamedKey::ArrowUp) => self.step_or_protocol(-1),
            Key::Named(NamedKey::Space) if !self.focus.text_field() => {
                return match self.focus {
                    Focus::Protocol => {
                        self.dropdown = !self.dropdown;
                        ConnectAction::None
                    }
                    Focus::Cancel => ConnectAction::Cancel,
                    _ => self.submit(),
                };
            }
            key => {
                let modifiers = self.modifiers;
                let edited = self.field_mut().is_some_and(|field| field.handle_key(key, event.text.as_deref(), modifiers));
                // editing anything clears a stale complaint about the previous attempt:
                if edited {
                    self.status = Status::None;
                }
            }
        }
        ConnectAction::None
    }

    // the text field that has the focus.
    fn field_mut(&mut self) -> Option<&mut Field> {
        match self.focus {
            Focus::Host => Some(&mut self.host),
            Focus::Port => Some(&mut self.port),
            Focus::Display => Some(&mut self.display),
            Focus::Username => Some(&mut self.username),
            Focus::Password => Some(&mut self.password),
            _ => None,
        }
    }

    fn step(&mut self, delta: i32) {
        let count = FOCUS_ORDER.len() as i32;
        let current = FOCUS_ORDER.iter().position(|f| *f == self.focus).unwrap_or(0) as i32;
        let mut next = ((current + delta) % count + count) % count;
        if FOCUS_ORDER[next as usize] == Focus::Display && !self.ssh() {
            next += delta;
        }
        self.set_focus(FOCUS_ORDER[next as usize]);
    }

    // focus moved by anything but a click selects the field's text, so that typing replaces it.
    fn set_focus(&mut self, focus: Focus) {
        self.focus = focus;
        self.dragging = false;
        if let Some(field) = self.field_mut() {
            field.select_all();
        }
    }

    fn step_or_protocol(&mut self, delta: i32) {
        if self.focus != Focus::Protocol && !self.dropdown {
            self.step(delta);
            return;
        }
        let count = PROTOCOLS.len() as i32;
        let index = ((self.protocol as i32 + delta) % count + count) % count;
        self.set_protocol(index as usize);
    }

    fn ssh(&self) -> bool {
        PROTOCOLS[self.protocol].0 == "ssh"
    }

    fn set_protocol(&mut self, index: usize) {
        if index == self.protocol {
            return;
        }
        self.protocol = index;
        // picking a protocol re-fills the port with that protocol's default: xpra's default bind
        // port for the tcp-based transports, 22 for ssh. This overwrites whatever was in the field,
        // so a port typed for the previous protocol is not silently carried over to the new one.
        self.port = Field::new(Kind::Port, &PROTOCOLS[index].1.to_string());
    }

    // Validate the fields and turn them into a connection URI. Anything wrong is reported in the
    // dialog's own status line rather than to the caller, so the user can fix it and retry.
    fn submit(&mut self) -> ConnectAction {
        let host = self.host.text().trim().to_string();
        if host.is_empty() {
            self.status = Status::Error("please enter a hostname or IP address".to_string());
            self.set_focus(Focus::Host);
            return ConnectAction::None;
        }
        if host.contains(char::is_whitespace) || host.contains('/') || host.contains('@') {
            self.status = Status::Error("the hostname contains invalid characters".to_string());
            self.set_focus(Focus::Host);
            return ConnectAction::None;
        }
        let port = match self.port.text().parse::<u16>() {
            Ok(port) if port > 0 => port,
            _ => {
                self.status = Status::Error("the port must be a number between 1 and 65535".to_string());
                self.set_focus(Focus::Port);
                return ConnectAction::None;
            }
        };
        // `:100` and `100` are the same display.
        let display = self.display.text().trim().trim_start_matches(':').to_string();
        if self.ssh() && display.contains(|c: char| c.is_whitespace() || c == '/') {
            self.status = Status::Error("the display contains invalid characters".to_string());
            self.set_focus(Focus::Display);
            return ConnectAction::None;
        }
        let scheme = PROTOCOLS[self.protocol].0;
        let username = non_empty(&self.username.text());
        self.status = Status::None;
        ConnectAction::Connect(ConnectDetails {
            uri: build_uri(scheme, &host, port, username.as_deref(), &display),
            username,
            password: non_empty(&self.password.text()),
        })
    }
}

// Assemble the validated fields into a URI in the form `net::uri::parse_target` accepts from the
// command line.
fn build_uri(scheme: &str, host: &str, port: u16, username: Option<&str>, display: &str) -> String {
    // a bare IPv6 address has to be bracketed for `host:port` to be unambiguous (which is what
    // `host_only` and TcpStream::connect expect); do it for the user rather than fail.
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    // ssh is the one scheme `parse_target` reads a `user@` authority and a display from; for the
    // others the username only goes into our `hello` (see client::send_hello).
    if scheme != "ssh" {
        return format!("{scheme}://{host}:{port}/");
    }
    let user = username.map(|name| format!("{name}@")).unwrap_or_default();
    format!("{scheme}://{user}{host}:{port}/{display}")
}

fn non_empty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

// `text` cut to what `fits`, with an ellipsis marking what was dropped.
fn clip(text: &str, fits: impl Fn(&str) -> bool) -> String {
    if fits(text) {
        return text.to_string();
    }
    let mut chars = text.chars();
    loop {
        let more = chars.next_back().is_some();
        let clipped = format!("{}...", chars.as_str());
        if !more || fits(&clipped) {
            return clipped;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xpra::net::uri::{parse_target, Scheme};

    #[test]
    fn dialog_uris_are_parseable_targets() {
        let target = parse_target(&build_uri("tcp", "localhost", 10000, None, "")).unwrap();
        assert_eq!(target.scheme, Scheme::Tcp);
        assert_eq!(target.address, "localhost:10000");
        assert_eq!(target.username, None);
        // ssh is the only scheme that carries the username in the URI:
        let target = parse_target(&build_uri("ssh", "example.org", 22, Some("user"), "")).unwrap();
        assert_eq!(target.scheme, Scheme::Ssh);
        assert_eq!(target.address, "example.org:22");
        assert_eq!(target.username.as_deref(), Some("user"));
        assert_eq!(target.path, "");
        // ... and a display, with or without a username:
        let target = parse_target(&build_uri("ssh", "example.org", 22, Some("user"), "100")).unwrap();
        assert_eq!((target.address.as_str(), target.path.as_str()), ("example.org:22", "100"));
        let target = parse_target(&build_uri("ssh", "::1", 22, None, "100")).unwrap();
        assert_eq!((target.address.as_str(), target.path.as_str()), ("[::1]:22", "100"));
        // the others keep both out of the address, since they would break the connect:
        let target = parse_target(&build_uri("tcp", "example.org", 10000, Some("user"), "100")).unwrap();
        assert_eq!((target.address.as_str(), target.path.as_str()), ("example.org:10000", "/"));
        // a bare IPv6 address gets bracketed so that host and port stay separable:
        let target = parse_target(&build_uri("wss", "::1", 443, None, "")).unwrap();
        assert_eq!(target.scheme, Scheme::WebSocketTls);
        assert_eq!(target.address, "[::1]:443");
        assert_eq!(target.path, "/");
    }

    #[test]
    fn every_protocol_is_a_supported_scheme() {
        for (scheme, port) in PROTOCOLS {
            let target = build_uri(scheme, "localhost", port, None, "");
            assert!(parse_target(&target).is_ok(), "{target} should be a valid target");
        }
    }

    #[test]
    fn long_messages_are_shortened() {
        let max = |max: usize| move |text: &str| text.len() <= max;
        assert_eq!(clip("abcdefgh", max(6)), "abc...");
        assert_eq!(clip("abc", max(6)), "abc");
        assert_eq!(clip("abcdefgh", max(0)), "...");
    }
}
