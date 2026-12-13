//! macOS window placement.
//!
//! The visible frame of an `NSScreen` excludes the menu bar and the Dock.
//! gpui has no equivalent, so the default and restored window frames are
//! derived here and then clamped into that area. The AppKit query is a thin
//! wrapper; the sizing and clamping rules are pure functions with unit tests.

use gpui::{Bounds, Pixels, Size, point, px, size};

/// How much of the visible area a clean launch may occupy. Four fifths is the
/// round ratio closest to the window size that reads well on a laptop display.
const VISIBLE_FRACTION: f32 = 0.8;

/// A screen's usable area, with the origin moved to the top-left of the full
/// screen and the menu bar / Dock insets removed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ScreenArea {
    /// The screen's full size, in logical pixels.
    pub(crate) full: Size<Pixels>,
    /// The usable area within the screen.
    pub(crate) visible: Bounds<Pixels>,
}

impl ScreenArea {
    /// Builds a screen area from AppKit frame rectangles, whose origin is the
    /// bottom-left corner and whose Y axis points up.
    fn from_frames(full: (f64, f64, f64, f64), visible: (f64, f64, f64, f64)) -> Self {
        let (full_x, full_y, full_w, full_h) = full;
        let (vis_x, vis_y, vis_w, vis_h) = visible;
        let left = vis_x - full_x;
        let top = (full_y + full_h) - (vis_y + vis_h);
        Self {
            full: size(px(full_w as f32), px(full_h as f32)),
            visible: Bounds::new(
                point(px(left as f32), px(top as f32)),
                size(px(vis_w as f32), px(vis_h as f32)),
            ),
        }
    }
}

/// The frame a clean launch should use: 80% of the visible area, capped at the
/// preferred size and floored at the minimum, centered in the visible area.
pub(crate) fn default_bounds(
    visible: Bounds<Pixels>,
    preferred: Size<Pixels>,
    minimum: Size<Pixels>,
) -> Bounds<Pixels> {
    let width = fit_dimension(visible.size.width, preferred.width, minimum.width);
    let height = fit_dimension(visible.size.height, preferred.height, minimum.height);
    Bounds::centered_at(visible.center(), size(width, height))
}

fn fit_dimension(available: Pixels, preferred: Pixels, minimum: Pixels) -> Pixels {
    let target = (available * VISIBLE_FRACTION).min(preferred).max(minimum);
    target.min(available).max(px(0.))
}

/// Moves and shrinks `frame` until it lies inside `visible`, keeping the
/// minimum size whenever the visible area can hold it.
pub(crate) fn clamp_frame(
    frame: Bounds<Pixels>,
    visible: Bounds<Pixels>,
    minimum: Size<Pixels>,
) -> Bounds<Pixels> {
    let width = frame
        .size
        .width
        .min(visible.size.width)
        .max(minimum.width.min(visible.size.width));
    let height = frame
        .size
        .height
        .min(visible.size.height)
        .max(minimum.height.min(visible.size.height));

    let max_x = visible.origin.x + visible.size.width - width;
    let max_y = visible.origin.y + visible.size.height - height;
    let x = frame
        .origin
        .x
        .max(visible.origin.x)
        .min(max_x.max(visible.origin.x));
    let y = frame
        .origin
        .y
        .max(visible.origin.y)
        .min(max_y.max(visible.origin.y));

    Bounds::new(point(x, y), size(width, height))
}

