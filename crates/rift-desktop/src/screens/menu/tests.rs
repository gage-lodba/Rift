//! Menu behaviour tests: item/entry builders, submenu cap, and scripted
//! open/click/outside/Escape sequences through the real layer.

use super::lock_for_tests as lock;
use super::*;

use crate::screens::cards;
use crate::state::Action;
use crate::text::Weight;
use crate::ui::{Icon, Id, Rect, Ui};

#[test]
fn item_builders_set_state() {
    let plain = Item::new("Play next", Some(Icon::SkipNext));
    assert!(plain.enabled);
    assert!(!plain.danger);
    let danger = Item::new("Delete", Some(Icon::Delete)).danger();
    assert!(danger.danger);
    let inert = Item::new("Downloading…", None).disabled();
    assert!(!inert.enabled);
    let shortcut = Item::new("Play", None).shortcut("Space");
    assert_eq!(shortcut.shortcut.as_deref(), Some("Space"));
}

#[test]
fn submenu_visible_rows_cap_at_200px() {
    assert_eq!(SUBMENU_MAX_VISIBLE, 6);
    assert!(SUBMENU_MAX_VISIBLE as f32 * MENU_ITEM_HEIGHT <= 200.0);
}

#[test]
fn entry_helpers_keep_the_action() {
    let entry = Entry::item(
        Item::new("Go to artist", None),
        Action::OpenArtist("a".into()),
    );
    match entry {
        Entry::Item { item, action } => {
            assert!(item.enabled);
            assert!(matches!(action, Some(Action::OpenArtist(id)) if id == "a"));
        }
        _ => panic!("expected item"),
    }
    match Entry::inert(Item::new("Downloading…", None)) {
        Entry::Item { item, action } => {
            assert!(!item.enabled);
            assert!(action.is_none());
        }
        _ => panic!("expected inert item"),
    }
}

fn frame(ui: &mut Ui, time: f64, mouse: (f32, f32), pressed: bool, released: bool) {
    let viewport = Rect::new(0.0, 0.0, 1160.0, 740.0);
    let input = crate::ui::InputState {
        viewport,
        mouse_pos: mouse,
        mouse_in_window: true,
        mouse_left_pressed: pressed,
        mouse_left_down: pressed,
        mouse_left_released: released,
        time,
        ..Default::default()
    };
    ui.begin_frame(input, viewport);
}

/// A click on a menu item pushes exactly the entry's action and closes.
#[test]
fn one_item_click_pushes_exactly_one_action() {
    let _guard = lock();
    let mut ui = Ui::new();
    let viewport = Rect::new(0.0, 0.0, 1160.0, 740.0);
    let anchor = Rect::new(100.0, 100.0, 28.0, 28.0);
    let label = "Go to artist";
    let id = Id::from_str("test-menu");
    let entries = vec![Entry::item(
        Item::new(label, Some(Icon::SkipNext)),
        Action::OpenArtist("artist-1".into()),
    )];

    // Frame 1: open the menu (records entries, no paint yet).
    frame(&mut ui, 1.0, (0.0, 0.0), false, false);
    open(&mut ui, id, anchor, entries);
    let mut actions = Vec::new();
    assert!(layer(&mut ui, &mut actions), "menu layer draws while open");
    let _ = ui.end_frame();
    assert!(actions.is_empty());

    // Derive the menu item's rect from the popup placement rules.
    let content_w = {
        let theme = ui.theme().clone();
        let style = cards::style(13.0, Weight::Regular, theme.text);
        MENU_MIN_CONTENT_WIDTH.max(10.0 + 26.0 + ui.text_width(label, &style) + 10.0)
    };
    let outer_w = (content_w + 10.0).max(80.0);
    let outer_h = MENU_ITEM_HEIGHT + 10.0;
    let mut x = anchor.right() - outer_w;
    x = x.clamp(8.0, (viewport.right() - outer_w - 8.0).max(8.0));
    let menu_rect = Rect::new(x, anchor.bottom() + 4.0, outer_w, outer_h);
    let item_center = (
        menu_rect.x + 5.0 + content_w * 0.5,
        menu_rect.y + 5.0 + MENU_ITEM_HEIGHT * 0.5,
    );

    // Frame 2: press on the item.
    frame(&mut ui, 2.0, item_center, true, false);
    let mut actions = Vec::new();
    assert!(layer(&mut ui, &mut actions));
    let _ = ui.end_frame();
    assert!(actions.is_empty(), "press alone must not activate");

    // Frame 3: release on the item → exactly one action, menu closes.
    frame(&mut ui, 3.0, item_center, false, true);
    let mut actions = Vec::new();
    let _ = layer(&mut ui, &mut actions);
    let _ = ui.end_frame();
    assert_eq!(actions.len(), 1, "expected exactly one action");
    assert!(matches!(&actions[0], Action::OpenArtist(id) if id == "artist-1"));
    assert!(open_id().is_none(), "menu closes after activating an item");
    assert!(is_open(), "the rest of the activating frame stays consumed");

    // Frame 4: nothing open any more.
    frame(&mut ui, 4.0, item_center, false, false);
    let mut actions = Vec::new();
    assert!(!layer(&mut ui, &mut actions));
    let _ = ui.end_frame();
    assert!(actions.is_empty());
    assert!(!is_open());
}

