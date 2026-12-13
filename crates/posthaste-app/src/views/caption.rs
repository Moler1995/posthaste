//! In-app window caption.
//!
//! Windows and macOS create the window with a transparent system title bar, so
//! the application resolves the caption from this view rather than from a band
//! of chrome above the content: the tab strip's row *is* the caption row. On
//! Windows this module supplies the row's two non-tab parts — the window
//! controls at the right edge and the drag area that fills the rest of the row.
//! On macOS the native traffic lights stay at the left edge and only the drag
//! area is shared; the workspace switcher owns the right edge.
//!
//! Windows' parts are ordinary client-area controls. The platform's own caption
//! routing ([`WindowControlArea`](gpui::WindowControlArea)) was tried first and
//! proved unreliable here: it resolves the area from the hit test taken at the
//! previous mouse position, so a press could arrive with a stale area and do
//! nothing. A click is a click everywhere else in the shell, so the controls are
//! buttons, and the drag hands the window to the system's move loop itself (see
//! [`window_frame::queue_move`](super::window_frame::queue_move)) — which keeps
//! snapping and double-click maximize, because that is the same loop a native
//! caption enters. macOS asks AppKit for the same behavior through
//! [`Window::start_window_move`] and [`Window::titlebar_double_click`].

use gpui::prelude::*;
#[cfg(target_os = "windows")]
use gpui::svg;
use gpui::{App, IntoElement, MouseButton, Pixels, Window, div, px};

#[cfg(target_os = "windows")]
use crate::assets;
#[cfg(target_os = "windows")]
use crate::metrics::layout;
#[cfg(target_os = "windows")]
use crate::theme;

#[cfg(target_os = "windows")]
use super::window_frame;

/// Width of each window control, matching the Windows caption button metric.
#[cfg(target_os = "windows")]
pub(crate) const CONTROL_WIDTH: f32 = 46.;

/// How much caption the drag area keeps even when the chips want the whole row.
/// Without a floor the strip can eat the area outright on a busy tab bar, and
/// the window stops being movable — which is exactly what happened. It is one
/// caption cell wide, so on Windows the add control stays next to the window
/// controls instead of drifting away from them.
#[cfg(target_os = "windows")]
pub(crate) const DRAG_MIN: Pixels = px(CONTROL_WIDTH);

/// The drag area's flexible width on macOS, where there are no in-app controls
/// to reserve room for.
#[cfg(target_os = "macos")]
pub(crate) const DRAG_MIN: Pixels = px(0.);

/// The minimize, maximize-or-restore, and close controls at the caption row's
/// right edge, and the bare caption above them.
///
/// The buttons sit on the row's bottom edge. The stretch above them is caption
/// space too, so it carries the same drag press as the rest of the row's top;
/// the buttons begin below it, so their presses stay clicks. The tab strip's
/// add control follows the chips instead, so it does not share their height.
#[cfg(target_os = "windows")]
pub(crate) fn controls(window: &Window) -> impl IntoElement {
    let maximized = window.is_maximized();
    div()
        .debug_selector(|| "caption-controls".to_owned())
        .relative()
        .flex()
        .items_end()
        .flex_shrink_0()
        .h_full()
        .child(controls_band())
        .child(control(
            "caption-minimize",
            assets::MINIMIZE,
            false,
            |window, _| window.minimize_window(),
        ))
        .child(control(
            "caption-maximize",
            maximize_glyph(maximized),
            false,
            |window, _| window_frame::zoom_or_restore(window),
        ))
        .child(control(
            "caption-close",
            assets::CLOSE,
            true,
            |window, _| window_frame::request_close(window),
        ))
}

/// The caption space above the window controls.
///
/// It takes the same press as the drag area, which keeps the row's top usable
/// for moving the window directly above the buttons. The system's top resize
/// edge covers the first
/// [`window_frame::TOP_BAND`](super::window_frame::TOP_BAND) of it, so the
/// pressable part starts below that, just as it does above the chips.
#[cfg(target_os = "windows")]
fn controls_band() -> impl IntoElement {
    div()
        .debug_selector(|| "caption-controls-drag".to_owned())
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .h(layout::CAPTION - layout::CAPTION_CONTROL)
        .on_mouse_down(MouseButton::Left, press)
}

