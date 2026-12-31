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
use super::paint::{create_centred, outline, Rect, BG, FG, HINT};

// What a key press did to the dialog, reported back to the event loop.
pub enum DialogAction {
    None,   // still typing, keep the dialog open
    Submit, // Enter: read the password and answer the challenge
    Cancel, // Escape / window closed: give up on authentication
}

// A minimal in-app password prompt, used when no `pinentry` is available (see
// client::process_challenge). It is a plain winit window painted through
// softbuffer - the same stack as XpraWindow - but self-contained: it collects a
// password and reports Submit/Cancel, and never echoes the typed characters
// (only a row of bullets). The challenge parameters live on XpraClient, not here.
pub struct AuthDialog {
    pub window: Rc<Window>,
    surface: Surface<OwnedDisplayHandle, Rc<Window>>,
    framebuffer: Vec<u32>,
    width: u32,
    height: u32,
    // physical pixels per logical one, which is what the layout in draw() is written in.
    scale: f64,
    font: Font, // at `scale`
    prompt: String,
    password: Field,
    modifiers: ModifiersState,
    // the last pointer position, kept because winit's MouseInput carries no coordinates.
    pointer: (i32, i32),
    // the pointer is selecting text.
    dragging: bool,
}

impl AuthDialog {
    pub fn new(
        event_loop: &ActiveEventLoop,
        context: &Context<OwnedDisplayHandle>,
        prompt: String,
    ) -> Result<Self, String> {
        let attrs = Window::default_attributes()
            .with_title("Xpra Authentication")
            .with_inner_size(LogicalSize::new(460, 150))
            .with_resizable(false);
        let window = create_centred(event_loop, attrs)
            .map_err(|e| format!("failed to create auth dialog window: {e:?}"))?;
        let window = Rc::new(window);
        let size = window.inner_size();
        let (width, height) = (size.width.max(1), size.height.max(1));
        let mut surface = Surface::new(context, window.clone())
            .map_err(|e| format!("failed to create auth dialog surface: {e:?}"))?;
        surface
            .resize(NonZeroU32::new(width).unwrap(), NonZeroU32::new(height).unwrap())
            .map_err(|e| format!("failed to size auth dialog surface: {e:?}"))?;
        let mut dialog = AuthDialog {
            window,
            surface,
            framebuffer: vec![BG; (width * height) as usize],
            width,
            height,
            scale: 1.0,
            font: Font::new(1.0),
            prompt,
            password: Field::new(Kind::Password, ""),
            modifiers: ModifiersState::empty(),
            pointer: (-1, -1),
            dragging: false,
        };
        dialog.draw();
        Ok(dialog)
    }

    fn px(&self, logical: i32) -> i32 {
        (logical as f64 * self.scale).round() as i32
    }

    fn field_rect(&self) -> Rect {
        let margin = self.px(12);
        Rect { x: margin, y: self.px(56), w: self.width as i32 - 2 * margin, h: self.px(26) }
    }

    pub fn draw(&mut self) {
        let scale = self.window.scale_factor().max(0.1);
        if scale != self.scale {
            self.scale = scale;
            self.font = Font::new(scale);
        }
        // the compositor may hand us a different (e.g. HiDPI-scaled) inner size
        // than requested; keep the framebuffer/surface matched to it so present()
        // never has to skip - see window::draw_screen for the same guard.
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
        let fbw = self.width as usize;
        for px in self.framebuffer.iter_mut() {
            *px = BG;
        }
        // the prompt (a long one - the server names the user in it - is clipped at the edge):
        let (margin, prompt_y) = (self.px(12), self.px(16));
        self.font.draw(&mut self.framebuffer, fbw, margin, prompt_y, &self.prompt, FG);
        // password field outline + one bullet per typed character (never the text):
        let rect = self.field_rect();
        outline(&mut self.framebuffer, fbw, rect.x, rect.y, rect.w, rect.h, FG);
        let (pad, line_h) = (self.px(8), self.font.height());
        let area = Rect { x: rect.x + pad, y: rect.y + (rect.h - line_h) / 2, w: rect.w - 2 * pad, h: line_h };
        self.password.draw(&mut self.framebuffer, fbw, &self.font, &area, true, "");
        // hint line along the bottom:
        let hint_y = self.height as i32 - self.px(26);
        self.font.draw(&mut self.framebuffer, fbw, margin, hint_y, "Enter = OK     Esc = cancel", HINT);
        self.present();
    }

    fn present(&mut self) {
        let mut buffer = match self.surface.buffer_mut() {
            Ok(buffer) => buffer,
            Err(e) => {
                error!("failed to get auth dialog buffer: {:?}", e);
                return;
            }
        };
        if buffer.len() != self.framebuffer.len() {
            return;
        }
        buffer.copy_from_slice(&self.framebuffer);
        if let Err(e) = buffer.present() {
            error!("failed to present auth dialog: {:?}", e);
        }
    }

    pub fn set_modifiers(&mut self, modifiers: ModifiersState) {
        self.modifiers = modifiers;
    }

    pub fn set_pointer(&mut self, position: PhysicalPosition<f64>) {
        self.pointer = (position.x as i32, position.y as i32);
        if self.dragging {
            self.password.drag(self.pointer.0);
            self.draw();
            return;
        }
        let over_text = self.field_rect().contains(self.pointer);
        self.window.set_cursor(if over_text { CursorIcon::Text } else { CursorIcon::Default });
    }

    pub fn handle_mouse(&mut self, state: ElementState, button: MouseButton) {
        if button != MouseButton::Left {
            return;
        }
        self.dragging = state == ElementState::Pressed
            && self.field_rect().contains(self.pointer)
            && self.password.press(self.pointer.0, self.modifiers.shift_key());
        self.draw();
    }

    pub fn handle_key(&mut self, event: &KeyEvent) -> DialogAction {
        if event.state != ElementState::Pressed {
            return DialogAction::None;
        }
        match &event.logical_key {
            Key::Named(NamedKey::Enter) => return DialogAction::Submit,
            Key::Named(NamedKey::Escape) => return DialogAction::Cancel,
            key => {
                self.password.handle_key(key, event.text.as_deref(), self.modifiers);
            }
        }
        self.draw();
        DialogAction::None
    }

    pub fn into_password(self) -> String {
        self.password.text()
    }
}
