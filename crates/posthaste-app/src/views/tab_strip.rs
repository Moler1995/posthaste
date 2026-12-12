//! The strip of open request tabs shown above the request editor.
//!
//! Chips scroll horizontally while the add control stays reachable at the end.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    Animation, AnimationExt, AnyElement, AppContext as _, Bounds, Entity, FocusHandle,
    InteractiveElement, IntoElement, MouseButton, ParentElement, PathBuilder, Pixels, Point,
    Render, Rgba, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Transformation,
    Window, canvas, div, percentage, point, px, svg,
};
use posthaste_core::model::{HttpMethod, RequestProtocol};

use crate::app::{AppState, RequestSaveState, TabActivity, TabId, TabSaveAction, TabSummary};
use crate::i18n::{self, Key, MessageKey};
use crate::metrics::{TypeStyle as _, layout, radius, space, type_role};
use crate::shell_widgets::ShellWidgets;
use crate::theme;
use crate::views::AppShell;
use crate::views::context_menu::{self, ContextMenuItem};
use crate::views::ui::{menu_action, menu_separator};

/// Width of the edge the chips run out of view behind: the gradient's span, and
/// the arrow's hit area.
const EDGE_WIDTH: f32 = 22.;

/// How far one press of a scroll arrow moves the strip.
///
/// A fixed step rather than a page: the strip only overflows by a chip or two
/// in the common case, so a page-sized step would land on the last tab at once
/// and the arrow would read as "jump to the end". Two chips' worth moves the
/// strip visibly and leaves the rest to the next press.
pub(super) const SCROLL_STEP: Pixels = px(240.);

/// One frame of a scroll arrow's glide, and how many of them it takes: ten
/// frames of a 60 Hz display, so the step takes about 160 ms.
const GLIDE_FRAME: Duration = Duration::from_millis(16);
const GLIDE_FRAMES: u32 = 10;

/// How often the drag auto-scroll advances, and how far. Sixteen pixels a
/// frame is roughly a chip a second at 60 Hz: fast enough to reach the end of
/// a long strip while held, slow enough to drop on a chip that passes by.
const DRAG_SCROLL_FRAME: Duration = Duration::from_millis(16);
pub(super) const DRAG_SCROLL_STEP: Pixels = px(16.);

/// Display cells a drag ghost's title may use before it is cut short.
const GHOST_TITLE_CELLS: usize = 28;

/// The payload carried while a chip is dragged. The landing gap lives on
/// `AppState`, not in the payload, because it changes on every drag move.
#[derive(Clone, Copy)]
pub(crate) struct TabDrag {
    pub(crate) id: TabId,
}

/// The gap a pointer over a chip's bounds selects.
///
/// The leading half selects the gap before the chip; the trailing half selects
/// the gap after it, named by `next` (the chip that follows in strip order), or
/// the end of the strip when the chip is last. A pointer outside the bounds
/// selects nothing: the gaps between chips keep the previous landing point.
pub(crate) fn gap_for_pointer(
    pointer: Point<Pixels>,
    bounds: Bounds<Pixels>,
    id: TabId,
    next: Option<TabId>,
) -> Option<Option<TabId>> {
    if !bounds.contains(&pointer) {
        return None;
    }
    if pointer.x < bounds.center().x {
        Some(Some(id))
    } else {
        Some(next)
    }
}

/// Renders the strip: every open tab in order, then the add control. The
/// scroll handle is owned by the shell so its offset survives across frames.
pub(crate) fn render(
    state: Entity<AppState>,
    widgets: &ShellWidgets,
    shell: Entity<AppShell>,
    app: &AppState,
    scroll: &ScrollHandle,
    glide: Rc<Cell<u64>>,
) -> impl IntoElement {
    let summaries = app.tab_summaries();
    let count = summaries.len();
    // The id of the chip after each one, in strip order: a trailing half names
    // that chip's gap, and the last chip's trailing half names the strip's end.
    let next_ids: Vec<Option<TabId>> = (0..count)
        .map(|index| summaries.get(index + 1).map(|summary| summary.id))
        .collect();
    let drag = app.tab_drag();
    let hovered = app.hovered_tab();
    let menu = widgets.tab_menu();
    let menu_focus = widgets.tab_menu_focus.clone();
    let drag_state = state.clone();
    let drag_scroll = scroll.clone();
    let scroller = div()
        .id("request-tab-strip-scroll")
        .debug_selector(|| "request-tab-strip-scroll".to_owned())
        .flex()
        .items_center()
        // No `flex_1`: the strip hugs its chips, so the add control follows the
        // last visible chip. `flex_shrink` lets it narrow once the chips no
        // longer fit, and only then does it scroll.
        .flex_shrink()
        .min_w(px(0.))
        // Each chip is wrapped in a slot that holds half the tab gap on either
        // side and clips there (see `slot`), so the scroller carries no padding
        // of its own: the first slot's half gap is exactly what the pane's
        // leading inset gives up, and the last slot keeps its flare inside the
        // clip.
        .overflow_x_scroll()
        .track_scroll(scroll)
        // A held pointer at either end keeps advancing the strip while a chip
        // is dragged; a mouse move only states where the pointer is, so the
        // timer this starts carries the scroll between moves.
        .on_drag_move::<TabDrag>(move |event, window, cx| {
            track_drag_edge_scroll(
                &drag_state,
                &drag_scroll,
                event.bounds,
                event.event.position,
                window,
                cx,
            );
        });
    // The edges describe the previous frame's scroll: a one-frame lag on
    // decoration is acceptable, and a layout measurement would cost a frame of
    // its own. `ScrollHandle` reports the content's displacement, which is zero
    // at the leading edge and becomes negative as the strip scrolls right, so
    // the progress is its negation.
    let scrolled = px(0.) - scroll.offset().x;
    let max_offset = scroll.max_offset().width;
    // The edges hang on the viewport rather than on the strip: the strip also
    // carries the add control and the caption's drag area, so its own right edge
    // is well past the point where the last chip is cut off. They are siblings
    // of the scroller, so they do not scroll with the chips.
    let viewport = div()
        .relative()
        .flex_shrink()
        .min_w(px(0.))
        .child(
            scroller.children(summaries.into_iter().zip(next_ids).enumerate().map(
                |(index, (summary, next))| {
                    let menu_open = menu == Some(summary.id);
                    // The recorded gap names the chip to insert before, or the
                    // end of the strip; the line sits on that slot's edge, so
                    // it scrolls with the chip it belongs to.
                    let gap = drag.and_then(|drag| {
                        if drag.before == Some(summary.id) {
                            Some(GapSide::Leading)
                        } else if drag.before.is_none() && index + 1 == count {
                            Some(GapSide::Trailing)
                        } else {
                            None
                        }
                    });
                    slot(
                        chip(
                            state.clone(),
                            shell.clone(),
                            summary,
                            hovered,
                            menu_open,
                            menu_focus.clone(),
                            next,
                        ),
                        gap,
                    )
                },
            )),
        )
        .children((scrolled > px(0.)).then(|| {
            scroll_edge(
                scroll,
                Edge::Leading,
                "tab-strip-scroll-left",
                glide.clone(),
            )
        }))
        .children((max_offset > px(0.) && scrolled < max_offset).then(|| {
            scroll_edge(
                scroll,
                Edge::Trailing,
                "tab-strip-scroll-right",
                glide.clone(),
            )
        }));
    // The strip takes the row's leftover width, and the chips get first claim on
    // it: the add control follows the last chip, so the "+" moves right with
    // every tab opened until the strip runs out of room. Only the floor of the
    // drag area (see `caption::drag_area`) is withheld from the chips.
    let strip = div()
        .debug_selector(|| "request-tab-strip".to_owned())
        .relative()
        .flex()
        .items_end()
        .gap_1()
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .child(caption_column(
            viewport.into_any_element(),
            add_control(shell),
        ));
    // Only Windows hides the native title bar, so only there does the strip's
    // leftover width act as the window's drag area. The filler follows the add
    // control, so it never takes the chips' clicks, and its floor keeps the
    // window movable even on a tab bar that fills the row.
    #[cfg(target_os = "windows")]
    let strip = strip.child(super::caption::drag_area());
    strip
}