/// The usable area of the display a frame should be clamped into. The screen
/// with the largest overlap with the frame wins; a frame that intersects no
/// screen (or a platform without screens) returns `None`.
pub(crate) fn visible_area_for(frame: Bounds<Pixels>) -> Option<Bounds<Pixels>> {
    screens()
        .into_iter()
        .map(|screen| screen.visible)
        .filter(|visible| overlap(visible, &frame) > 0.)
        .max_by(|left, right| {
            overlap(left, &frame)
                .partial_cmp(&overlap(right, &frame))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
}

/// The primary screen's usable area: the screen with the menu bar, which is
/// also the one gpui centers its default bounds on.
pub(crate) fn primary_visible_area() -> Option<Bounds<Pixels>> {
    screens().first().map(|screen| screen.visible)
}

fn overlap(left: &Bounds<Pixels>, right: &Bounds<Pixels>) -> f32 {
    let width = (left.origin.x + left.size.width).min(right.origin.x + right.size.width)
        - left.origin.x.max(right.origin.x);
    let height = (left.origin.y + left.size.height).min(right.origin.y + right.size.height)
        - left.origin.y.max(right.origin.y);
    if width > px(0.) && height > px(0.) {
        f32::from(width) * f32::from(height)
    } else {
        0.
    }
}

/// The screens connected right now, in AppKit order. Index 0 is the primary
/// screen.
pub(crate) fn screens() -> Vec<ScreenArea> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NsPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NsSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NsRect {
        origin: NsPoint,
        size: NsSize,
    }

    use objc::runtime::Object;
    use objc::{class, msg_send, sel, sel_impl};

    // SAFETY: AppKit's screen list is read on the main thread during window
    // construction. The returned objects are autoreleased by AppKit and only
    // the two geometry rectangles are copied out.
    unsafe {
        let array: *mut Object = msg_send![class!(NSScreen), screens];
        if array.is_null() {
            return Vec::new();
        }
        let count: usize = msg_send![array, count];
        (0..count)
            .map(|index| {
                let screen: *mut Object = msg_send![array, objectAtIndex: index];
                let full: NsRect = msg_send![screen, frame];
                let visible: NsRect = msg_send![screen, visibleFrame];
                ScreenArea::from_frames(
                    (
                        full.origin.x,
                        full.origin.y,
                        full.size.width,
                        full.size.height,
                    ),
                    (
                        visible.origin.x,
                        visible.origin.y,
                        visible.size.width,
                        visible.size.height,
                    ),
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visible() -> Bounds<Pixels> {
        // A 1440 x 900 laptop with a 25 px menu bar and an 85 px Dock.
        Bounds::new(point(px(0.), px(25.)), size(px(1440.), px(790.)))
    }

    #[test]
    fn a_clean_launch_takes_four_fifths_of_the_visible_area() {
        let bounds = default_bounds(
            visible(),
            size(px(1280.), px(800.)),
            size(px(1080.), px(600.)),
        );
        // 80% of 1440 x 790 is 1152 x 632.
        assert_eq!(bounds.size, size(px(1152.), px(632.)));
        assert_eq!(bounds.center(), visible().center());
        assert!(bounds.origin.y >= px(25.));
        assert!(bounds.origin.y + bounds.size.height <= px(815.));
    }

    #[test]
    fn a_large_display_caps_the_default_at_the_preferred_size() {
        let big = Bounds::new(point(px(0.), px(25.)), size(px(2560.), px(1350.)));
        let bounds = default_bounds(big, size(px(1280.), px(800.)), size(px(1080.), px(600.)));
        assert_eq!(bounds.size, size(px(1280.), px(800.)));
    }

    #[test]
    fn a_small_visible_area_never_outputs_more_than_it_holds() {
        let small = Bounds::new(point(px(0.), px(25.)), size(px(900.), px(500.)));
        let bounds = default_bounds(small, size(px(1280.), px(800.)), size(px(1080.), px(600.)));
        assert_eq!(bounds.size, small.size);
    }

    #[test]
    fn a_frame_below_the_dock_is_moved_above_it() {
        let frame = Bounds::new(point(px(100.), px(400.)), size(px(1280.), px(800.)));
        let clamped = clamp_frame(frame, visible(), size(px(1080.), px(600.)));
        assert_eq!(clamped.size.height, px(790.));
        assert_eq!(clamped.origin.y, px(25.));
        assert!(clamped.origin.y + clamped.size.height <= px(815.));
    }

    #[test]
    fn a_frame_off_to_the_left_is_moved_inside() {
        let frame = Bounds::new(point(px(-300.), px(100.)), size(px(1280.), px(700.)));
        let clamped = clamp_frame(frame, visible(), size(px(1080.), px(600.)));
        assert_eq!(clamped.origin.x, px(0.));
        assert_eq!(clamped.size, size(px(1280.), px(700.)));
    }

    #[test]
    fn a_frame_on_a_negative_origin_display_is_preserved_when_it_fits() {
        let secondary = Bounds::new(point(px(-1920.), px(0.)), size(px(1920.), px(1080.)));
        let frame = Bounds::new(point(px(-1900.), px(40.)), size(px(1280.), px(800.)));
        let clamped = clamp_frame(frame, secondary, size(px(1080.), px(600.)));
        assert_eq!(clamped, frame);
    }

    #[test]
    fn appkit_insets_are_measured_from_the_top_left() {
        let area = ScreenArea::from_frames((0., 0., 1440., 900.), (0., 85., 1440., 790.));
        assert_eq!(area.full, size(px(1440.), px(900.)));
        assert_eq!(area.visible.origin, point(px(0.), px(25.)));
        assert_eq!(area.visible.size, size(px(1440.), px(790.)));
    }
}
