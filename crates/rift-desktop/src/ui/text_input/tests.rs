//! Unit tests for the split text-input module.

use super::edit::{
    next_word_boundary, paste_text, prev_word_boundary, word_modifier, MAX_PASTE_BYTES,
};
use super::state::TextEditState;
use super::*;
use crate::ui::clipboard::MemoryClipboard;
use crate::ui::{InputState, Key, KeyInput, Modifiers};

fn paste_frame(ui: &mut Ui, id: Id, text: &mut String, paste: &str) {
    let clipboard = MemoryClipboard::new();
    clipboard.set(paste);
    ui.set_clipboard(Box::new(clipboard));

    let viewport = Rect::new(0.0, 0.0, 400.0, 80.0);
    let mut input = InputState {
        viewport,
        scale_factor: 1.0,
        time: 0.016,
        delta_time: 1.0 / 60.0,
        mouse_in_window: true,
        ..InputState::default()
    };
    input.modifiers = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    input.keys = vec![KeyInput {
        key: Key::Char('v'),
        pressed: true,
        repeat: false,
        modifiers: input.modifiers,
    }];
    let style = TextInputStyle::default_theme(&ui.theme().clone());
    ui.begin_frame(input, viewport);
    let _ = ui.text_input(
        Rect::new(10.0, 10.0, 300.0, 33.0),
        id,
        text,
        "Placeholder",
        &style,
    );
    let _ = ui.end_frame();
}

/// Clicks land where the text is drawn: the invisible half of "❤️" has no width,
/// and counting one put every click after it a letter too far left.
#[test]
fn a_click_after_an_invisible_character_lands_where_the_text_is_drawn() {
    let mut ui = Ui::new();
    let mut style = TextStyle::new(14.0, Weight::Regular, Color::WHITE);
    for spacing in [0.0, 1.5] {
        style.letter_spacing = spacing;
        let text = "\u{2764}\u{FE0F}abc";
        for (idx, _) in text.char_indices().filter(|(_, ch)| *ch != '\u{FE0F}') {
            let mut x = ui.text_width(&text[..idx], &style);
            if idx > 0 {
                x += spacing;
            }
            assert_eq!(ui.caret_from_x(text, &style, x), idx, "spacing {spacing}");
        }
        // A click just past the heart goes after the selector, never between.
        let heart = ui.text_width("\u{2764}", &style);
        assert_eq!(ui.caret_from_x("\u{2764}\u{FE0F}", &style, heart), 6);
    }
}

/// Replacing a long value with a short one must bring the text back into view:
/// the field kept the long value's scroll offset and looked empty.
#[test]
fn a_field_scrolls_back_when_its_text_shrinks() {
    let mut ui = Ui::new();
    let id = Id::from_str("shrink/input");
    ui.request_focus(id);
    let mut text = String::new();
    paste_frame(&mut ui, id, &mut text, &"long ".repeat(60));
    let scrolled = ui.text_edits.get(&id).expect("state").scroll_x;
    assert!(scrolled > 0.0, "precondition: the long text scrolled");

    text.clear();
    paste_frame(&mut ui, id, &mut text, "a");
    assert_eq!(text, "a");
    assert_eq!(ui.text_edits.get(&id).expect("state").scroll_x, 0.0);
}

/// A multi-megabyte Ctrl+V must not be inserted wholesale: the widget caps
/// it at [`MAX_PASTE_BYTES`] and cuts on a UTF-8 char boundary.
#[test]
fn paste_through_the_text_input_is_capped_on_a_char_boundary() {
    let mut ui = Ui::new();
    let id = Id::from_str("paste-cap/input");
    ui.request_focus(id);
    // Three times the cap of a 2-byte char.
    let huge = "é".repeat(MAX_PASTE_BYTES * 3 / 2);
    let mut text = String::new();
    paste_frame(&mut ui, id, &mut text, &huge);

    assert!(
        text.len() <= MAX_PASTE_BYTES,
        "paste must be bounded, got {} bytes",
        text.len()
    );
    assert!(text.is_char_boundary(text.len()), "cut splits a char");
    assert!(
        text.chars().all(|ch| ch == 'é'),
        "text is still valid UTF-8"
    );
    assert_eq!(text.len(), MAX_PASTE_BYTES, "2-byte chars fit exactly");
    assert_eq!(text.chars().count(), MAX_PASTE_BYTES / 2);
}