/// The chips, the add control, and the bare caption band above both.
///
/// The chips and the add control sit on the row's bottom edge, so the caption
/// space above them is empty canvas. On Windows that band belongs to the
/// caption: a press there drags the window, the way the stretch past the add
/// control does, so the whole width of the row's top is usable for moving the
/// window — above the chips and above the add control alike. Elsewhere the
/// native title bar already provides that surface, and the column is the
/// controls alone.
fn caption_column(viewport: AnyElement, add: AnyElement) -> AnyElement {
    let row = div()
        .flex()
        .items_end()
        .gap_1()
        .flex_1()
        .min_w(px(0.))
        .child(viewport)
        .child(add);
    // The chips sit on the row's bottom edge on every platform, so the
    // column packs its children against the end instead of relying on the
    // row's growth: without the Windows-only band above it, the row would
    // otherwise stay at the column's top and lift the chips off the edge.
    // `flex_col` only sets the direction — the container must also be a flex
    // container for `justify_end` to apply.
    let column = div()
        .flex()
        .flex_col()
        .justify_end()
        .h_full()
        .flex_shrink()
        .min_w(px(0.));
    #[cfg(target_os = "windows")]
    let column = column.child(caption_band());
    column.child(row).into_any_element()
}

/// The empty stretch of caption above the chips and the add control.
///
/// It spans the column's full width, so the top of the row drags everywhere
/// between the chips' leading edge and the drag area beside the window
/// controls. The band ends where the chips and the add control begin; their
/// presses stay clicks.
#[cfg(target_os = "windows")]
fn caption_band() -> AnyElement {
    div()
        .debug_selector(|| "tab-strip-caption-band".to_owned())
        .w_full()
        .h(caption_band_height())
        .flex_shrink_0()
        .on_mouse_down(MouseButton::Left, super::caption::press)
        .into_any_element()
}

/// Height of the bare caption above the chips and the add control: the row's
/// height less the controls that sit on its bottom edge. The system's top
/// resize edge covers the first
/// [`window_frame::TOP_BAND`](super::window_frame::TOP_BAND) of it, so the
/// pressable part starts below that.
#[cfg(target_os = "windows")]
fn caption_band_height() -> Pixels {
    layout::CAPTION - layout::CONTROL_COMPACT
}

/// Which side of the viewport a strip of chips runs out of view on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
    /// The side the strip starts from; its arrow scrolls back toward the first
    /// tab.
    Leading,
    /// The side the strip ends on; its arrow scrolls on toward the last tab.
    Trailing,
}

