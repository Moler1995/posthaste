//! A clickable fade edge for a horizontally overflowing row.
//!
//! The request tab strip and the request section row both hide their overflow
//! behind a gradient. This module owns that edge once: the gradient, the
//! hover-revealed chevron, the click that scrolls a fixed step, and the eased
//! glide that writes the scrollhandle's offset a frame at a time.
//!
//! The edge lies over the chip that is cut off there, so it uses
//! `block_mouse_except_scroll`: the chip beneath does not take the click, yet
//! the wheel keeps scrolling the row. The caller supplies the background pair
//! (opaque at the row's edge, zero-alpha inside it), the step, the selectors,
//! and the tooltip, because the tab strip fades into the canvas and the section
//! row fades into the pane surface.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, IntoElement, Pixels, Render, Rgba, ScrollHandle, Window, div,
    linear_color_stop, linear_gradient, px, svg,
};

use crate::assets;
use crate::i18n::{self, Key};
use crate::metrics::{TypeStyle as _, layout, radius, space, type_role};
use crate::theme;

const GLIDE_FRAME: Duration = Duration::from_millis(16);
const GLIDE_FRAMES: u32 = 10;

/// One edge of a horizontally scrolling row.
pub(crate) struct ScrollEdge<'a> {
    /// The row's scroll handle.
    pub scroll: &'a ScrollHandle,
    /// The generation shared by the row's edges, so a new press replaces the
    /// glide that is still running.
    pub glide: Rc<Cell<u64>>,
    /// Which edge this is.
    pub leading: bool,
    /// How far one press moves the row.
    pub step: Pixels,
    /// Visible width of the gradient and its click target.
    pub width: f32,
    /// The row's tone at the edge.
    pub outer: Rgba,
    /// The same tone at zero alpha, inside the row.
    pub inner: Rgba,
    /// Test-visible selector for this edge.
    pub selector: &'static str,
    /// Hover group that reveals the chevron.
    pub group: &'static str,
    /// Tooltip copy shown while the pointer is over the edge.
    pub tooltip: Key,
    /// Test-visible selector for the tooltip.
    pub tooltip_selector: &'static str,
}

pub(crate) fn render(edge: ScrollEdge<'_>) -> AnyElement {
    let ScrollEdge {
        scroll,
        glide,
        leading,
        step,
        width,
        outer,
        inner,
        selector,
        group,
        tooltip,
        tooltip_selector,
    } = edge;
    let handle = scroll.clone();
    let glyph = if leading {
        assets::CHEVRON_LEFT
    } else {
        assets::CHEVRON_RIGHT
    };
    let control = div()
        .id(group)
        .debug_selector(move || selector.to_owned())
        .group(group)
        .absolute()
        .top_0()
        .w(px(width))
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        // gpui delivers a press to every hitbox under the pointer. Without
        // this the chip beneath would take the same press and become active.
        // Scroll events still pass through, so the wheel keeps working here.
        .block_mouse_except_scroll()
        .bg(linear_gradient(
            90.,
            linear_color_stop(outer, 0.),
            linear_color_stop(inner, 1.),
        ))
        .tooltip(move |_, cx| {
            cx.new(|_| ScrollHintTooltip {
                label: i18n::t(tooltip).to_owned(),
                debug_selector: Some(tooltip_selector),
            })
            .into()
        })
        // The offset is negative and grows toward the end of the row, so
        // scrolling on subtracts from it. Clamping here keeps the arrow from
        // pushing past either end; gpui clamps again at prepaint.
        .on_click(move |_, window, cx| {
            let scrolled = px(0.) - handle.offset().x;
            let max_offset = handle.max_offset().width;
            let target = if leading {
                scrolled - step
            } else {
                scrolled + step
            }
            .clamp(px(0.), max_offset);
            // This press takes over from any glide still running, so a second
            // press mid-flight continues from where the row is now instead of
            // fighting the first one for the same frames.
            let token = glide.get().wrapping_add(1);
            glide.set(token);
            glide_to(&handle, glide.clone(), token, scrolled, target, window, cx);
        })
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .opacity(0.)
                .group_hover(group, |style| style.opacity(1.))
                .child(
                    svg()
                        .path(glyph)
                        .w(layout::ICON)
                        .h(layout::ICON)
                        .text_color(theme::text::secondary()),
                ),
        );
    if leading {
        control.left_0().into_any_element()
    } else {
        control.right_0().into_any_element()
    }
}

/// Moves the row from `start` to `target` a frame at a time.
///
/// gpui animates an element's style (`with_animation`), and a scroll offset is
/// not a style property: the chips' positions come from the handle, so the
/// glide writes the offset itself and asks for the next frame. The easing is
/// cubic ease-out, so the row leaves at once and settles into place instead of
/// stopping dead on the last frame. `token` is the press's generation: a newer
/// press replaces it, and this glide leaves the row to its successor.
fn glide_to(
    scroll: &ScrollHandle,
    glide: Rc<Cell<u64>>,
    token: u64,
    start: Pixels,
    target: Pixels,
    window: &mut Window,
    cx: &mut App,
) {
    let distance = target - start;
    if distance.abs() < px(0.5) {
        return;
    }
    let handle = scroll.clone();
    let y = scroll.offset().y;
    window
        .spawn(cx, async move |cx| {
            for frame in 1..=GLIDE_FRAMES {
                cx.background_executor().timer(GLIDE_FRAME).await;
                if glide.get() != token {
                    return;
                }
                let progress = frame as f32 / GLIDE_FRAMES as f32;
                let eased = 1. - (1. - progress).powi(3);
                let scrolled = start + distance * eased;
                cx.update(|window, _| {
                    handle.set_offset(gpui::point(px(0.) - scrolled, y));
                    window.refresh();
                })
                .ok();
            }
        })
        .detach();
}

/// The hint shown while the pointer is over an edge.
struct ScrollHintTooltip {
    label: String,
    /// Test-visible selector, set for hints a test needs to find.
    debug_selector: Option<&'static str>,
}

impl Render for ScrollHintTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let tooltip = div()
            .px(space::S8)
            .py(space::S6)
            .rounded(radius::ROW)
            .border_1()
            .border_color(theme::border::default())
            .bg(theme::surface::raised())
            .text_role(type_role::MICRO)
            .text_color(theme::text::primary())
            .child(self.label.clone());
        match self.debug_selector {
            Some(selector) => tooltip
                .debug_selector(move || selector.to_owned())
                .into_any_element(),
            None => tooltip.into_any_element(),
        }
    }
}
