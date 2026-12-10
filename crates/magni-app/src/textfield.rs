//! Single-line, IME-aware text buffer shared by every input in the window (search box, tag input,
//! note editor). Pure editing logic; painting lives in `ui::TextInputElement`.

use gpui::{Bounds, Pixels, Point, ShapedLine, UTF16Selection, point};
use std::ops::Range;

#[derive(Default)]
pub struct TextField {
    pub text: String,
    pub selected_range: Range<usize>,
    pub selection_reversed: bool,
    pub marked_range: Option<Range<usize>>,
    pub last_layout: Option<ShapedLine>,
    pub last_bounds: Option<Bounds<Pixels>>,
}

impl TextField {
    pub fn new(text: String) -> Self {
        let end = text.len();
        Self {
            text,
            selected_range: end..end,
            ..Default::default()
        }
    }

    /// Replace the whole content, caret at the end.
    pub fn set_text(&mut self, text: String) {
        let end = text.len();
        self.text = text;
        self.selected_range = end..end;
        self.selection_reversed = false;
        self.marked_range = None;
    }

    pub fn clear(&mut self) {
        self.set_text(String::new());
    }

    pub fn is_composing(&self) -> bool {
        self.marked_range.is_some()
    }

    pub fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    pub fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.text.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    pub fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.text.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    pub fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    pub fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    pub fn move_to(&mut self, offset: usize) {
        let clamped = clamp_char_boundary(&self.text, offset);
        self.selected_range = clamped..clamped;
        self.selection_reversed = false;
    }

    pub fn select_to(&mut self, offset: usize) {
        let clamped = clamp_char_boundary(&self.text, offset);
        if self.selection_reversed {
            self.selected_range.start = clamped;
        } else {
            self.selected_range.end = clamped;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
    }

    pub fn select_all(&mut self) {
        self.selected_range = 0..self.text.len();
        self.selection_reversed = false;
    }

    pub fn index_for_position(&self, position: Point<Pixels>) -> usize {
        if self.text.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return self.text.len();
        };
        if position.x <= bounds.left() {
            return 0;
        }
        if position.x >= bounds.right() {
            return self.text.len();
        }
        line.closest_index_for_x(position.x - bounds.left())
    }

    pub fn mouse_down(&mut self, position: Point<Pixels>, click_count: usize, shift: bool) {
        let offset = self.index_for_position(position);
        if click_count >= 2 {
            self.select_all();
        } else if shift {
            self.select_to(offset);
        } else {
            self.move_to(offset);
        }
    }

    /// Returns true if the text changed.
    pub fn delete_range(&mut self, range: Range<usize>) -> bool {
        if range.start >= range.end || range.end > self.text.len() {
            return false;
        }
        self.text.replace_range(range.clone(), "");
        self.selected_range = range.start..range.start;
        self.selection_reversed = false;
        self.marked_range = None;
        true
    }

    /// Backspace (`word` = Ctrl: delete to the previous word start).
    pub fn backspace(&mut self, word: bool) -> bool {
        if !self.selected_range.is_empty() {
            return self.delete_range(self.selected_range.clone());
        }
        let cursor = self.cursor_offset();
        if cursor == 0 {
            return false;
        }
        let start = if word {
            let before = &self.text[..cursor];
            let trimmed_end = before.trim_end().len();
            before[..trimmed_end]
                .rfind(char::is_whitespace)
                .map(|i| i + 1)
                .unwrap_or(0)
        } else {
            prev_char_boundary(&self.text, cursor)
        };
        self.delete_range(start..cursor)
    }

    pub fn delete_forward(&mut self) -> bool {
        if !self.selected_range.is_empty() {
            return self.delete_range(self.selected_range.clone());
        }
        let cursor = self.cursor_offset();
        if cursor >= self.text.len() {
            return false;
        }
        let end = next_char_boundary(&self.text, cursor);
        self.delete_range(cursor..end)
    }

    pub fn left(&mut self, shift: bool) {
        if shift {
            self.select_to(prev_char_boundary(&self.text, self.cursor_offset()));
        } else if self.selected_range.is_empty() {
            self.move_to(prev_char_boundary(&self.text, self.cursor_offset()));
        } else {
            self.move_to(self.selected_range.start);
        }
    }