/// The stretch of the caption row that behaves like a native caption.
///
/// A press anywhere in it hands the window to the system's move loop, so
/// dragging and snapping come from the operating system rather than from
/// hand-rolled pointer tracking. A double click toggles maximize, which is what
/// the caption does.
pub(crate) fn drag_area() -> impl IntoElement {
    div()
        .id("caption-drag")
        .debug_selector(|| "caption-drag".to_owned())
        .flex_1()
        // The floor keeps the window movable on a tab bar that fills the row:
        // the strip gives up the width instead, and scrolls its hidden edge.
        .min_w(DRAG_MIN)
        .h_full()
        .on_mouse_down(MouseButton::Left, press)
}

/// A press on caption space, wherever that space is drawn: a double click
/// toggles maximize, a single press hands the window to the system's move loop.
///
/// It is shared with the tab strip's caption band, which is caption space above
/// the chips rather than beside them. On Windows the move is queued rather than
/// started here, so the system's loop does not run inside gpui's input dispatch;
/// see [`window_frame::queue_move`](super::window_frame::queue_move). On macOS
/// AppKit's own window move and the system double-click preference handle both.
pub(crate) fn press(event: &gpui::MouseDownEvent, window: &mut Window, _: &mut App) {
    if event.click_count >= 2 {
        #[cfg(target_os = "windows")]
        window_frame::zoom_or_restore(window);
        #[cfg(target_os = "macos")]
        window.titlebar_double_click();
    } else {
        #[cfg(target_os = "windows")]
        window_frame::queue_move(window);
        #[cfg(target_os = "macos")]
        window.start_window_move();
    }
}

/// Builds one window control. `closes` switches the hover state to the danger
/// color, as the native caption does.
///
/// The glyphs are drawn from the same asset style as the tab strip's add
/// control: one stroke width, one color, and the same rendered size, so the
/// caption reads as a single set of controls.
#[cfg(target_os = "windows")]
fn control(
    id: &'static str,
    glyph: &'static str,
    closes: bool,
    action: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .w(px(CONTROL_WIDTH))
        .h(layout::CAPTION_CONTROL)
        .cursor_pointer()
        .hover(move |style| {
            if closes {
                style.bg(theme::status::danger())
            } else {
                style.bg(theme::interaction::hover_wash())
            }
        })
        .active(|style| style.bg(theme::interaction::pressed_wash()))
        .on_click(move |_, window, cx| action(window, cx))
        .child(
            // The glyph color lives on the `svg` element: gpui resolves
            // `currentColor` from the SVG's own text color, not from the
            // enclosing div.
            svg()
                .path(glyph)
                .w(layout::ICON)
                .h(layout::ICON)
                .text_color(theme::text::secondary()),
        )
}

/// The maximize glyph doubles as the restore glyph while the window is
/// maximized.
#[cfg(target_os = "windows")]
fn maximize_glyph(is_maximized: bool) -> &'static str {
    if is_maximized {
        assets::RESTORE
    } else {
        assets::MAXIMIZE
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    #[test]
    fn maximize_glyph_follows_window_state() {
        assert_eq!(maximize_glyph(false), assets::MAXIMIZE);
        assert_eq!(maximize_glyph(true), assets::RESTORE);
    }

    #[test]
    fn the_controls_leave_the_resize_edge_clear() {
        assert!(
            layout::CAPTION - layout::CAPTION_CONTROL >= px(window_frame::TOP_BAND),
            "the controls sit on the row's bottom edge, clear of the resize band above them"
        );
    }

    #[test]
    fn the_drag_floor_is_one_caption_cell() {
        assert_eq!(
            f32::from(DRAG_MIN),
            CONTROL_WIDTH,
            "the drag area never takes more caption than one window control, so the add control stays next to the window controls"
        );
    }
}