/// A submenu with more options than fit must scroll: the options past the
/// sixth (e.g. the seventh playlist in "Add to playlist") have to be reachable.
#[test]
fn a_long_submenu_scrolls_to_reach_every_option() {
    let _guard = lock();
    let mut ui = Ui::new();
    let viewport = Rect::new(0.0, 0.0, 1160.0, 740.0);
    // An anchor at the left edge: the right-aligned card clamps to x = 8.
    let anchor = Rect::new(0.0, 100.0, 28.0, 28.0);
    let id = Id::from_str("test-submenu");
    let count = SUBMENU_MAX_VISIBLE + 3;
    let options: Vec<(String, Action)> = (0..count)
        .map(|i| (format!("Playlist {i}"), Action::OpenArtist(format!("p{i}"))))
        .collect();
    let entries = vec![Entry::Sub {
        icon: Some(Icon::Add),
        label: "Add to playlist".into(),
        enabled: true,
        options,
    }];

    let step = |ui: &mut Ui, time: f64, mouse: (f32, f32), button: (bool, bool), wheel: f32| {
        let input = crate::ui::InputState {
            viewport,
            mouse_pos: mouse,
            mouse_in_window: true,
            mouse_left_pressed: button.0,
            mouse_left_down: button.0,
            mouse_left_released: button.1,
            scroll: (0.0, wheel),
            time,
            ..Default::default()
        };
        ui.begin_frame(input, viewport);
        let mut actions = Vec::new();
        let _ = layer(ui, &mut actions);
        let _ = ui.end_frame();
        actions
    };

    frame(&mut ui, 1.0, (0.0, 0.0), false, false);
    open(&mut ui, id, anchor, entries);
    let mut actions = Vec::new();
    assert!(layer(&mut ui, &mut actions));
    let _ = ui.end_frame();

    // Card content starts 5 px inside the card at (8, anchor.bottom() + 4).
    let content_x = 8.0 + 5.0;
    let content_y = anchor.bottom() + 4.0 + 5.0;
    let x = content_x + 20.0;
    let sub_row = (x, content_y + MENU_ITEM_HEIGHT * 0.5);
    let option_row = |visible_index: usize| {
        (
            x,
            content_y + MENU_ITEM_HEIGHT * (1.5 + visible_index as f32),
        )
    };

    // Expand the submenu.
    assert!(step(&mut ui, 2.0, sub_row, (true, false), 0.0).is_empty());
    assert!(step(&mut ui, 3.0, sub_row, (false, true), 0.0).is_empty());

    // Wheel far past the end over the options: the list clamps at its bottom,
    // so the last visible row is the last option.
    let last_visible = option_row(SUBMENU_MAX_VISIBLE - 1);
    assert!(step(&mut ui, 4.0, last_visible, (false, false), -10_000.0).is_empty());
    assert!(step(&mut ui, 5.0, last_visible, (true, false), 0.0).is_empty());
    let actions = step(&mut ui, 6.0, last_visible, (false, true), 0.0);
    let expected = format!("p{}", count - 1);
    assert!(
        matches!(actions.as_slice(), [Action::OpenArtist(id)] if *id == expected),
        "the last option is reachable after scrolling: {actions:?}"
    );
    assert!(open_id().is_none());
    // Leave no consumed-frame state behind for the next test.
    let _ = step(&mut ui, 7.0, (0.0, 0.0), (false, false), 0.0);
}