#[test]
fn push_ime_text_strips_control_characters_and_keeps_multibyte_text() {
    let mut input = InputState::default();

    // A CJK composition commit with an embedded control/NUL byte: only the
    // visible characters are appended.
    push_ime_text(&mut input, "日本語\u{0000}\n한국어");
    assert_eq!(input.text, "日本語한국어");

    // Appends (does not replace) and keeps astral-plane characters intact.
    push_ime_text(&mut input, "🎵é");
    assert_eq!(input.text, "日本語한국어🎵é");

    // A commit that is only control characters (e.g. Enter sanitized by the
    // IME) appends nothing.
    push_ime_text(&mut input, "\r\t\u{0007}");
    assert_eq!(input.text, "日本語한국어🎵é");
}

#[test]
fn paste_helper_trims_control_bytes_and_never_splits_a_char() {
    // One byte short of the cap, then 2-byte chars: none of them fit.
    let raw = format!("{}{}", "a".repeat(MAX_PASTE_BYTES - 1), "ééé");
    let (out, truncated) = paste_text(&raw);
    assert!(truncated);
    assert_eq!(out.len(), MAX_PASTE_BYTES - 1);
    assert!(out.is_char_boundary(out.len()));

    // Control characters are dropped and do not count toward the cap.
    let (out, truncated) = paste_text("a\nb\0c");
    assert_eq!(out, "abc");
    assert!(!truncated);

    // Exactly the cap fits without truncation.
    let exact = "a".repeat(MAX_PASTE_BYTES);
    let (out, truncated) = paste_text(&exact);
    assert_eq!(out.len(), MAX_PASTE_BYTES);
    assert!(!truncated);
}

const FIELD: Rect = Rect {
    x: 10.0,
    y: 10.0,
    w: 300.0,
    h: 33.0,
};

fn base_input(time: f64) -> InputState {
    InputState {
        viewport: Rect::new(0.0, 0.0, 400.0, 80.0),
        scale_factor: 1.0,
        time,
        delta_time: 1.0 / 60.0,
        mouse_in_window: true,
        ..InputState::default()
    }
}

/// Run one keyboard-only editing step against a detached state.
fn key_step(ui: &mut Ui, st: &mut TextEditState, text: &mut String, key: Key, shift: bool) {
    let mut input = base_input(0.016);
    input.modifiers = Modifiers {
        shift,
        ..Modifiers::default()
    };
    input.keys = vec![KeyInput {
        key,
        pressed: true,
        repeat: false,
        modifiers: input.modifiers,
    }];
    let viewport = input.viewport;
    ui.begin_frame(input, viewport);
    let _ = ui.edit_text(st, text);
    let _ = ui.end_frame();
}

fn caret_state(cursor: usize) -> TextEditState {
    TextEditState {
        cursor,
        ..TextEditState::default()
    }
}

/// Shift+Left keeps extending one character per press; it used to jump the
/// caret onto the anchor on the second press and collapse the selection.
#[test]
fn shift_arrows_extend_the_selection_one_character_per_press() {
    let mut ui = Ui::new();
    let mut text = "abcdef".to_owned();
    let mut st = caret_state(6);
    for expected in [5, 4, 3] {
        key_step(&mut ui, &mut st, &mut text, Key::Left, true);
        assert_eq!(st.cursor, expected);
        assert_eq!(st.anchor, Some(6), "the anchor stays where it was planted");
    }
    // Shift+Right shrinks it back through the same positions.
    key_step(&mut ui, &mut st, &mut text, Key::Right, true);
    assert_eq!((st.cursor, st.anchor), (4, Some(6)));

    // After Shift+Home the selection still extends/shrinks with the arrows.
    let mut st = caret_state(3);
    key_step(&mut ui, &mut st, &mut text, Key::Home, true);
    assert_eq!((st.cursor, st.anchor), (0, Some(3)));
    key_step(&mut ui, &mut st, &mut text, Key::Right, true);
    assert_eq!((st.cursor, st.anchor), (1, Some(3)));
}

