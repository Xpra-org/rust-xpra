// src/client/field.rs
// The single-line text field of the hand-drawn dialogs (auth_dialog, connect_dialog): the text, its
// caret and selection, and the usual editing keys, mouse selection and clipboard shortcuts. The
// dialogs draw the box around it and decide which field has the focus.

use std::ops::Range;
use std::time::{Duration, Instant};

use copypasta::{ClipboardContext, ClipboardProvider};
use log::warn;
use winit::keyboard::{Key, ModifiersState, NamedKey};

use super::font::Font;
use super::paint::{fill_rect, Rect, FG, HINT};

const SELECTION: u32 = 0x0026_4F78;
const DOUBLE_CLICK: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Text,
    Port,     // digits only
    Password, // shown as bullets, and never copied to the clipboard
}

pub struct Field {
    kind: Kind,
    chars: Vec<char>,
    // positions are *between* characters: 0 is before the first one, `chars.len()` after the last.
    caret: usize,
    anchor: usize, // the other end of the selection, or `caret` when nothing is selected
    first: usize,  // the first visible character, when the text is wider than the field
    // where the last draw put each position from `first` on, for finding the one under the pointer.
    stops: Vec<i32>,
    pressed: Option<(Instant, usize)>, // the last mouse press, to recognize a double click
    // on X11 copied text is only pasteable for as long as the context that copied it lives.
    clipboard: Option<ClipboardContext>,
}