/// One edge of the strip's viewport, where chips are cut off.
///
/// The gradient dissolves the chip that runs under the edge, and the chevron
/// turns it into a control: hovering the edge reveals the arrow, and a press
/// moves the strip a fixed step that way. The arrow is drawn only under the
/// pointer, because it lies over the last visible chip and a permanent chevron
/// there would compete with the chip's own label; the gradient already says
/// there is more. Both edges are drawn from the same code, so the two arrows
/// appear and behave alike however far the strip is scrolled.
fn scroll_edge(
    scroll: &ScrollHandle,
    edge: Edge,
    selector: &'static str,
    glide: Rc<Cell<u64>>,
) -> AnyElement {
    let leading = edge == Edge::Leading;
    let handle = scroll.clone();
    let (outer, inner) = if leading {
        (theme::surface::canvas(), theme::surface::canvas_fade())
    } else {
        (theme::surface::canvas_fade(), theme::surface::canvas())
    };
    let glyph = if leading {
        crate::assets::CHEVRON_LEFT
    } else {
        crate::assets::CHEVRON_RIGHT
    };
    let group = if leading {
        "tab-strip-scroll-leading"
    } else {
        "tab-strip-scroll-trailing"
    };
    let control = div()
        .id(group)
        .debug_selector(move || selector.to_owned())
        .group(group)
        .absolute()
        .top_0()
        .w(px(EDGE_WIDTH))
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        // The edge lies over the chip that is cut off there, and gpui delivers
        // a press to every hitbox under the pointer: without this the chip
        // beneath would take the same press and become the active tab. Scroll
        // events still pass through, so the wheel keeps working over the edge.
        .block_mouse_except_scroll()
        .bg(gpui::linear_gradient(
            90.,
            gpui::linear_color_stop(outer, 0.),
            gpui::linear_color_stop(inner, 1.),
        ))
        .tooltip(|_, cx| {
            cx.new(|_| TabTooltip {
                label: i18n::t(Key::TabScrollHint).to_owned(),
                debug_selector: Some("tab-strip-scroll-hint"),
            })
            .into()
        })
        // The offset is negative and grows toward the end of the strip, so
        // scrolling on subtracts from it. Clamping here keeps the arrow from
        // pushing past either end; gpui clamps again at prepaint.
        .on_click(move |_, window, cx| {
            let scrolled = px(0.) - handle.offset().x;
            let max_offset = handle.max_offset().width;
            let target = if leading {
                scrolled - SCROLL_STEP
            } else {
                scrolled + SCROLL_STEP
            }
            .clamp(px(0.), max_offset);
            // This press takes over from any glide still running, so a second
            // press mid-flight continues from where the strip is now instead of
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

/// Moves the strip from `start` to `target` a frame at a time.
///
/// gpui animates an element's style (`with_animation`), and a scroll offset is
/// not a style property: the chips' positions come from the handle, so the
/// glide writes the offset itself and asks for the next frame. The easing is
/// cubic ease-out, so the strip leaves at once and settles into place instead
/// of stopping dead on the last frame. `token` is the press's generation: a
/// newer press replaces it, and this glide leaves the strip to its successor.
fn glide_to(
    scroll: &ScrollHandle,
    glide: Rc<Cell<u64>>,
    token: u64,
    start: Pixels,
    target: Pixels,
    window: &mut Window,
    cx: &mut gpui::App,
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
                    handle.set_offset(point(px(0.) - scrolled, y));
                    window.refresh();
                })
                .ok();
            }
        })
        .detach();
}

/// Which of the viewport's edge zones the pointer is in, if any.
///
/// The zones are as wide as the fade arrows at either end. A pointer outside
/// the viewport vertically belongs to no zone: the drag has left the strip even
/// if it passes over another row.
fn drag_edge_at(bounds: Bounds<Pixels>, pointer: Point<Pixels>) -> Option<Edge> {
    if !bounds.contains(&pointer) {
        return None;
    }
    let leading_end = bounds.origin.x + px(EDGE_WIDTH);
    let trailing_start = bounds.origin.x + bounds.size.width - px(EDGE_WIDTH);
    if pointer.x < leading_end {
        Some(Edge::Leading)
    } else if pointer.x >= trailing_start {
        Some(Edge::Trailing)
    } else {
        None
    }
}

/// Starts or stops the drag auto-scroll from the pointer's position.
///
/// The timer runs one edge at a time: repeated moves inside the same zone leave
/// the running timer alone, a move to the other zone starts its replacement,
/// and leaving the zones — or reaching the strip's end — cancels it. The timer
/// advances the same handle the arrows and the active-chip tracking use.
fn track_drag_edge_scroll(
    state: &Entity<AppState>,
    scroll: &ScrollHandle,
    bounds: Bounds<Pixels>,
    pointer: Point<Pixels>,
    window: &mut Window,
    cx: &mut gpui::App,
) {
    let Some(edge) = drag_edge_at(bounds, pointer) else {
        state.update(cx, |state, _| state.stop_tab_drag_scroll());
        return;
    };
    let trailing = edge == Edge::Trailing;
    let scrolled = px(0.) - scroll.offset().x;
    let max_offset = scroll.max_offset().width;
    let has_room = if trailing {
        scrolled < max_offset
    } else {
        scrolled > px(0.)
    };
    if !has_room {
        state.update(cx, |state, _| state.stop_tab_drag_scroll());
        return;
    }
    let generation = state.update(cx, |state, _| state.begin_tab_drag_scroll(trailing));
    let Some(generation) = generation else {
        return;
    };
    let timer_state = state.clone();
    let timer_scroll = scroll.clone();
    window
        .spawn(cx, async move |cx| {
            loop {
                cx.background_executor().timer(DRAG_SCROLL_FRAME).await;
                let advanced = cx.update(|window, app| {
                    let keep_going = timer_state.update(app, |state, _| {
                        edge_scroll_step(state, &timer_scroll, generation, trailing)
                    });
                    if keep_going {
                        window.refresh();
                    }
                    keep_going
                });
                if !matches!(advanced, Ok(true)) {
                    return;
                }
            }
        })
        .detach();
}

/// Advances the strip one auto-scroll frame toward `trailing`.
///
/// The timer's generation is checked first, so a drop, Escape, a pointer that
/// left the edge, or a newer edge timer turns this frame into a no-op. Reaching
/// either end — or two rounded offsets within a step of each other — stops the
/// timer instead of spinning against the clamp.
pub(super) fn edge_scroll_step(
    state: &mut AppState,
    scroll: &ScrollHandle,
    generation: u64,
    trailing: bool,
) -> bool {
    if !state.tab_drag_scroll_is_current(generation, trailing) {
        return false;
    }
    let scrolled = px(0.) - scroll.offset().x;
    let max_offset = scroll.max_offset().width;
    let target = if trailing {
        scrolled + DRAG_SCROLL_STEP
    } else {
        scrolled - DRAG_SCROLL_STEP
    }
    .clamp(px(0.), max_offset);
    if target == scrolled {
        state.finish_tab_drag_scroll(generation);
        return false;
    }
    let y = scroll.offset().y;
    scroll.set_offset(point(px(0.) - target, y));
    true
}

/// Which side of a slot the insertion line is painted on: the gap before the
/// chip (leading) or the gap after it (trailing).
#[derive(Clone, Copy, PartialEq, Eq)]
enum GapSide {
    Leading,
    Trailing,
}