/// The same options with the keyboard: Down must go past the last visible one,
/// scroll to follow, and activate it; Up must come all the way back.
#[test]
fn the_arrow_keys_reach_every_option_of_a_long_submenu() {
    use crate::ui::{InputState, Key, KeyInput, Modifiers};

    let _guard = lock();
    let mut ui = Ui::new();
    let viewport = Rect::new(0.0, 0.0, 1160.0, 740.0);
    let id = Id::from_str("test-submenu-keys");
    let count = SUBMENU_MAX_VISIBLE + 3;
    let options = (0..count)
        .map(|i| (format!("Playlist {i}"), Action::OpenArtist(format!("p{i}"))))
        .collect();
    let mut time = 1.0;
    let mut press = |ui: &mut Ui, key: Option<Key>| {
        time += 0.1;
        let input = InputState {
            viewport,
            time,
            keys: key
                .map(|key| KeyInput {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::default(),
                })
                .into_iter()
                .collect(),
            ..Default::default()
        };
        ui.begin_frame(input, viewport);
        let mut actions = Vec::new();
        let _ = layer(ui, &mut actions);
        let _ = ui.end_frame();
        actions
    };

    press(&mut ui, None);
    open(
        &mut ui,
        id,
        Rect::new(0.0, 100.0, 28.0, 28.0),
        vec![Entry::Sub {
            icon: Some(Icon::Add),
            label: "Add to playlist".into(),
            enabled: true,
            options,
        }],
    );
    press(&mut ui, None);
    assert!(press(&mut ui, Some(Key::Enter)).is_empty(), "expands");
    press(&mut ui, None);

    let entry_id = id.with(("entry", 0u64));
    let scroll = super::state::options_scroll_id(id, 0);
    for oi in 0..count {
        assert!(press(&mut ui, Some(Key::Down)).is_empty());
        assert_eq!(ui.focused_id(), Some(entry_id.with(oi as u64)));
    }
    let bottom = (count - SUBMENU_MAX_VISIBLE) as f32 * MENU_ITEM_HEIGHT;
    assert_eq!(ui.scroll_offset(scroll), bottom);
    for _ in 0..count {
        press(&mut ui, Some(Key::Up));
    }
    assert_eq!(ui.focused_id(), Some(entry_id), "back on the submenu row");
    assert_eq!(ui.scroll_offset(scroll), 0.0);

    press(&mut ui, Some(Key::End));
    // The wheel scrolled the focused option out of view: Enter still means it.
    ui.set_scroll_offset(scroll, 0.0);
    press(&mut ui, None);
    assert_eq!(
        ui.scroll_offset(scroll),
        0.0,
        "the wheel's position is kept"
    );
    let actions = press(&mut ui, Some(Key::Enter));
    let expected = format!("p{}", count - 1);
    assert!(
        matches!(actions.as_slice(), [Action::OpenArtist(id)] if *id == expected),
        "the last option is activated: {actions:?}"
    );
    press(&mut ui, None);
}

/// Escape closes the open menu without dispatching anything.
#[test]
fn escape_closes_the_menu_without_emitting() {
    let _guard = lock();
    let mut ui = Ui::new();
    let viewport = Rect::new(0.0, 0.0, 1160.0, 740.0);
    let id = Id::from_str("test-menu-escape");
    frame(&mut ui, 1.0, (0.0, 0.0), false, false);
    open(
        &mut ui,
        id,
        Rect::new(100.0, 100.0, 28.0, 28.0),
        vec![Entry::inert(Item::new("Inert", None))],
    );
    let mut actions = Vec::new();
    let _ = layer(&mut ui, &mut actions);
    let _ = ui.end_frame();

    // Frame with Escape.
    ui.begin_frame(
        crate::ui::InputState {
            viewport,
            time: 2.0,
            keys: vec![crate::ui::KeyInput {
                key: crate::ui::Key::Escape,
                pressed: true,
                repeat: false,
                modifiers: crate::ui::Modifiers::default(),
            }],
            ..Default::default()
        },
        viewport,
    );
    let mut actions = Vec::new();
    assert!(!layer(&mut ui, &mut actions), "menu closed by Escape");
    let _ = ui.end_frame();
    assert!(actions.is_empty());
    assert!(!is_open());
}