impl Field {
    pub fn new(kind: Kind, text: &str) -> Self {
        let mut field = Field {
            kind,
            chars: Vec::new(),
            caret: 0,
            anchor: 0,
            first: 0,
            stops: Vec::new(),
            pressed: None,
            clipboard: None,
        };
        field.insert(text);
        field
    }

    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.caret = self.chars.len();
    }

    // --- editing --------------------------------------------------------------------------------

    // Apply a key press. Returns true if it changed the text.
    pub fn handle_key(&mut self, key: &Key, text: Option<&str>, modifiers: ModifiersState) -> bool {
        let shift = modifiers.shift_key();
        // Ctrl+Alt is AltGr, which types characters.
        let command = if cfg!(target_os = "macos") {
            modifiers.super_key()
        } else {
            modifiers.control_key() && !modifiers.alt_key()
        };
        let selection = self.selection();
        match key {
            // without shift, an arrow first collapses the selection to the end it points at:
            Key::Named(NamedKey::ArrowLeft) if !shift && !selection.is_empty() => self.move_to(selection.start, false),
            Key::Named(NamedKey::ArrowRight) if !shift && !selection.is_empty() => self.move_to(selection.end, false),
            Key::Named(NamedKey::ArrowLeft) => self.move_to(self.caret.saturating_sub(1), shift),
            Key::Named(NamedKey::ArrowRight) => self.move_to((self.caret + 1).min(self.chars.len()), shift),
            Key::Named(NamedKey::Home) => self.move_to(0, shift),
            Key::Named(NamedKey::End) => self.move_to(self.chars.len(), shift),
            Key::Named(NamedKey::Backspace) => {
                if selection.is_empty() {
                    self.anchor = self.caret.saturating_sub(1);
                }
                return self.delete_selection();
            }
            Key::Named(NamedKey::Delete) => {
                if selection.is_empty() {
                    self.anchor = (self.caret + 1).min(self.chars.len());
                }
                return self.delete_selection();
            }
            Key::Character(c) if command => match c.to_lowercase().as_str() {
                "a" => self.select_all(),
                "c" => self.copy(),
                "x" if self.selected_text().is_some() => {
                    self.copy();
                    return self.delete_selection();
                }
                "v" => return self.paste(),
                _ => {}
            },
            _ => return self.insert(text.unwrap_or_default()),
        }
        false
    }

    fn selection(&self) -> Range<usize> {
        self.caret.min(self.anchor)..self.caret.max(self.anchor)
    }

    // what copying would copy: nothing without a selection, and never a password.
    fn selected_text(&self) -> Option<String> {
        let selection = self.selection();
        (self.kind != Kind::Password && !selection.is_empty()).then(|| self.chars[selection].iter().collect())
    }

    fn move_to(&mut self, position: usize, extend: bool) {
        self.caret = position;
        if !extend {
            self.anchor = position;
        }
    }

    fn delete_selection(&mut self) -> bool {
        let selection = self.selection();
        self.move_to(selection.start, false);
        self.chars.drain(selection).count() > 0
    }

    // Put `text` in place of the selection, without the characters this field does not take.
    fn insert(&mut self, text: &str) -> bool {
        let digits = self.kind == Kind::Port;
        let mut new: Vec<char> =
            text.chars().filter(|c| !c.is_control() && (!digits || c.is_ascii_digit())).collect();
        if new.is_empty() {
            return false;
        }
        self.delete_selection();
        let limit: usize = if digits { 5 } else { 512 };
        new.truncate(limit.saturating_sub(self.chars.len()));
        let end = self.caret + new.len();
        self.chars.splice(self.caret..self.caret, new);
        self.move_to(end, false);
        true
    }

    fn copy(&mut self) {
        let Some(text) = self.selected_text() else {
            return;
        };
        match ClipboardContext::new().and_then(|mut context| context.set_contents(text).map(|_| context)) {
            Ok(context) => self.clipboard = Some(context),
            Err(e) => warn!("failed to copy to the clipboard: {e}"),
        }
    }

    fn paste(&mut self) -> bool {
        match ClipboardContext::new().and_then(|mut context| context.get_contents()) {
            // the first line only, as in any single-line field:
            Ok(text) => self.insert(text.lines().next().unwrap_or_default()),
            Err(e) => {
                warn!("failed to paste from the clipboard: {e}");
                false
            }
        }
    }

    // --- mouse (in framebuffer pixels) ----------------------------------------------------------

    // The left button went down at `x`: move the caret there, or select everything on a double
    // click. Returns true if the selection should then follow the pointer until it is released.
    pub fn press(&mut self, x: i32, extend: bool) -> bool {
        let position = self.position_at(x);
        let double = self.pressed.is_some_and(|(when, at)| at == position && when.elapsed() < DOUBLE_CLICK);
        self.pressed = (!double).then(|| (Instant::now(), position));
        if double {
            self.select_all();
        } else {
            self.move_to(position, extend);
        }
        !double
    }

    pub fn drag(&mut self, x: i32) {
        self.move_to(self.position_at(x), true);
    }

    fn position_at(&self, x: i32) -> usize {
        // left of the text: one more character, which scrolls it into view.
        if self.stops.first().is_none_or(|start| x < *start) {
            return self.first.saturating_sub(1);
        }
        let nearest = (0..self.stops.len()).min_by_key(|i| (self.stops[*i] - x).abs()).unwrap_or(0);
        self.first + nearest
    }

    // --- painting -------------------------------------------------------------------------------

    // Draw the text (or `placeholder`, if there is none) into `area`, which is one line high.
    pub fn draw(&mut self, fb: &mut [u32], fbw: usize, font: &Font, area: &Rect, focused: bool, placeholder: &str) {
        let shown: Vec<char> = match self.kind {
            Kind::Password => vec!['●'; self.chars.len()],
            _ => self.chars.clone(),
        };
        let string = |range: Range<usize>| shown[range].iter().collect::<String>();
        // scroll just enough to keep the caret in view, without leaving room unused at the end:
        self.first = self.first.min(self.caret);
        while font.width(&string(self.first..self.caret)) > area.w {
            self.first += 1;
        }
        while self.first > 0 && font.width(&string(self.first - 1..shown.len())) <= area.w {
            self.first -= 1;
        }
        // the characters that fit, and one stop more if there are others after them:
        let (first, mut end) = (self.first, self.first);
        self.stops = vec![area.x];
        while end < shown.len() {
            let x = area.x + font.width(&string(first..end + 1));
            self.stops.push(x);
            if x > area.x + area.w {
                break;
            }
            end += 1;
        }
        let stop = |position: usize| self.stops[position.clamp(first, end) - first];
        if focused {
            let selection = self.selection();
            let (left, right) = (stop(selection.start), stop(selection.end));
            fill_rect(fb, fbw, left, area.y, right - left, area.h, SELECTION);
        }
        if shown.is_empty() {
            font.draw(fb, fbw, area.x, area.y, placeholder, HINT);
        } else {
            font.draw(fb, fbw, area.x, area.y, &string(first..end), FG);
        }
        if focused {
            // in the gap between two characters, rather than over the start of the next one:
            let width = (area.h / 12).max(1);
            fill_rect(fb, fbw, stop(self.caret) - (width + 1) / 2, area.y, width, area.h, FG);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: ModifiersState = ModifiersState::empty();
    const SHIFT: ModifiersState = ModifiersState::SHIFT;

    fn press(field: &mut Field, key: NamedKey, modifiers: ModifiersState) -> bool {
        field.handle_key(&Key::Named(key), None, modifiers)
    }

    fn type_text(field: &mut Field, text: &str) -> bool {
        field.handle_key(&Key::Character(text.into()), Some(text), NONE)
    }

    // draws into a 100 pixel wide area at x=10
    fn draw(field: &mut Field) {
        let font = Font::new(1.0);
        let area = Rect { x: 10, y: 2, w: 100, h: font.height() };
        field.draw(&mut vec![0; 120 * 24], 120, &font, &area, true, "");
    }

    #[test]
    fn edits_at_the_caret() {
        let mut field = Field::new(Kind::Text, "hst");
        press(&mut field, NamedKey::Home, NONE);
        press(&mut field, NamedKey::ArrowRight, NONE);
        assert!(type_text(&mut field, "o"));
        assert_eq!(field.text(), "host");
        assert!(press(&mut field, NamedKey::Backspace, NONE));
        assert!(press(&mut field, NamedKey::Delete, NONE));
        assert_eq!(field.text(), "ht");
        press(&mut field, NamedKey::End, NONE);
        assert!(!press(&mut field, NamedKey::Delete, NONE));
        press(&mut field, NamedKey::Home, NONE);
        assert!(!press(&mut field, NamedKey::Backspace, NONE));
        assert_eq!(field.text(), "ht");
    }

    #[test]
    fn a_selection_is_replaced_deleted_or_collapsed() {
        let mut field = Field::new(Kind::Text, "server");
        press(&mut field, NamedKey::ArrowLeft, SHIFT);
        press(&mut field, NamedKey::ArrowLeft, SHIFT);
        assert_eq!(field.selected_text().as_deref(), Some("er"));
        press(&mut field, NamedKey::ArrowLeft, NONE);
        assert_eq!((field.caret, field.selected_text()), (4, None));
        press(&mut field, NamedKey::Home, SHIFT);
        assert!(type_text(&mut field, "ñ"));
        assert_eq!(field.text(), "ñer");
        field.handle_key(&Key::Character("a".into()), Some("\u{1}"), ModifiersState::CONTROL);
        #[cfg(not(target_os = "macos"))]
        assert_eq!(field.selected_text().as_deref(), Some("ñer"));
    }

    #[test]
    fn altgr_types_rather_than_being_a_shortcut() {
        let mut field = Field::new(Kind::Text, "user");
        let altgr = ModifiersState::CONTROL | ModifiersState::ALT;
        assert!(field.handle_key(&Key::Character("@".into()), Some("@"), altgr));
        assert_eq!(field.text(), "user@");
    }

    #[test]
    fn the_port_only_takes_digits() {
        let mut field = Field::new(Kind::Port, "22");
        field.select_all();
        assert!(!type_text(&mut field, "x"));
        assert_eq!(field.text(), "22");
        assert!(type_text(&mut field, " 1a4500 9"));
        assert_eq!(field.text(), "14500");
    }

    #[test]
    fn a_password_is_never_copied() {
        let mut field = Field::new(Kind::Password, "secret");
        field.select_all();
        assert_eq!(field.selected_text(), None);
        assert_eq!(field.text(), "secret");
    }

    #[test]
    fn the_mouse_moves_the_caret_and_selects() {
        let mut field = Field::new(Kind::Text, "abcdef");
        draw(&mut field);
        let (second, fourth) = (field.stops[2], field.stops[4]);
        assert!(field.press(second, false));
        assert_eq!(field.caret, 2);
        field.drag(fourth);
        assert_eq!(field.selected_text().as_deref(), Some("cd"));
        assert!(field.press(fourth, false));
        assert!(!field.press(fourth, false), "a double click does not start a drag");
        assert_eq!(field.selected_text().as_deref(), Some("abcdef"));
    }

    #[test]
    fn a_long_text_scrolls_to_the_caret() {
        let mut field = Field::new(Kind::Text, &"0123456789".repeat(6));
        draw(&mut field);
        assert!(field.first > 0);
        assert_eq!(field.first + field.stops.len() - 1, 60);
        press(&mut field, NamedKey::Home, NONE);
        draw(&mut field);
        assert_eq!(field.first, 0);
        assert!(field.stops.len() < 60);
    }
}