/// One chip's slot: half a tab gap of room on either side, clipped at those
/// boundaries.
///
/// A flare hangs outside its chip, so two neighbours would collide in a gap
/// narrower than two reaches. Clipping each slot at half the gap lets the feet
/// meet at the gap's midpoint instead of painting over each other, which is how
/// a browser draws the seam between two tabs without opening the row up.
///
/// The slot is also where the drag's insertion line is painted: inside the
/// scroller, so it scrolls with the chips and stays in the gap it names.
fn slot(chip: AnyElement, gap: Option<GapSide>) -> AnyElement {
    let half_gap = px(f32::from(layout::TAB_GAP) / 2.);
    let mut slot = div()
        .relative()
        .flex_none()
        .overflow_hidden()
        .pl(half_gap)
        .pr(half_gap)
        .child(chip);
    if let Some(gap) = gap {
        let line = div()
            .debug_selector(|| "request-tab-drop-indicator".to_owned())
            .absolute()
            .top_0()
            .bottom_0()
            .w(px(2.))
            .bg(theme::accent::base());
        slot = match gap {
            GapSide::Leading => slot.child(line.left_0()),
            GapSide::Trailing => slot.child(line.right_0()),
        };
    }
    slot.into_any_element()
}

/// One tab chip.
///
/// Every chip carries a body and flares on **both** bottom corners, wherever it
/// sits in the run: the flare is the tab's foot opening out onto the strip's
/// line, so it describes the tab rather than the ends of the run.
fn chip(
    state: Entity<AppState>,
    shell: Entity<AppShell>,
    summary: TabSummary,
    hovered: Option<TabId>,
    menu_open: bool,
    menu_focus: Option<FocusHandle>,
    next: Option<TabId>,
) -> AnyElement {
    let selector = format!("request-tab-chip-{}", summary.id);
    let id = summary.id;
    let active = summary.active;
    let revealed = hovered == Some(id);
    let save_action = summary.save_action;
    let can_close_others = summary.can_close_others;
    let can_close_to_right = summary.can_close_to_right;
    let can_close_to_left = summary.can_close_to_left;
    let hover_state = state.clone();
    let drag_state = state.clone();
    let gap_state = state.clone();
    let drop_state = state.clone();
    let ghost = TabDragGhost {
        title: summary.title.clone(),
        method: summary.method,
        protocol: summary.protocol,
    };
    let right_click_shell = shell.clone();
    let menu_shell = shell.clone();
    let click_shell = shell.clone();
    let close_shell = shell;
    let chip = div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .relative()
        .flex()
        .items_center()
        .gap_2()
        .flex_none()
        // Width follows the name between these bounds: short names keep a
        // readable, easy-to-click chip, and long names truncate rather than
        // consume the strip.
        .min_w(layout::TAB_MIN)
        .max_w(layout::TAB_MAX)
        .h(layout::CONTROL_COMPACT)
        .px(space::S6)
        // Only the top corners round here: a chip's bottom corners are the
        // flare's business (see `flare`).
        .rounded_t(radius::CONTROL)
        .cursor_pointer()
        .text_role(type_role::META)
        .text_color(if active {
            theme::text::primary()
        } else {
            theme::text::secondary()
        });
    // Every chip carries a body: against the canvas a transparent chip left the
    // labels floating and the tabs had no edges. The resting body is
    // `surface::input()`, four levels above the canvas; the selected chip takes
    // the content surface, which is the well's surface too, and its fill runs
    // through the strip's bottom edge, so the tab and the panel it opens onto
    // are one piece of material.
    //
    // Hover is read from the same state that paints the flare, because a
    // `canvas` bakes its color at build time. It takes `surface::sidebar()`, one
    // step above the resting body and still below the content surface; the
    // selected chip does not change on hover: it is already the panel.
    let fill = if active {
        theme::surface::surface()
    } else if revealed {
        theme::surface::sidebar()
    } else {
        theme::surface::input()
    };
    // The resting body is only a few levels above the strip, so an inactive
    // chip states its edges with a hairline along its top and sides. The line
    // stops at the bottom: that is where the chip meets the strip's line, and
    // the flare carries the shape from there. Hover brightens the line to the
    // interactive step; the open chip keeps none, since its fill already
    // states its boundary.
    let chip = if active {
        chip
    } else {
        let edge = if revealed {
            theme::border::default()
        } else {
            theme::border::subtle()
        };
        chip.border_t_1()
            .border_l_1()
            .border_r_1()
            .border_color(edge)
    };
    // The title takes the chip's spare width, so the close control stays at the
    // right edge even when a short name is padded out to the minimum width.
    chip.bg(fill)
        .child(flare(fill, true))
        .child(flare(fill, false))
        // The leading marker is the chip's state readout. Its color states the
        // draft's method, so a row of tabs from different requests can be told
        // apart at a glance; its glyph states whether that draft is on disk.
        // A bullet is written, the asterisk editors use for a modified file is
        // an edit still waiting to be written, a hollow ring is a draft with no
        // stored request at all, and a failed save takes the danger color and
        // an exclamation mark so it cannot pass for routine editing. The marker
        // is muted on an inactive tab so it does not compete with the open
        // tab's accent line, which states the same color at full strength.
        .child(status_marker(&summary, active))
        .child(super::ui::clipped_label(
            div()
                .debug_selector(move || format!("request-tab-title-{id}"))
                .flex_1()
                .min_w(px(0.))
                .truncate(),
            SharedString::from(format!("request-tab-title-{id}")),
            summary.title.clone(),
            type_role::META,
        ))
        .child(close_control(close_shell, id))
        // The accent is a transparent overlay carrying only a top border, so it
        // follows the chip's rounded corners instead of poking past them the way a
        // full-width child rectangle would.
        .children(active.then(|| {
            div()
                .debug_selector(|| "request-tab-active-accent".to_owned())
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .rounded_t(radius::CONTROL)
                .border_t(px(3.))
                .border_color(theme::protocol_accent(summary.protocol, summary.method))
        }))
        // The chip tracks the pointer because the hover fill and the flare are
        // built from that state, not drawn by a style change. A leave only
        // clears its own value: the pointer may already be on another chip, and
        // listener order does not guarantee enters are delivered last.
        .on_hover(move |hovered, _, cx| {
            hover_state.update(cx, |state, cx| {
                if *hovered {
                    state.set_hovered_tab(id, cx);
                } else {
                    state.clear_hovered_tab(id, cx);
                }
            });
        })
        // Right-click activates the tab and opens its action menu, so every
        // action is scoped to the tab under the pointer. The focus handle is
        // taken now, while the panel is still being built for this frame, so
        // `Escape` reaches the panel as soon as it paints.
        .on_mouse_down(MouseButton::Right, move |_, window, cx| {
            cx.stop_propagation();
            let focus = right_click_shell.update(cx, |shell, cx| shell.open_tab_menu(id, cx));
            window.focus(&focus);
        })
        .on_click(move |_, window, cx| {
            click_shell.update(cx, |shell, cx| {
                shell.activate_tab_id(id, cx);
                let state = shell.state.clone();
                state.update(cx, |state, cx| state.focus_active_editor(window, cx));
            });
        })
        // A press that moves beyond the drag threshold starts the reorder and
        // suppresses the click above, so one gesture is either a click or a
        // drag. The ghost states the tab's title and method, but not its save
        // state: a drag is about where the tab lands, not what it holds.
        .on_drag(TabDrag { id }, move |drag, _, _, cx| {
            drag_state.update(cx, |state, cx| state.begin_tab_drag(drag.id, cx));
            cx.new(|_| ghost.clone())
        })
        // Every chip receives the move in the capture phase and checks the
        // pointer against its own bounds, so the chip under the pointer names
        // the gap. The gaps between chips select nothing and keep the last
        // landing point.
        .on_drag_move::<TabDrag>(move |event, _, cx| {
            if let Some(before) = gap_for_pointer(event.event.position, event.bounds, id, next) {
                gap_state.update(cx, |state, cx| state.set_tab_drag_gap(before, cx));
            }
        })
        // gpui delivers the drop only to the hovered chip and clears the active
        // drag first, so this always ends the transient state; the recorded gap
        // decides whether the order actually changes.
        .on_drop::<TabDrag>(move |drag, _, cx| {
            drop_state.update(cx, |state, cx| {
                state.finish_tab_drag(drag.id, cx);
            });
        })
        .children(menu_open.then(|| {
            tab_menu(
                menu_shell,
                id,
                menu_focus,
                save_action,
                can_close_others,
                can_close_to_left,
                can_close_to_right,
            )
        }))
        .into_any_element()
}