/// A press outside the menu closes it and is marked as consumed for the
/// frame, so content drawn later does not also act on the click.
#[test]
fn outside_press_closes_and_consumes_the_frame() {
    let _guard = lock();
    let mut ui = Ui::new();
    let anchor = Rect::new(300.0, 300.0, 28.0, 28.0);
    let id = Id::from_str("test-menu-outside");
    frame(&mut ui, 1.0, (0.0, 0.0), false, false);
    open(
        &mut ui,
        id,
        anchor,
        vec![Entry::inert(Item::new("Inert", None))],
    );
    let mut actions = Vec::new();
    let _ = layer(&mut ui, &mut actions);
    let _ = ui.end_frame();
    assert!(is_open());

    // Press far away from the popup.
    frame(&mut ui, 2.0, (900.0, 200.0), true, false);
    let mut actions = Vec::new();
    let _ = layer(&mut ui, &mut actions);
    assert!(open_id().is_none(), "outside press closed the menu");
    // Content drawn later this frame must see the click as consumed.
    assert!(is_open(), "is_open stays true for the rest of the frame");
    let _ = ui.end_frame();
    assert!(actions.is_empty());

    // Next frame: the layer resets the flag and reports nothing open.
    frame(&mut ui, 3.0, (0.0, 0.0), false, false);
    assert!(!layer(&mut ui, &mut Vec::new()));
    let _ = ui.end_frame();
    assert!(!is_open());
}

/// Regression for the dismissing click leaking into the content: the press that
/// closes the menu belongs to the menu, so the control under the pointer must
/// not latch it and must not fire on the following release. A fresh gesture
/// after the release frame works normally.
///
/// The old code only covered the press frame (`outside_press_closes_and_
/// consumes_the_frame`): the row under the pointer called `ui.track_row` (which
/// interacts before it checks `menu::is_open()`), latched `active` on the press,
/// and fired on the release frame when the menu was already closed.
#[test]
fn dismissing_an_open_menu_does_not_activate_the_control_under_the_press() {
    let _guard = lock();
    let mut ui = Ui::new();
    let anchor = Rect::new(300.0, 100.0, 28.0, 28.0);
    let menu_id = Id::from_str("test-menu-dismiss-activation");
    frame(&mut ui, 1.0, (0.0, 0.0), false, false);
    open(
        &mut ui,
        menu_id,
        anchor,
        vec![Entry::inert(Item::new("Inert", None))],
    );
    let mut actions = Vec::new();
    let _ = layer(&mut ui, &mut actions);
    let _ = ui.end_frame();
    assert!(is_open());

    // A button under the pointer, far from the menu card. Production ordering:
    // the menu layer runs before the content, then the content draws.
    let target = Rect::new(820.0, 520.0, 160.0, 40.0);
    let target_id = Id::from_str("test/dismiss-target");
    let (tx, ty) = target.center();
    let mut clicks = 0;

    // Frame 2: outside press. It closes the menu and is *consumed*: the button
    // must not hover, latch the press or take focus.
    frame(&mut ui, 2.0, (tx, ty), true, false);
    let mut actions = Vec::new();
    assert!(
        !layer(&mut ui, &mut actions),
        "outside press closed the menu"
    );
    let resp = cards::secondary_button(&mut ui, target, target_id, "Under");
    assert!(
        !resp.hovered,
        "the dismissed gesture does not hover content"
    );
    assert!(
        !resp.pressed,
        "the dismissing press must not latch the button"
    );
    assert!(!resp.active);
    assert!(!resp.clicked);
    clicks += usize::from(resp.clicked);
    let _ = ui.end_frame();
    assert!(actions.is_empty());
    assert!(open_id().is_none());

    // Frame 3: release on the same point. The gesture still belongs to the
    // menu, so there is no click even though the menu closed last frame.
    frame(&mut ui, 3.0, (tx, ty), false, true);
    let mut actions = Vec::new();
    assert!(!layer(&mut ui, &mut actions));
    let resp = cards::secondary_button(&mut ui, target, target_id, "Under");
    assert!(
        !resp.clicked,
        "release after a dismissing press must not click the control"
    );
    assert!(
        !resp.hovered,
        "the consumed gesture stays inert through release"
    );
    clicks += usize::from(resp.clicked);
    let _ = ui.end_frame();
    assert_eq!(
        clicks, 0,
        "dismissing the menu must not activate the button"
    );
    assert!(actions.is_empty());

    // Frame 4: a fresh press+release now behaves like any other click.
    frame(&mut ui, 4.0, (tx, ty), true, false);
    let mut actions = Vec::new();
    assert!(!layer(&mut ui, &mut actions));
    let resp = cards::secondary_button(&mut ui, target, target_id, "Under");
    assert!(resp.hovered);
    assert!(resp.pressed, "the next gesture starts normally");
    let _ = ui.end_frame();

    // Frame 5: release over the button → exactly one click.
    frame(&mut ui, 5.0, (tx, ty), false, true);
    let mut actions = Vec::new();
    assert!(!layer(&mut ui, &mut actions));
    let resp = cards::secondary_button(&mut ui, target, target_id, "Under");
    assert!(resp.clicked, "a fresh press+release still clicks");
    assert!(!resp.keyboard_activated);
    clicks += usize::from(resp.clicked);
    let _ = ui.end_frame();
    assert_eq!(clicks, 1);
    assert!(actions.is_empty());
}