    pub fn right(&mut self, shift: bool) {
        if shift {
            self.select_to(next_char_boundary(&self.text, self.cursor_offset()));
        } else if self.selected_range.is_empty() {
            self.move_to(next_char_boundary(&self.text, self.cursor_offset()));
        } else {
            self.move_to(self.selected_range.end);
        }
    }

    pub fn home(&mut self, shift: bool) {
        if shift {
            self.select_to(0);
        } else {
            self.move_to(0);
        }
    }

    pub fn end(&mut self, shift: bool) {
        let end = self.text.len();
        if shift {
            self.select_to(end);
        } else {
            self.move_to(end);
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        (!self.selected_range.is_empty()).then(|| self.text[self.selected_range.clone()].to_string())
    }

    /// Replace `range_utf16` (or the marked text, or the selection) with `new_text`.
    pub fn replace_text_in_range(&mut self, range_utf16: Option<Range<usize>>, new_text: &str) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());
        let clean = new_text.replace(['\r', '\n'], "");
        self.text.replace_range(range.clone(), &clean);
        let new_cursor = range.start + clean.len();
        self.selected_range = new_cursor..new_cursor;
        self.selection_reversed = false;
        self.marked_range = None;
    }

    /// IME composition update.
    pub fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());

        self.text.replace_range(range.clone(), new_text);
        self.marked_range =
            (!new_text.is_empty()).then(|| range.start..range.start + new_text.len());
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .map(|nr| {
                let s = clamp_char_boundary(&self.text, nr.start + range.start);
                let e = clamp_char_boundary(&self.text, nr.end + range.start);
                s..e
            })
            .unwrap_or_else(|| {
                let end = range.start + new_text.len();
                end..end
            });
        self.selection_reversed = false;
    }

    pub fn text_for_range(
        &self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.text[range].to_string())
    }

    pub fn selected_utf16(&self) -> UTF16Selection {
        UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        }
    }

    pub fn marked_utf16(&self) -> Option<Range<usize>> {
        self.marked_range.as_ref().map(|r| self.range_to_utf16(r))
    }

    pub fn bounds_for_range(
        &self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
    ) -> Option<Bounds<Pixels>> {
        let last_layout = self.last_layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        Some(Bounds::from_corners(
            point(bounds.left() + last_layout.x_for_index(range.start), bounds.top()),
            point(bounds.left() + last_layout.x_for_index(range.end), bounds.bottom()),
        ))
    }

    pub fn character_index_for_point(&self, pt: Point<Pixels>) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&pt)?;
        let last_layout = self.last_layout.as_ref()?;
        let utf8_index = last_layout.index_for_x(pt.x - line_point.x)?;
        Some(self.offset_to_utf16(utf8_index))
    }
}

pub fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

pub fn prev_char_boundary(s: &str, idx: usize) -> usize {
    if idx == 0 {
        return 0;
    }
    let mut i = idx.min(s.len()) - 1;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

pub fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut i = idx + 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_handles_multibyte_and_words() {
        let mut f = TextField::new("tag 標籤".into());
        assert!(f.backspace(false));
        assert_eq!(f.text, "tag 標");
        f.left(false);
        f.left(true);
        assert_eq!(f.selected_text().as_deref(), Some(" "));
        f.end(false);
        assert!(f.backspace(true));
        assert_eq!(f.text, "tag ");
        f.home(false);
        assert!(f.delete_forward());
        assert_eq!(f.text, "ag ");
        assert!(!f.delete_range(2..1));
    }

    #[test]
    fn ime_composition_and_utf16_offsets() {
        let mut f = TextField::new("a".into());
        f.replace_and_mark_text_in_range(None, "ㄅ", Some(1..1));
        assert!(f.is_composing());
        assert_eq!(f.marked_utf16(), Some(1..2));
        f.replace_text_in_range(None, "筆記\n");
        assert_eq!(f.text, "a筆記");
        assert!(!f.is_composing());
        assert_eq!(f.offset_to_utf16(f.text.len()), 3);
        let mut actual = None;
        assert_eq!(f.text_for_range(1..2, &mut actual).as_deref(), Some("筆"));
    }
}