/// A plain arrow collapses a selection to its near edge without also stepping,
/// and moves one character when there is no selection.
#[test]
fn plain_arrows_collapse_a_selection_to_its_edge() {
    let mut ui = Ui::new();
    let mut text = "abcdef".to_owned();

    let mut st = TextEditState {
        cursor: 5,
        anchor: Some(2),
        ..TextEditState::default()
    };
    key_step(&mut ui, &mut st, &mut text, Key::Left, false);
    assert_eq!((st.cursor, st.anchor), (2, None));

    let mut st = TextEditState {
        cursor: 2,
        anchor: Some(5),
        ..TextEditState::default()
    };
    key_step(&mut ui, &mut st, &mut text, Key::Right, false);
    assert_eq!((st.cursor, st.anchor), (5, None));

    let mut st = caret_state(3);
    key_step(&mut ui, &mut st, &mut text, Key::Left, false);
    assert_eq!((st.cursor, st.anchor), (2, None));
    key_step(&mut ui, &mut st, &mut text, Key::Right, false);
    assert_eq!((st.cursor, st.anchor), (3, None));

    // Multi-byte characters move by whole chars.
    let mut text = "aé😀".to_owned();
    let mut st = caret_state(text.len());
    key_step(&mut ui, &mut st, &mut text, Key::Left, true);
    assert_eq!(st.cursor, 3);
    key_step(&mut ui, &mut st, &mut text, Key::Left, true);
    assert_eq!(st.cursor, 1);
}

/// Run one editing step with explicit modifiers.
fn key_step_with(
    ui: &mut Ui,
    st: &mut TextEditState,
    text: &mut String,
    key: Key,
    modifiers: Modifiers,
) {
    let mut input = base_input(0.016);
    input.modifiers = modifiers;
    input.keys = vec![KeyInput {
        key,
        pressed: true,
        repeat: false,
        modifiers,
    }];
    let viewport = input.viewport;
    ui.begin_frame(input, viewport);
    let _ = ui.edit_text(st, text);
    let _ = ui.end_frame();
}

/// The word modifier moves and deletes a word at a time (Ctrl on Windows and
/// Linux, Option on macOS), and still combines with Shift to select.
#[test]
fn the_word_modifier_moves_and_deletes_by_word() {
    let text = "foo bar-baz  qux";
    assert_eq!(prev_word_boundary(text, text.len()), 13);
    assert_eq!(prev_word_boundary(text, 13), 4, "separators, then the word");
    assert_eq!(prev_word_boundary(text, 4), 0);
    assert_eq!(prev_word_boundary(text, 0), 0);
    assert_eq!(next_word_boundary(text, 0), 3);
    assert_eq!(
        next_word_boundary(text, 3),
        11,
        "a hyphenated word is one word"
    );
    assert_eq!(next_word_boundary(text, 11), text.len());
    assert_eq!(next_word_boundary(text, text.len()), text.len());
    // Multi-byte words stay on character boundaries.
    let accented = "caf\u{e9} na\u{ef}ve";
    assert_eq!(next_word_boundary(accented, 0), 5);
    assert_eq!(prev_word_boundary(accented, accented.len()), 6);

    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    let alt = Modifiers {
        alt: true,
        ..Modifiers::default()
    };
    assert!(word_modifier(ctrl, false) && !word_modifier(alt, false));
    assert!(word_modifier(alt, true) && !word_modifier(ctrl, true));

    // Through the editor, with this platform's word modifier.
    let word = if cfg!(target_os = "macos") { alt } else { ctrl };
    let mut ui = Ui::new();
    let mut text = "foo bar baz".to_owned();
    let mut st = caret_state(text.len());
    key_step_with(&mut ui, &mut st, &mut text, Key::Left, word);
    assert_eq!((st.cursor, st.anchor), (8, None));
    let word_shift = Modifiers {
        shift: true,
        ..word
    };
    key_step_with(&mut ui, &mut st, &mut text, Key::Left, word_shift);
    assert_eq!(
        (st.cursor, st.anchor),
        (4, Some(8)),
        "Shift extends by a word"
    );

    let mut st = caret_state(text.len());
    key_step_with(&mut ui, &mut st, &mut text, Key::Backspace, word);
    assert_eq!(text, "foo bar ");
    assert_eq!(st.cursor, 8);
    let mut st = caret_state(0);
    key_step_with(&mut ui, &mut st, &mut text, Key::Delete, word);
    assert_eq!(text, " bar ");
}

/// The left button's state for one simulated frame.
#[derive(Clone, Copy)]
enum Button {
    Press,
    Held,
    Release,
}