#[test]
fn opening_and_closing_tracks_state() {
    let _guard = lock();
    let mut ui = Ui::new();
    ui.begin_frame(
        crate::ui::InputState {
            viewport: Rect::new(0.0, 0.0, 1160.0, 740.0),
            ..Default::default()
        },
        Rect::new(0.0, 0.0, 1160.0, 740.0),
    );
    assert!(!is_open());
    open(
        &mut ui,
        Id::from_str("test-menu"),
        Rect::new(10.0, 10.0, 28.0, 28.0),
        vec![Entry::inert(Item::new("x", None))],
    );
    assert!(is_open());
    assert_eq!(open_id(), Some(Id::from_str("test-menu")));
    close(&mut ui);
    assert!(!is_open());
    let _ = ui.end_frame();
}

// ---------------------------------------------------------------- cursors

use crate::ui::{CursorShape, Sense};

/// Placement `Ui::popup` computes for a one-row menu anchored at `anchor`.
/// Mirrors the framework's anchor/clamp rules for the fixed 1160x740 viewport.
fn single_item_menu_rect(ui: &mut Ui, anchor: Rect, label: &str, has_icon: bool) -> Rect {
    let theme = ui.theme().clone();
    let style = cards::style(13.0, Weight::Regular, theme.text);
    let icon_w = if has_icon { 26.0 } else { 0.0 };
    let content_w = MENU_MIN_CONTENT_WIDTH.max(10.0 + icon_w + ui.text_width(label, &style) + 10.0);
    let outer_w = (content_w + 10.0).max(80.0);
    let outer_h = MENU_ITEM_HEIGHT + 10.0;
    let viewport = Rect::new(0.0, 0.0, 1160.0, 740.0);
    let x = (anchor.right() - outer_w).clamp(8.0, (viewport.right() - outer_w - 8.0).max(8.0));
    let y = anchor.bottom() + 4.0;
    Rect::new(x, y, outer_w, outer_h)
}

fn item_center(menu: Rect) -> (f32, f32) {
    (
        menu.x + 5.0 + (menu.w - 10.0) * 0.5,
        menu.y + 5.0 + MENU_ITEM_HEIGHT * 0.5,
    )
}