/// What follows the pointer while a chip is dragged: the tab's title and method
/// dot at the chip's compact height.
///
/// The title is captured when the drag starts, so the ghost keeps naming the
/// tab the user grabbed even if the strip repaints around it.
#[derive(Clone)]
struct TabDragGhost {
    title: String,
    method: HttpMethod,
    protocol: RequestProtocol,
}

impl Render for TabDragGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut gpui::Context<Self>) -> impl IntoElement {
        // gpui 0.2.2's ellipsis can corrupt a multi-byte run, so the title is
        // cut to display cells before the shaper sees it, the way the cells
        // and table fields do.
        let title = if super::text_width::display_width(&self.title) <= GHOST_TITLE_CELLS {
            self.title.clone()
        } else {
            let mut title: String =
                super::text_width::truncate_to_cells(&self.title, GHOST_TITLE_CELLS - 1).to_owned();
            title.push('…');
            title
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .h(layout::CONTROL_COMPACT)
            .px(space::S6)
            .rounded(radius::CONTROL)
            .border_1()
            .border_color(theme::border::default())
            .bg(theme::surface::overlay())
            .shadow(vec![gpui::BoxShadow {
                color: theme::surface::floating_shadow().into(),
                offset: point(px(0.), px(6.)),
                blur_radius: px(16.),
                spread_radius: px(0.),
            }])
            .text_role(type_role::META)
            .text_color(theme::text::primary())
            .child(
                div()
                    .flex_none()
                    .w(px(8.))
                    .h(px(8.))
                    .rounded_full()
                    .bg(theme::protocol_accent(self.protocol, self.method)),
            )
            .child(
                div()
                    .min_w(px(0.))
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .child(title),
            )
    }
}