/// One pointer frame over the field at `(time, x)`; returns the retained edit
/// state after it.
fn pointer_frame(
    ui: &mut Ui,
    id: Id,
    text: &mut String,
    (time, x): (f64, f32),
    button: Button,
    shift: bool,
) -> TextEditState {
    let mut input = base_input(time);
    input.mouse_pos = (x, FIELD.y + FIELD.h * 0.5);
    input.mouse_left_down = matches!(button, Button::Press | Button::Held);
    input.mouse_left_pressed = matches!(button, Button::Press);
    input.mouse_left_released = matches!(button, Button::Release);
    input.modifiers = Modifiers {
        shift,
        ..Modifiers::default()
    };
    let viewport = input.viewport;
    let style = TextInputStyle::default_theme(&ui.theme().clone());
    ui.begin_frame(input, viewport);
    let _ = ui.text_input(FIELD, id, text, "", &style);
    let _ = ui.end_frame();
    ui.text_edits
        .get(&id)
        .copied()
        .expect("retained edit state")
}

/// A double-click selects the word under the pointer, and the selection
/// survives the frames where the button is still held without moving.
#[test]
fn a_double_click_word_selection_survives_the_held_button() {
    let mut ui = Ui::new();
    let id = Id::from_str("dbl/input");
    let mut text = "hello world".to_owned();
    // Somewhere inside "hello".
    let x = FIELD.x + 30.0;
    pointer_frame(&mut ui, id, &mut text, (0.00, x), Button::Press, false);
    pointer_frame(&mut ui, id, &mut text, (0.05, x), Button::Release, false);
    let st = pointer_frame(&mut ui, id, &mut text, (0.10, x), Button::Press, false);
    assert_eq!((st.anchor, st.cursor), (Some(0), 5), "word selected");
    let st = pointer_frame(&mut ui, id, &mut text, (0.12, x), Button::Held, false);
    assert_eq!(
        (st.anchor, st.cursor),
        (Some(0), 5),
        "holding the button must not cut the selection back to the click point"
    );
    let st = pointer_frame(&mut ui, id, &mut text, (0.14, x), Button::Release, false);
    assert_eq!((st.anchor, st.cursor), (Some(0), 5));
}

/// Shift+click extends the selection from the caret; a press-drag still
/// selects from the press point.
#[test]
fn shift_click_and_drag_select_from_the_caret() {
    let mut ui = Ui::new();
    let id = Id::from_str("shift-click/input");
    let mut text = "hello world".to_owned();
    let left = FIELD.x + 1.0;
    let far = FIELD.right() - 4.0;

    // Plain click at the very start: caret 0, no selection.
    pointer_frame(&mut ui, id, &mut text, (0.0, left), Button::Press, false);
    let st = pointer_frame(&mut ui, id, &mut text, (0.05, left), Button::Release, false);
    assert_eq!((st.anchor, st.cursor), (None, 0));

    // Shift+click past the end (well after the double-click window).
    pointer_frame(&mut ui, id, &mut text, (1.0, far), Button::Press, true);
    let st = pointer_frame(&mut ui, id, &mut text, (1.05, far), Button::Release, true);
    assert_eq!((st.anchor, st.cursor), (Some(0), text.len()));

    // Press at the start and drag to the end selects everything.
    pointer_frame(&mut ui, id, &mut text, (3.0, left), Button::Press, false);
    let st = pointer_frame(&mut ui, id, &mut text, (3.05, far), Button::Held, false);
    assert_eq!((st.anchor, st.cursor), (Some(0), text.len()));
}

/// A click on the left half of the last character puts the caret before it.
#[test]
fn a_click_on_the_left_half_of_the_last_character_lands_before_it() {
    let mut ui = Ui::new();
    let style = TextInputStyle::default_theme(&ui.theme().clone());
    let text = "abW";
    let before = ui.text_width("ab", &style.text);
    let full = ui.text_width(text, &style.text);
    let quarter = before + (full - before) * 0.25;
    let three_quarters = before + (full - before) * 0.75;
    assert_eq!(ui.caret_from_x(text, &style.text, quarter), 2);
    assert_eq!(ui.caret_from_x(text, &style.text, three_quarters), 3);
    assert_eq!(ui.caret_from_x(text, &style.text, full + 50.0), 3);
}