/// The menu card keeps the hand, but the inert area outside it (the menu's
/// "backdrop") requests the arrow even when clickable content under the pointer
/// raised it. This uses the **production ordering**: the root draws the menu
/// layer first (to consume the dismissing click), then the content, then pins
/// the backdrop cursor last.
#[test]
fn open_menu_backdrop_keeps_the_arrow_while_rows_show_the_hand() {
    let _guard = lock();
    let mut ui = Ui::new();
    let anchor = Rect::new(300.0, 100.0, 28.0, 28.0);
    let label = "Go to artist";
    let id = Id::from_str("test-menu-cursor-backdrop");
    frame(&mut ui, 1.0, (0.0, 0.0), false, false);
    open(
        &mut ui,
        id,
        anchor,
        vec![Entry::item(
            Item::new(label, Some(Icon::SkipNext)),
            Action::OpenArtist("artist-1".into()),
        )],
    );
    let mut actions = Vec::new();
    let _ = layer(&mut ui, &mut actions);
    let _ = ui.end_frame();
    assert!(is_open());
    let menu = single_item_menu_rect(&mut ui, anchor, label, true);

    // Production ordering: menu layer -> content -> pin. The content is a
    // clickable surface under the pointer (as a titlebar/player button would be)
    // drawn *after* the layer, so its auto-pointer is raised last...
    frame(&mut ui, 2.0, (900.0, 600.0), false, false);
    let mut actions = Vec::new();
    let _ = layer(&mut ui, &mut actions);
    let clickable = Rect::new(880.0, 580.0, 120.0, 40.0);
    let hovered = ui.interact(
        clickable,
        Id::from_str("cursor/backdrop-content"),
        Sense::CLICK,
    );
    assert!(hovered.hovered);
    assert_eq!(
        ui.cursor_shape(),
        CursorShape::Pointer,
        "test setup: content after the layer raised the hand"
    );
    // ...and the post-content pin must win it back for the inert backdrop.
    pin_backdrop_cursor(&mut ui);
    assert_eq!(
        ui.cursor_shape(),
        CursorShape::Default,
        "the menu backdrop shows the arrow, not the hand"
    );
    let _ = ui.end_frame();

    // On the actual row the hand is back (rows keep the auto-pointer, and the
    // pin only touches the area outside the card).
    frame(&mut ui, 3.0, item_center(menu), false, false);
    let mut actions = Vec::new();
    let _ = layer(&mut ui, &mut actions);
    pin_backdrop_cursor(&mut ui);
    assert_eq!(
        ui.cursor_shape(),
        CursorShape::Pointer,
        "menu rows keep the normal hand"
    );
    let _ = ui.end_frame();
}

/// With no menu open, the post-content pin is a no-op: hovered clickable content
/// keeps the hand.
#[test]
fn backdrop_pin_does_nothing_when_no_menu_is_open() {
    let _guard = lock();
    let mut ui = Ui::new();
    frame(&mut ui, 1.0, (900.0, 600.0), false, false);
    let clickable = Rect::new(880.0, 580.0, 120.0, 40.0);
    let hovered = ui.interact(
        clickable,
        Id::from_str("cursor/no-menu-content"),
        Sense::CLICK,
    );
    assert!(hovered.hovered);
    pin_backdrop_cursor(&mut ui);
    assert_eq!(
        ui.cursor_shape(),
        CursorShape::Pointer,
        "without an open menu the pin must not force the arrow"
    );
    let _ = ui.end_frame();
}

/// A disabled/inert menu row does not act, so it shows the arrow instead of the
/// hand (the enabled-row pointer is covered by the backdrop test above).
#[test]
fn disabled_menu_rows_keep_the_arrow() {
    let _guard = lock();
    let mut ui = Ui::new();
    let anchor = Rect::new(300.0, 100.0, 28.0, 28.0);
    let label = "Downloading…";
    let id = Id::from_str("test-menu-cursor-disabled");
    frame(&mut ui, 1.0, (0.0, 0.0), false, false);
    open(
        &mut ui,
        id,
        anchor,
        vec![Entry::inert(Item::new(label, None))],
    );
    let mut actions = Vec::new();
    let _ = layer(&mut ui, &mut actions);
    let _ = ui.end_frame();
    assert!(is_open());
    let menu = single_item_menu_rect(&mut ui, anchor, label, false);

    frame(&mut ui, 2.0, item_center(menu), false, false);
    let mut actions = Vec::new();
    let _ = layer(&mut ui, &mut actions);
    assert_eq!(
        ui.cursor_shape(),
        CursorShape::Default,
        "a disabled menu row must not show the hand"
    );
    let _ = ui.end_frame();
}