/// The chip's leading marker: the draft's method color, and a glyph that states
/// whether that draft is on disk — or, while this tab's own request is running
/// or just failed, what that request is doing.
///
/// A filled bullet is a written draft, the asterisk editors use for a modified
/// file is an edit waiting to be written, a hollow ring is a draft with no
/// stored request at all, and a failed write takes the danger color and an
/// exclamation mark so it cannot pass for routine editing. Activity takes the
/// slot first: a turning three-quarter arc in the request's accent color while
/// sending, a breathing dot in that color while a session is live, and an alert
/// mark in the danger color for a sent failure. The marker carries the exact
/// reason in its tooltip rather than pushing a sentence into the pane. The arc
/// is reserved for pending work; a session that is up breathes instead, because
/// an arc held still reads as a handshake that never completed.
fn status_marker(summary: &TabSummary, active: bool) -> impl IntoElement {
    let id = summary.id;
    let arc = |color: Rgba| {
        svg()
            .path(crate::assets::PROGRESS_RING)
            .w(px(12.))
            .h(px(12.))
            .text_color(color)
    };
    let (selector, glyph): (String, AnyElement) = match summary.activity {
        TabActivity::Running => (
            format!("request-tab-activity-running-{id}"),
            arc(theme::protocol_accent(summary.protocol, summary.method))
                .with_animation(
                    SharedString::from(format!("tab-activity-{id}")),
                    Animation::new(Duration::from_millis(900)).repeat(),
                    |glyph, delta| {
                        glyph.with_transformation(Transformation::rotate(percentage(delta)))
                    },
                )
                .into_any_element(),
        ),
        TabActivity::Connected => (
            format!("request-tab-activity-connected-{id}"),
            div()
                .w(px(8.))
                .h(px(8.))
                .rounded_full()
                .bg(theme::protocol_accent(summary.protocol, summary.method))
                .with_animation(
                    SharedString::from(format!("tab-live-{id}")),
                    Animation::new(Duration::from_millis(1600)).repeat(),
                    |dot, delta| {
                        // A triangle wave over the cycle: the dot fades down
                        // and back up, so the tab states a session that is
                        // alive rather than a request that is waiting.
                        let wave = if delta <= 0.5 {
                            delta * 2.
                        } else {
                            2. - delta * 2.
                        };
                        dot.opacity(0.45 + 0.55 * wave)
                    },
                )
                .into_any_element(),
        ),
        TabActivity::FailedRecently => (
            format!("request-tab-activity-failed-{id}"),
            svg()
                .path(crate::assets::ALERT)
                .w(px(12.))
                .h(px(12.))
                .text_color(theme::status::danger())
                .into_any_element(),
        ),
        TabActivity::Idle => {
            let accent = theme::protocol_accent(summary.protocol, summary.method);
            let (color, state) = match &summary.save_state {
                RequestSaveState::Clean => (accent, "saved"),
                RequestSaveState::Edited => (accent, "unsaved"),
                RequestSaveState::NoTarget => (accent, "unstored"),
                RequestSaveState::Failed(_) => (theme::status::danger(), "failed"),
            };
            // Every state is a drawn shape, never a text glyph. A character
            // is laid out in a line box, and the ink of an asterisk or
            // exclamation mark sits high in that box: the marker would read
            // as pinned to the chip's top edge instead of centered. A box
            // and an icon both have a geometric center, so switching states
            // never moves the marker.
            let glyph = match &summary.save_state {
                RequestSaveState::Clean => div()
                    .w(px(8.))
                    .h(px(8.))
                    .rounded_full()
                    .bg(color)
                    .into_any_element(),
                RequestSaveState::Edited => svg()
                    .path(crate::assets::ASTERISK)
                    .w(px(12.))
                    .h(px(12.))
                    .text_color(color)
                    .into_any_element(),
                RequestSaveState::NoTarget => svg()
                    .path(crate::assets::DRAFT_RING)
                    .w(px(12.))
                    .h(px(12.))
                    .text_color(color)
                    .into_any_element(),
                RequestSaveState::Failed(_) => svg()
                    .path(crate::assets::ALERT)
                    .w(px(12.))
                    .h(px(12.))
                    .text_color(color)
                    .into_any_element(),
            };
            (format!("request-tab-dot-{state}-{id}"), glyph)
        }
    };
    let tooltip = status_tooltip(summary);
    let marker = div()
        .id(SharedString::from(format!("request-tab-dot-{id}")))
        .debug_selector(move || selector)
        .flex_none()
        // A fixed width keeps the title where it was when the state changes.
        .w(px(12.))
        .flex()
        .items_center()
        .justify_center()
        .opacity(if active { 1. } else { 0.6 })
        .child(glyph);
    marker.tooltip(move |_, cx| {
        let text = tooltip.clone();
        cx.new(move |_| super::ui::TextTooltip::new(text)).into()
    })
}

/// One line naming what the chip's marker is doing, for its tooltip.
pub(super) fn status_tooltip(summary: &TabSummary) -> String {
    match summary.activity {
        TabActivity::Running => i18n::t(Key::TabTooltipRunning).to_owned(),
        TabActivity::Connected => i18n::t(Key::TabTooltipConnected).to_owned(),
        TabActivity::FailedRecently => i18n::t(Key::TabTooltipFailed).to_owned(),
        TabActivity::Idle => save_state_tooltip(&summary.save_state),
    }
}

/// One line naming a chip's save state for its dot's tooltip.
fn save_state_tooltip(state: &RequestSaveState) -> String {
    match state {
        RequestSaveState::Clean => i18n::t(Key::TabTooltipSaved).to_owned(),
        RequestSaveState::Edited => i18n::t(Key::TabTooltipUnsaved).to_owned(),
        RequestSaveState::NoTarget => i18n::t(Key::TabTooltipDraft).to_owned(),
        RequestSaveState::Failed(message) => {
            i18n::msg(MessageKey::TabTooltipSaveFailed, &[message])
        }
    }
}

