//! Keyboard editing, selection/caret movement, clipboard and boundary helpers.

use super::TextEditState;
use crate::ui::{Key, Ui};

/// Maximum number of bytes one paste may insert (64 KiB).
///
/// A single-line field is a search box or a playlist name; a larger payload is
/// almost always a mis-copied document or code buffer, and inserting it
/// wholesale would make the bound string and its per-frame shaping arbitrarily
/// large. Ctrl+V therefore inserts at most this many bytes, cut on a UTF-8 char
/// boundary, and shows the UI's standard toast when it truncates. The cap is
/// applied to the pasted payload only (a paste into an already non-empty field
/// can grow the field by the selection-replacement plus up to this much).
pub const MAX_PASTE_BYTES: usize = 64 * 1024;

impl Ui {
    /// Process this frame's key/text events for the focused field.
    /// Returns `(changed, submitted, cancelled)`.
    pub(super) fn edit_text(
        &mut self,
        st: &mut TextEditState,
        text: &mut String,
    ) -> (bool, bool, bool) {
        let mut changed = false;
        let mut submitted = false;
        let mut cancelled = false;
        let command = self.input().command();
        let shift = self.input().modifiers.shift;
        let word = word_modifier(self.input().modifiers, cfg!(target_os = "macos"));
        let keys = self.input().keys.clone();
        let typed = self.input().text.clone();
        let now = self.time();

        // Character input first (IME/typing), replacing any selection.
        if !typed.is_empty() {
            let mut insert = String::new();
            for ch in typed.chars() {
                if !ch.is_control() {
                    insert.push(ch);
                }
            }
            if !insert.is_empty() {
                let (start, end) =
                    selection_range(text, st.cursor, st.anchor).unwrap_or((st.cursor, st.cursor));
                text.replace_range(start..end, &insert);
                st.cursor = start + insert.len();
                st.anchor = None;
                st.blink_start = now;
                changed = true;
            }
        }

        for key in keys {
            if !key.pressed {
                continue;
            }
            match key.key {
                Key::Char(_) => {} // handled through `input.text`
                Key::Backspace => {
                    let (start, end) =
                        selection_range(text, st.cursor, st.anchor).unwrap_or_else(|| {
                            let prev = if word {
                                prev_word_boundary(text, st.cursor)
                            } else {
                                prev_boundary(text, st.cursor)
                            };
                            (prev, st.cursor)
                        });
                    if start != end {
                        text.replace_range(start..end, "");
                        st.cursor = start;
                        st.anchor = None;
                        changed = true;
                    }
                }
                Key::Delete => {
                    let (start, end) =
                        selection_range(text, st.cursor, st.anchor).unwrap_or_else(|| {
                            let next = if word {
                                next_word_boundary(text, st.cursor)
                            } else {
                                next_boundary(text, st.cursor)
                            };
                            (st.cursor, next)
                        });
                    if start != end {
                        text.replace_range(start..end, "");
                        st.cursor = start;
                        st.anchor = None;
                        changed = true;
                    }
                }
                Key::Left => {
                    st.cursor = move_caret(text, st, shift, word, Direction::Back);
                    st.blink_start = now;
                }
                Key::Right => {
                    st.cursor = move_caret(text, st, shift, word, Direction::Forward);
                    st.blink_start = now;
                }
                Key::Home => {
                    if shift && st.anchor.is_none() {
                        st.anchor = Some(st.cursor);
                    } else if !shift {
                        st.anchor = None;
                    }
                    st.cursor = 0;
                    st.blink_start = now;
                }
                Key::End => {
                    if shift && st.anchor.is_none() {
                        st.anchor = Some(st.cursor);
                    } else if !shift {
                        st.anchor = None;
                    }
                    st.cursor = text.len();
                    st.blink_start = now;
                }
                Key::Enter => submitted = true,
                Key::Escape => cancelled = true,
                Key::Tab => {} // focus traversal is global
                _ => {}
            }
            // Ctrl+A / Ctrl+C / Ctrl+X / Ctrl+V.
            if command {
                match key.key {
                    Key::Char('a' | 'A') => {
                        st.anchor = Some(0);
                        st.cursor = text.len();
                        st.blink_start = now;
                    }
                    Key::Char('c' | 'C') => {
                        if let Some((s, e)) = selection_range(text, st.cursor, st.anchor) {
                            let selected = text[s..e].to_string();
                            self.set_clipboard_text(&selected);
                        }
                    }
                    Key::Char('x' | 'X') => {
                        if let Some((s, e)) = selection_range(text, st.cursor, st.anchor) {
                            let selected = text[s..e].to_string();
                            self.set_clipboard_text(&selected);
                            text.replace_range(s..e, "");
                            st.cursor = s;
                            st.anchor = None;
                            changed = true;
                        }
                    }
                    Key::Char('v' | 'V') => {
                        if let Some(raw) = self.clipboard_text() {
                            let (paste, truncated) = paste_text(&raw);
                            if !paste.is_empty() {
                                let (s, e) = selection_range(text, st.cursor, st.anchor)
                                    .unwrap_or((st.cursor, st.cursor));
                                text.replace_range(s..e, &paste);
                                st.cursor = s + paste.len();
                                st.anchor = None;
                                st.blink_start = now;
                                changed = true;
                            }
                            if truncated {
                                // Do not silently drop the tail of a paste.
                                self.toast_info("Pasted text was truncated to 64 KiB.");
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        (changed, submitted, cancelled)
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// Sanitize clipboard text for one paste: strip control characters and cap the
/// result at [`MAX_PASTE_BYTES`], stopping on a UTF-8 char boundary.
///
/// Returns the text to insert and whether the cap truncated it (dropping
/// control characters is not truncation). Scanning stops at the cap, so a
/// multi-megabyte clipboard is never copied into the field or fully shaped.
pub(super) fn paste_text(raw: &str) -> (String, bool) {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_control() {
            continue;
        }
        if out.len() + ch.len_utf8() > MAX_PASTE_BYTES {
            return (out, true);
        }
        out.push(ch);
    }
    (out, false)
}

pub(super) fn floor_boundary(text: &str, mut i: usize) -> usize {
    if i >= text.len() {
        return text.len();
    }
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn prev_boundary(text: &str, i: usize) -> usize {
    let mut i = floor_boundary(text, i.min(text.len()));
    if i == 0 {
        return 0;
    }
    i -= 1;
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_boundary(text: &str, i: usize) -> usize {
    let mut i = floor_boundary(text, i.min(text.len()));
    if i >= text.len() {
        return text.len();
    }
    i += 1;
    while i < text.len() && !text.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Which way an arrow key moves the caret.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Back,
    Forward,
}

/// The caret position after one Left/Right press, updating the selection
/// anchor.
///
/// * With Shift the selection *extends*: the anchor is planted at the caret the
///   first time and then stays put while the caret keeps stepping one boundary
///   per press (so a selection can also shrink back through its anchor).
/// * Without Shift an existing selection collapses to its near edge (Left →
///   start, Right → end) without also stepping; with no selection the caret
///   moves one boundary.
/// * With the word modifier ([`word_modifier`]) a step is a whole word instead
///   of one character.
fn move_caret(
    text: &str,
    st: &mut TextEditState,
    shift: bool,
    word: bool,
    direction: Direction,
) -> usize {
    let step = |from: usize| match (direction, word) {
        (Direction::Back, false) => prev_boundary(text, from),
        (Direction::Forward, false) => next_boundary(text, from),
        (Direction::Back, true) => prev_word_boundary(text, from),
        (Direction::Forward, true) => next_word_boundary(text, from),
    };
    if shift {
        if st.anchor.is_none() {
            st.anchor = Some(st.cursor);
        }
        return step(st.cursor);
    }
    let selection = selection_range(text, st.cursor, st.anchor);
    st.anchor = None;
    match (selection, direction) {
        (Some((start, _)), Direction::Back) => start,
        (Some((_, end)), Direction::Forward) => end,
        (None, _) => step(st.cursor),
    }
}

/// `(start, end)` of the selection if there is one, else `None`.
pub(super) fn selection_range(
    text: &str,
    cursor: usize,
    anchor: Option<usize>,
) -> Option<(usize, usize)> {
    let anchor = anchor?;
    let cursor = floor_boundary(text, cursor.min(text.len()));
    let anchor = floor_boundary(text, anchor.min(text.len()));
    if cursor == anchor {
        return None;
    }
    Some((cursor.min(anchor), cursor.max(anchor)))
}

/// Whether the held modifiers ask for word-wise movement/deletion: Ctrl on
/// Windows and Linux, Option on macOS (where Ctrl+arrow belongs to the system).
pub(super) fn word_modifier(modifiers: crate::ui::Modifiers, macos: bool) -> bool {
    if macos {
        modifiers.alt
    } else {
        modifiers.ctrl
    }
}

/// What double-click selection and word-wise movement treat as part of a word.
fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '-'
}

/// The caret position one word back from `i`: over any separators before the
/// caret, then to the start of the word before them.
pub(super) fn prev_word_boundary(text: &str, i: usize) -> usize {
    let i = floor_boundary(text, i);
    let mut at = i;
    let mut in_word = false;
    for (idx, ch) in text[..i].char_indices().rev() {
        if is_word_char(ch) {
            in_word = true;
        } else if in_word {
            break;
        }
        at = idx;
    }
    at
}

/// The caret position one word forward from `i`: over any separators after the
/// caret, then to the end of the word after them.
pub(super) fn next_word_boundary(text: &str, i: usize) -> usize {
    let i = floor_boundary(text, i);
    let mut at = i;
    let mut in_word = false;
    for (idx, ch) in text[i..].char_indices() {
        if is_word_char(ch) {
            in_word = true;
        } else if in_word {
            break;
        }
        at = i + idx + ch.len_utf8();
    }
    at
}

pub(super) fn word_start(text: &str, i: usize) -> usize {
    let i = floor_boundary(text, i);
    let mut start = i;
    for (idx, ch) in text[..i].char_indices().rev() {
        if !is_word_char(ch) {
            break;
        }
        start = idx;
    }
    start
}

pub(super) fn word_end(text: &str, i: usize) -> usize {
    let i = floor_boundary(text, i);
    let mut end = i;
    for (idx, ch) in text[i..].char_indices() {
        if !is_word_char(ch) {
            break;
        }
        end = i + idx + ch.len_utf8();
    }
    end
}