/// The action menu for one tab, anchored under its chip.
///
/// The panel is deferred so it paints above the strip instead of being clipped
/// by the scroller's viewport, and anchored so a menu opened from a tab near
/// the right edge stays inside the window instead of running off it. It takes
/// focus while open, which is what lets `Escape` reach it even when an editor
/// field had focus: a text field's own `Cancel` binding would win against a
/// root-level action.
fn tab_menu(
    shell: Entity<AppShell>,
    id: TabId,
    focus: Option<FocusHandle>,
    save_action: Option<TabSaveAction>,
    can_close_others: bool,
    can_close_to_left: bool,
    can_close_to_right: bool,
) -> AnyElement {
    let close_state = shell.clone();
    let others_state = shell.clone();
    let left_state = shell.clone();
    let right_state = shell.clone();
    let all_state = shell.clone();
    let save_state = shell.clone();
    let outside_state = shell.clone();
    let escape_state = shell.clone();

    let panel = div()
        .id("tab-menu")
        .debug_selector(|| "tab-menu".to_owned())
        .key_context("TabMenu")
        .flex()
        .flex_col()
        .gap(px(2.))
        .w(px(168.))
        .p(space::S4)
        .rounded(radius::OVERLAY)
        .bg(theme::surface::overlay())
        .border_1()
        .border_color(theme::border::default())
        // A click inside the menu belongs to the menu, not to the shell's
        // dismissal pass. The menu also occludes the mouse, so its padding
        // presses do not reach the strip underneath.
        .on_click(|_, _, cx| cx.stop_propagation())
        .occlude()
        .on_mouse_down_out(move |_, window, cx| {
            outside_state.update(cx, |shell, cx| {
                shell.close_tab_menu(cx);
                let state = shell.state.clone();
                state.update(cx, |state, cx| state.focus_active_editor(window, cx));
            });
        })
        .on_key_down(move |event, window, cx| {
            if event.keystroke.key == "escape" {
                cx.stop_propagation();
                escape_state.update(cx, |shell, cx| {
                    shell.close_tab_menu(cx);
                    let state = shell.state.clone();
                    state.update(cx, |state, cx| state.focus_active_editor(window, cx));
                });
            }
        })
        .child(menu_action(
            SharedString::from("tab-menu-close"),
            i18n::t(Key::CommonClose),
            false,
            move |_, window, cx| {
                close_state.update(cx, |shell, cx| {
                    shell.close_tab(id, cx);
                    let state = shell.state.clone();
                    state.update(cx, |state, cx| state.focus_active_editor(window, cx));
                });
            },
        ))
        // A bulk action with nothing to close is left out rather than dimmed:
        // the menu lists what it can do now. A lone tab has no others, the
        // first tab has nothing to its left, and the last tab has nothing to
        // its right.
        .children(can_close_others.then(|| {
            menu_action(
                SharedString::from("tab-menu-close-others"),
                i18n::t(Key::TabMenuCloseOthers),
                false,
                move |_, window, cx| {
                    others_state.update(cx, |shell, cx| {
                        shell.close_other_tabs(id, cx);
                        let state = shell.state.clone();
                        state.update(cx, |state, cx| state.focus_active_editor(window, cx));
                    });
                },
            )
        }))
        .children(can_close_to_left.then(|| {
            menu_action(
                SharedString::from("tab-menu-close-left"),
                i18n::t(Key::TabMenuCloseLeft),
                false,
                move |_, window, cx| {
                    left_state.update(cx, |shell, cx| {
                        shell.close_tabs_to_the_left(id, cx);
                        let state = shell.state.clone();
                        state.update(cx, |state, cx| state.focus_active_editor(window, cx));
                    });
                },
            )
        }))
        .children(can_close_to_right.then(|| {
            menu_action(
                SharedString::from("tab-menu-close-right"),
                i18n::t(Key::TabMenuCloseRight),
                false,
                move |_, window, cx| {
                    right_state.update(cx, |shell, cx| {
                        shell.close_tabs_to_the_right(id, cx);
                        let state = shell.state.clone();
                        state.update(cx, |state, cx| state.focus_active_editor(window, cx));
                    });
                },
            )
        }))
        // Every tab's menu offers this, even a lone tab's: closing the last
        // tab is exactly what returns to the welcome screen.
        .child(context_menu::item_row(&close_all_tabs_item(all_state)))
        .children(
            save_action
                .map(|action| {
                    let (selector, label) = match action {
                        TabSaveAction::Save => ("tab-menu-save", i18n::t(Key::CommonSave)),
                        TabSaveAction::SaveAs => ("tab-menu-save-as", i18n::t(Key::TabMenuSaveAs)),
                    };
                    vec![
                        menu_separator(),
                        menu_action(
                            SharedString::from(selector),
                            label,
                            false,
                            move |_, window, cx| {
                                save_state.update(cx, |shell, cx| {
                                    shell.save_tab(id, window, cx);
                                    // The dialog focuses its own name field; a write
                                    // leaves focus to the editor that was saved.
                                    if !shell.widgets().save_picker_open() {
                                        let state = shell.state.clone();
                                        state.update(cx, |state, cx| {
                                            state.focus_active_editor(window, cx)
                                        });
                                    }
                                });
                            },
                        ),
                    ]
                })
                .into_iter()
                .flatten(),
        );

    let panel = match focus {
        Some(focus) => panel.track_focus(&focus),
        None => panel,
    };

    // The anchoring container is pinned to the chip's top-left first. Left to
    // the chip's own flex line, an absolute child without insets takes its
    // static position from that line, which centers it vertically and would
    // put the menu over the chip instead of under it.
    gpui::deferred(
        div().absolute().top_0().left_0().child(
            gpui::anchored()
                .offset(point(
                    px(0.),
                    px(f32::from(layout::CONTROL_COMPACT) + f32::from(space::S2)),
                ))
                .child(panel),
        ),
    )
    .with_priority(10)
    .into_any_element()
}

/// The Close All Tabs row.
///
/// Built from the shared menu model rather than inline so the destructive mark
/// is part of the row's data, which the menu test can pin without reading
/// painted colors.
pub(crate) fn close_all_tabs_item(shell: Entity<AppShell>) -> ContextMenuItem {
    ContextMenuItem::new(
        "tab-menu-close-all",
        i18n::t(Key::TabMenuCloseAll),
        true,
        move |window, cx| {
            shell.update(cx, |shell, cx| {
                shell.close_all_tabs(cx);
                let state = shell.state.clone();
                state.update(cx, |state, cx| state.focus_active_editor(window, cx));
            });
        },
    )
    .destructive()
}

/// How far above the strip's bottom edge the flare starts to open. The chip's
/// side stays straight above it, so the curve reads as the tab opening out onto
/// the line rather than as a bevel at the last pixel.
const FLARE_RISE: Pixels = px(20.);

/// One bottom corner of a chip, opening outward onto the strip's line.
///
/// Every chip draws both of them: the flare is the tab's body spreading out at
/// its foot, and every tab has a body, so the shape belongs to the tab rather
/// than to its state.
///
/// Painted as a filled path rather than carved from a square. The fill has to
/// leave the chip's side with a vertical tangent, ease outward over most of the
/// tab's height, and meet the strip's bottom edge with a horizontal one; a
/// quarter circle of the same reach matches the foot but joins the side at full
/// curvature and stays within a pixel of it until its last two, which reads as
/// a small step rather than a curve. The flare hangs outside the chip's box,
/// which is why each chip sits in a slot that pads half a tab gap on either
/// side and clips there (see `slot`).
fn flare(fill: Rgba, left: bool) -> impl IntoElement {
    let reach = radius::TAB_FLARE;
    let side = if left { -1. } else { 1. };
    let flare = canvas(
        move |bounds, _, _| {
            // Local coordinates: x = 0 is the chip's side, y = 0 is the top of
            // the rise and y = `FLARE_RISE` is the strip's bottom edge.
            let anchor = if left {
                px(f32::from(bounds.origin.x) + f32::from(bounds.size.width))
            } else {
                bounds.origin.x
            };
            let x = |offset: f32| px(f32::from(anchor) + side * offset);
            let y = |offset: f32| px(f32::from(bounds.origin.y) + offset);
            let mut path = PathBuilder::fill();
            path.move_to(point(x(0.), y(0.)));
            path.curve_to(
                point(x(f32::from(reach)), y(f32::from(FLARE_RISE))),
                point(x(0.), y(f32::from(FLARE_RISE))),
            );
            path.line_to(point(x(0.), y(f32::from(FLARE_RISE))));
            path.close();
            path.build().ok()
        },
        move |_, path, window, _| {
            if let Some(path) = path {
                window.paint_path(path, fill);
            }
        },
    )
    .absolute()
    .bottom_0()
    .w(reach)
    .h(FLARE_RISE);
    if left {
        flare.left(px(-f32::from(reach)))
    } else {
        flare.right(px(-f32::from(reach)))
    }
}

/// The per-chip close control. Every chip shows one and every one of them
/// closes its chip; the click only stops there, so the chip underneath is not
/// activated on the way past.
fn close_control(shell: Entity<AppShell>, id: TabId) -> AnyElement {
    div()
        .id(SharedString::from(format!("request-tab-close-{id}")))
        .debug_selector(|| "request-tab-close".to_owned())
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .w(px(14.))
        .h(type_role::MICRO.line_height())
        .rounded(radius::ROW)
        .cursor_pointer()
        .text_role(type_role::MICRO)
        .text_color(theme::text::tertiary())
        .hover(|style| {
            style
                .bg(theme::interaction::hover_wash())
                .text_color(theme::text::primary())
        })
        // The pressed wash is stronger than the hover wash, so holding the
        // control down stays visible even when the click opens a confirmation
        // instead of closing immediately.
        .active(|style| {
            style
                .bg(theme::interaction::pressed_wash())
                .text_color(theme::text::primary())
        })
        .child("×")
        .on_click(move |_, _, cx| {
            // Closing must not also activate the chip underneath.
            cx.stop_propagation();
            shell.update(cx, |shell, cx| shell.close_tab(id, cx));
        })
        .into_any_element()
}

/// Confirmation shown before closing a tab whose unsaved draft has content.
pub(crate) fn close_confirmation_modal(
    widgets: &ShellWidgets,
    shell: Entity<AppShell>,
    app: &AppState,
) -> AnyElement {
    // A bulk close asks once for the whole range; a single close names the tab
    // whose draft would be lost.
    let (heading, message) = match widgets.pending_close_range() {
        Some((total, discards)) => (
            i18n::msg(MessageKey::CloseTabsHeading, &[&total]),
            i18n::msg(MessageKey::CloseTabsMessage, &[&discards, &total]),
        ),
        None => (
            i18n::t(Key::CloseTabHeading).to_owned(),
            i18n::msg(
                MessageKey::CloseTabMessage,
                &[&app.pending_close_title(widgets).unwrap_or_default()],
            ),
        ),
    };
    let dismiss_shell = shell.clone();
    let dismiss = std::rc::Rc::new(move |window: &mut Window, cx: &mut gpui::App| {
        dismiss_shell.update(cx, |shell, cx| {
            shell.cancel_close(cx);
            let state = shell.state.clone();
            state.update(cx, |state, cx| state.focus_active_editor(window, cx));
        });
    });
    let cancel = dismiss.clone();
    let confirm_shell = shell;

    super::ui::modal(
        "close-confirmation",
        crate::metrics::modal::NARROW,
        move |window, cx| dismiss(window, cx),
    )
    .title(heading)
    .subtitle(message)
    .actions(
        div()
            .flex()
            .items_center()
            .justify_end()
            .gap(space::S8)
            .child(
                super::ui::overlay_button("close-confirmation-cancel", i18n::t(Key::CommonCancel))
                    .debug_selector(|| "close-confirmation-cancel".to_owned())
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        (cancel)(window, cx);
                    }),
            )
            .child(
                super::ui::overlay_button(
                    "close-confirmation-confirm",
                    i18n::t(Key::CloseTabConfirm),
                )
                .debug_selector(|| "close-confirmation-confirm".to_owned())
                .text_color(theme::status::danger())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    confirm_shell.update(cx, |shell, cx| shell.confirm_close(cx));
                }),
            ),
    )
    .into_any_element()
}

/// The trailing add control opens a blank tab.
///
/// It follows the chips rather than the window controls: same height, same top
/// edge, same baseline. A press on it reads as the end of the tab run, not as
/// one more caption button, so the add control keeps the chips' compact size
/// while the window controls keep theirs.
fn add_control(shell: Entity<AppShell>) -> AnyElement {
    div()
        .id("new-tab")
        .debug_selector(|| "new-tab".to_owned())
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .w(layout::CONTROL_COMPACT)
        .h(layout::CONTROL_COMPACT)
        .rounded(radius::CONTROL)
        .cursor_pointer()
        .bg(theme::interaction::transparent())
        .hover(|style| style.bg(theme::interaction::hover_wash()))
        .active(|style| style.bg(theme::interaction::pressed_wash()))
        .tooltip(|_, cx| {
            cx.new(|_| TabTooltip {
                label: i18n::t(Key::TabNew).to_owned(),
                debug_selector: None,
            })
            .into()
        })
        .on_click(move |_, window, cx| {
            shell.update(cx, |shell, cx| shell.new_tab(window, cx));
        })
        .child(
            svg()
                .path(crate::assets::PLUS)
                .w(layout::ICON)
                .h(layout::ICON)
                .text_color(theme::text::secondary()),
        )
        .into_any_element()
}

/// Hover text for a tab-strip control.
struct TabTooltip {
    label: String,
    /// Test-visible selector, set for hints a test needs to find.
    debug_selector: Option<&'static str>,
}

impl Render for TabTooltip {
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
