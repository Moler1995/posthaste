//! Type, spacing, radius, and control geometry tokens.
//!
//! These are the metric companions to the color roles in [`crate::theme`].
//! Views should name a role instead of hard-coding a size, gap, or radius:
//!
//! ```ignore
//! use crate::metrics::{space, type_role, TypeStyle as _};
//!
//! div().p(space::S16).gap(space::S8).child(
//!     div()
//!         .text_role(type_role::BODY)
//!         .text_color(theme::text::primary())
//!         .child("Body"),
//! );
//! ```
//!
//! gpui 0.2.2 has no text-transform or letter-spacing support, so the section
//! role supplies size, line height, and weight; callers render the catalogue's
//! copy as it is, in sentence case.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

use gpui::{Font, FontFallbacks, FontFeatures, FontWeight, Pixels, Styled, font, px};
use posthaste_core::preferences::{DEFAULT_FONT_SIZE, MAX_FONT_SIZE, MIN_FONT_SIZE};

/// Fallback UI face, used until the host's installed families are known and
/// whenever resolution does not run (tests, headless harnesses). Resolution
/// normally replaces it with a family the platform font database reported.
#[cfg(target_os = "windows")]
const UI_FONT_FALLBACK: &str = "Segoe UI";
#[cfg(target_os = "macos")]
const UI_FONT_FALLBACK: &str = "Helvetica Neue";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const UI_FONT_FALLBACK: &str = "DejaVu Sans";

/// Fallback code face, resolved the same way as [`UI_FONT_FALLBACK`].
#[cfg(target_os = "windows")]
const MONO_FONT_FALLBACK: &str = "Consolas";
#[cfg(target_os = "macos")]
const MONO_FONT_FALLBACK: &str = "Menlo";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const MONO_FONT_FALLBACK: &str = "DejaVu Sans Mono";

/// Interface families, most native first. Every entry is a family the
/// platform commonly installs; the first one present wins.
#[cfg(target_os = "windows")]
const UI_FONT_PREFERENCES: &[&str] = &["Segoe UI", "Tahoma", "Arial"];
#[cfg(target_os = "macos")]
const UI_FONT_PREFERENCES: &[&str] = &[
    ".AppleSystemUIFont",
    "SF Pro Text",
    "Helvetica Neue",
    "Helvetica",
];
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const UI_FONT_PREFERENCES: &[&str] = &[
    "Ubuntu",
    "Cantarell",
    "Adwaita Sans",
    "Noto Sans",
    "DejaVu Sans",
    "Liberation Sans",
];

/// Code families, most native first.
#[cfg(target_os = "windows")]
const MONO_FONT_PREFERENCES: &[&str] = &["Consolas", "Cascadia Mono", "Courier New"];
#[cfg(target_os = "macos")]
const MONO_FONT_PREFERENCES: &[&str] = &["Menlo", "SF Mono", "Monaco"];
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const MONO_FONT_PREFERENCES: &[&str] = &[
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Ubuntu Mono",
    "Noto Sans Mono",
];

/// Second tier, tried before accepting an arbitrary installed family.
#[cfg(target_os = "windows")]
const UI_FONT_SECOND_TIER: &[&str] = &["Tahoma", "Arial"];
#[cfg(target_os = "macos")]
const UI_FONT_SECOND_TIER: &[&str] = &["Helvetica Neue", "Helvetica"];
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const UI_FONT_SECOND_TIER: &[&str] = &["Noto Sans", "DejaVu Sans", "Liberation Sans"];

#[cfg(target_os = "windows")]
const MONO_FONT_SECOND_TIER: &[&str] = &["Cascadia Mono", "Courier New"];
#[cfg(target_os = "macos")]
const MONO_FONT_SECOND_TIER: &[&str] = &["Menlo", "Monaco"];
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const MONO_FONT_SECOND_TIER: &[&str] = &["DejaVu Sans Mono", "Liberation Mono"];

/// Where a selected family came from. Reported in the startup log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FamilySource {
    /// The face bundled with the application.
    Bundled,
    /// The platform's native or most preferred face.
    Preferred,
    /// A documented fallback face.
    SecondTier,
    /// Any installed family that is not an icon or symbol face.
    Other,
}

/// Installed Han families, most native first. The first one present draws
/// characters outside the bundled companion's coverage.
const HAN_FALLBACK_PREFERENCES: &[&str] = &[
    "Microsoft YaHei UI",
    "Microsoft YaHei",
    "PingFang SC",
    "Hiragino Sans GB",
    "Noto Sans CJK SC",
    "Noto Sans SC",
    "Source Han Sans SC",
    "WenQuanYi Micro Hei",
    "WenQuanYi Zen Hei",
];

/// A resolved font family and where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FamilyChoice {
    pub family: String,
    pub source: FamilySource,
}

/// Picks the first family the host reports, trying `preferences`, then
/// `second_tier`, then any installed family that is not an icon or symbol
/// face. Matching ignores ASCII case; the returned spelling is the host's.
pub fn select_family(
    available: &[String],
    preferences: &[&str],
    second_tier: &[&str],
) -> Option<FamilyChoice> {
    let find = |wanted: &str| {
        available
            .iter()
            .find(|family| family.eq_ignore_ascii_case(wanted))
            .cloned()
    };

    for (families, source) in [
        (preferences, FamilySource::Preferred),
        (second_tier, FamilySource::SecondTier),
    ] {
        for wanted in families {
            if let Some(family) = find(wanted) {
                return Some(FamilyChoice { family, source });
            }
        }
    }

    let mut candidates: Vec<&String> = available
        .iter()
        .filter(|family| !looks_like_an_icon_face(family))
        .collect();
    candidates.sort_by_key(|family| family.to_ascii_lowercase());
    candidates.first().map(|family| FamilyChoice {
        family: (*family).clone(),
        source: FamilySource::Other,
    })
}

/// Faces that carry glyphs for icons rather than text. Accepting one as a
/// text family renders unreadable interface text.
fn looks_like_an_icon_face(family: &str) -> bool {
    let family = family.to_ascii_lowercase();
    ["icon", "emoji", "symbol", "dingbat", "wingding", "webding"]
        .iter()
        .any(|marker| family.contains(marker))
}

/// Process-wide families, installed once from the host's font database.
static UI_FAMILY: OnceLock<&'static str> = OnceLock::new();
static MONO_FAMILY: OnceLock<&'static str> = OnceLock::new();
static UI_FALLBACKS: OnceLock<FontFallbacks> = OnceLock::new();
static MONO_FALLBACKS: OnceLock<FontFallbacks> = OnceLock::new();

/// Picks the interface family: the bundled companion when the text system
/// reported it, otherwise the platform's preferred UI face.
fn choose_interface_family(available: &[String]) -> FamilyChoice {
    if available
        .iter()
        .any(|family| family.eq_ignore_ascii_case(crate::fonts::FAMILY))
    {
        return FamilyChoice {
            family: crate::fonts::FAMILY.to_owned(),
            source: FamilySource::Bundled,
        };
    }
    select_family(available, UI_FONT_PREFERENCES, UI_FONT_SECOND_TIER).unwrap_or_else(|| {
        FamilyChoice {
            family: UI_FONT_FALLBACK.to_owned(),
            source: FamilySource::Other,
        }
    })
}

/// Every installed Han family from the preference list, in preference order.
/// The first one is the launch's Han fallback.
fn installed_han_families(available: &[String]) -> Vec<String> {
    HAN_FALLBACK_PREFERENCES
        .iter()
        .filter(|wanted| {
            available
                .iter()
                .any(|family| family.eq_ignore_ascii_case(wanted))
        })
        .map(|wanted| (*wanted).to_owned())
        .collect()
}

/// Resolves the interface and code families from the host's installed
/// families and logs the result. Call once per launch, after the bundled face
/// is registered, before the first window renders. Later calls are ignored.
pub fn install_fonts(available: &[String]) {
    let interface = choose_interface_family(available);
    let mono = select_family(available, MONO_FONT_PREFERENCES, MONO_FONT_SECOND_TIER).unwrap_or(
        FamilyChoice {
            family: MONO_FONT_FALLBACK.to_owned(),
            source: FamilySource::Other,
        },
    );
    let han = installed_han_families(available);

    let ui_family: &'static str = Box::leak(interface.family.clone().into_boxed_str());
    let _ = UI_FAMILY.set(ui_family);
    let mono_family: &'static str = Box::leak(mono.family.clone().into_boxed_str());
    let _ = MONO_FAMILY.set(mono_family);

    // Both chains are built here, once, from the host's Han families. The
    // same list serves interface and code text: what is missing from the
    // companion is a Han glyph, and the first installed Han family draws it.
    let _ = UI_FALLBACKS.set(FontFallbacks::from_fonts(han.clone()));
    let _ = MONO_FALLBACKS.set(FontFallbacks::from_fonts(han.clone()));

    tracing::info!(
        interface = %interface.family,
        source = ?interface.source,
        companion_registered = interface.source == FamilySource::Bundled,
        mono = %mono.family,
        mono_source = ?mono.source,
        han_fallback = han.first().map(String::as_str).unwrap_or("none"),
        "resolved font families"
    );
}

/// The interface family for this launch.
pub fn ui_font() -> &'static str {
    UI_FAMILY.get().copied().unwrap_or(UI_FONT_FALLBACK)
}

/// The code family for this launch.
pub fn mono_font() -> &'static str {
    MONO_FAMILY.get().copied().unwrap_or(MONO_FONT_FALLBACK)
}

/// The explicit fallback chain for interface or code text. Empty before
/// [`install_fonts`] runs, which is the test and headless case.
fn fallbacks(is_mono: bool) -> FontFallbacks {
    let slot = if is_mono {
        &MONO_FALLBACKS
    } else {
        &UI_FALLBACKS
    };
    slot.get().cloned().unwrap_or_default()
}

/// Builds the complete font for a role: family, weight, and fallback chain.
pub fn role_font(role: TypeRole) -> Font {
    let mut face = font(if role.is_mono() {
        mono_font()
    } else {
        ui_font()
    });
    face.weight = role.weight();
    face.fallbacks = Some(fallbacks(role.is_mono()));
    face
}

/// The face for a numeric readout: the role's font with tabular figures.
///
/// The feature set is assigned to the same [`Font`] that carries the family,
/// weight, and fallback chain, because a later `font()` call would replace the
/// whole face and `font_weight()` would not preserve features. Tabular figures
/// put every digit on the same advance, so a readout's neighbours keep their
/// place while the value grows; declared widths, not this feature, are what
/// hold the column when the face has no `tnum`.
fn role_font_numeric(role: TypeRole) -> Font {
    let mut face = role_font(role);
    face.features = FontFeatures(Arc::new(vec![("tnum".to_owned(), 1)]));
    face
}

/// A named typographic role.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TypeRole {
    size: f32,
    line_height: f32,
    weight: FontWeight,
    mono: bool,
}

impl TypeRole {
    const fn new(size: f32, line_height: f32, weight: FontWeight, mono: bool) -> Self {
        Self {
            size,
            line_height,
            weight,
            mono,
        }
    }

    pub fn size(self) -> Pixels {
        px(self.size)
    }

    pub fn line_height(self) -> Pixels {
        px(self.line_height)
    }

    pub fn weight(self) -> FontWeight {
        self.weight
    }

    pub fn is_mono(self) -> bool {
        self.mono
    }
}

/// The documented type scale. Views name a subset; the full scale stays
/// available so new components do not invent their own sizes.
#[allow(dead_code)]
pub mod type_role {
    use super::TypeRole;
    use gpui::FontWeight;

    /// Once-per-surface heading, such as the welcome panel's title. Larger than
    /// a pane title because it heads a whole surface rather than a region.
    pub const DISPLAY: TypeRole = TypeRole::new(20., 28., FontWeight::SEMIBOLD, false);
    /// Persistent pane-region label.
    pub const PANE_TITLE: TypeRole = TypeRole::new(16., 24., FontWeight::SEMIBOLD, false);
    /// `Headers`, `Body`, `History` — sentence-case copy at the call site.
    pub const SECTION: TypeRole = TypeRole::new(13., 20., FontWeight::SEMIBOLD, false);
    /// Sidebar collection, folder, request, and environment labels. Compact
    /// enough that navigation does not outgrow the section headers above it.
    pub const SIDEBAR_ITEM: TypeRole = TypeRole::new(13., 20., FontWeight::NORMAL, false);
    /// Default UI text, with the 1.64 line height wrapped prose needs.
    pub const BODY: TypeRole = TypeRole::new(14., 23., FontWeight::NORMAL, false);
    /// Body copy that must stand out from the prose around it, such as an
    /// emphasized value. The only 600 body label.
    pub const BODY_STRONG: TypeRole = TypeRole::new(14., 23., FontWeight::SEMIBOLD, false);
    /// A text field's value in the interface family. Its 22 px line height plus
    /// the control's vertical padding keeps the standard 32 px control height,
    /// one pixel below `BODY` so a single-line field never outgrows its shell.
    pub const FIELD: TypeRole = TypeRole::new(14., 22., FontWeight::NORMAL, false);
    /// Search and inline rename fields inside the compact sidebar surface.
    pub const FIELD_COMPACT: TypeRole = TypeRole::new(13., 20., FontWeight::NORMAL, false);
    /// Duration, size, timestamps, hints.
    pub const META: TypeRole = TypeRole::new(13., 20., FontWeight::NORMAL, false);
    /// Badges and shortcut hints. The weight is the body weight: the many small
    /// labels (tab captions, hints, counters) carried semibold and made a dense
    /// row read heavier than its hierarchy needed, so only the section eyebrows
    /// above them stay semibold. The 1.5 line height keeps wrapped Chinese from
    /// touching its neighbours.
    pub const MICRO: TypeRole = TypeRole::new(12., 18., FontWeight::NORMAL, false);
    /// A small label that must stand out inside micro copy, such as a matched
    /// variable name. The only 600 micro label.
    pub const MICRO_STRONG: TypeRole = TypeRole::new(12., 18., FontWeight::SEMIBOLD, false);
    /// URLs, JSON, and bodies.
    pub const CODE: TypeRole = TypeRole::new(14., 22., FontWeight::NORMAL, true);
    /// Header table and history rows.
    pub const CODE_COMPACT: TypeRole = TypeRole::new(13., 20., FontWeight::NORMAL, true);
    /// Button and tab labels. Same weight as body text: the control geometry
    /// (fill, border, hover wash) already sets them apart, and semibold labels
    /// made every action read as a heading.
    pub const CONTROL: TypeRole = TypeRole::new(13., 20., FontWeight::NORMAL, false);
    /// The one filled primary action on a surface, such as Send. The only 600
    /// control label.
    pub const ACTION: TypeRole = TypeRole::new(13., 20., FontWeight::SEMIBOLD, false);
    /// A lone glyph in an icon-sized control (`+`). A symbol has no lowercase
    /// body to carry it, so it sits a step above body text and keeps the
    /// semibold weight the other controls use.
    pub const GLYPH: TypeRole = TypeRole::new(18., 18., FontWeight::SEMIBOLD, false);
}

/// Process-wide editor font size, in logical pixels. It scales only the mono
/// code roles; control and row geometry stay fixed.
static EDITOR_FONT_SIZE: AtomicU32 = AtomicU32::new(DEFAULT_FONT_SIZE);

/// The current editor font size.
pub fn editor_font_size() -> u32 {
    EDITOR_FONT_SIZE.load(Ordering::Relaxed)
}

/// Clamps an editor font size to the supported range.
pub fn clamp_editor_font_size(size: u32) -> u32 {
    size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
}

/// Sets the editor font size, clamped to the supported range. Callers repaint
/// after changing it.
pub fn set_editor_font_size(size: u32) {
    // The font size is process-wide while the tests share one process; see
    // `crate::test_globals`.
    #[cfg(test)]
    if !crate::test_globals::may_change() {
        return;
    }
    EDITOR_FONT_SIZE.store(clamp_editor_font_size(size), Ordering::Relaxed);
}

/// Resolves a role against an editor font size.
///
/// `CODE` renders at the editor size and `CODE_COMPACT` one pixel below it,
/// floored at 11 px. Each keeps its documented line-height ratio. Non-mono
/// roles are returned unchanged, so pane titles, labels, and controls never
/// move with the preference.
pub fn resolve_type_role(role: TypeRole) -> TypeRole {
    resolved_role(role, editor_font_size())
}

fn resolved_role(role: TypeRole, editor_size: u32) -> TypeRole {
    if !role.is_mono() {
        return role;
    }
    let editor_size = clamp_editor_font_size(editor_size);
    let (base, size) = if role == type_role::CODE_COMPACT {
        (
            type_role::CODE_COMPACT,
            (editor_size.saturating_sub(1).max(11)) as f32,
        )
    } else {
        (type_role::CODE, editor_size as f32)
    };
    let ratio = base.line_height / base.size;
    TypeRole::new(size, size * ratio, role.weight, true)
}

/// Extends gpui's styled elements with role-based typography.
pub trait TypeStyle: Styled + Sized {
    /// Applies a role's size, line height, weight, and (for code) family.
    fn text_role(self, role: TypeRole) -> Self {
        let role = resolved_role(role, editor_font_size());
        styled_role(self, role, role_font(role))
    }

    /// Applies a role's metrics with tabular figures, for numeric readouts.
    /// Use this instead of [`Self::text_role`] wherever the value can grow
    /// from one digit count to another, such as a duration or a size.
    fn text_role_numeric(self, role: TypeRole) -> Self {
        let role = resolved_role(role, editor_font_size());
        styled_role(self, role, role_font_numeric(role))
    }
}

/// Applies a resolved role's metrics with `face`.
///
/// One `font()` call sets family, weight, and fallbacks together. A later
/// `font_family()` or `font_weight()` would leave the other fields from the
/// earlier call in place, which is how a role ends up with a family that no
/// longer matches its weight.
fn styled_role<T: Styled>(element: T, role: TypeRole, face: Font) -> T {
    element
        .font(face)
        .text_size(role.size())
        .line_height(role.line_height())
}

impl<T: Styled> TypeStyle for T {}

/// The 4 px spacing grid. Names are the pixel value. Views use the steps they
/// need; the grid stays complete.
#[allow(dead_code)]
pub mod space {
    use gpui::{Pixels, px};

    pub const S2: Pixels = px(2.);
    pub const S4: Pixels = px(4.);
    pub const S6: Pixels = px(6.);
    pub const S8: Pixels = px(8.);
    pub const S12: Pixels = px(12.);
    pub const S16: Pixels = px(16.);
    pub const S20: Pixels = px(20.);
    pub const S24: Pixels = px(24.);
    pub const S32: Pixels = px(32.);
}

/// Fixed component geometry. Views use the values their region needs; the
/// documented set stays complete.
#[allow(dead_code)]
pub mod layout {
    use gpui::{Pixels, px};

    /// Standard control height.
    pub const CONTROL: Pixels = px(32.);
    /// Compact control height.
    pub const CONTROL_COMPACT: Pixels = px(28.);
    /// List row height.
    pub const ROW: Pixels = px(30.);
    /// One collection-tree list item: the 30 px row plus the 2 px gap below it.
    /// The gap lives inside the item so a uniform list can lay items out without
    /// external spacing.
    pub const TREE_ROW: Pixels = px(32.);
    /// Caption row: the tab strip's row on Windows, matching the sidebar's
    /// brand row. Taller than the chips by more than the resize band, so the
    /// tabs keep a hand's width of air above them while the window controls
    /// stay at their usual height along the row's bottom edge.
    pub const CAPTION: Pixels = px(40.);
    /// Height of the caption row's window controls. They sit on the row's
    /// bottom edge; the stretch above them is the resize edge and the drag
    /// area's breathing room. The tab strip's add control takes the chips'
    /// compact height instead, so it lines up with them rather than with these.
    pub const CAPTION_CONTROL: Pixels = px(32.);
    /// Rendered size of a line icon. Glyph controls draw their marks at this
    /// size from the same asset style (one stroke, round caps), so the caption
    /// row and the request row read as one set.
    pub const ICON: Pixels = px(12.);
    /// Rendered size of a line icon in a control with room to spare, such as
    /// the command bar's accessory buttons. [`ICON`] is tuned to the caption
    /// cells, where the glyph shares the height with a 4 px resize band; a
    /// 28 px button beside a text field can carry a mark a third larger, and
    /// at [`ICON`] the command bar's icons read smaller than the text they sit
    /// next to.
    pub const ICON_ROOMY: Pixels = px(16.);
    /// Default sidebar width.
    pub const SIDEBAR: Pixels = px(272.);
    /// Narrowest sidebar the user can drag to. The sidebar's rows, search field,
    /// and footer keep their layout at this width, so it is the floor rather
    /// than a point where content starts to overflow.
    pub const SIDEBAR_MIN: Pixels = px(248.);
    /// Widest sidebar the user can drag to, before the window-aware cap. On a
    /// window narrower than 1232 px the cap is lower, so the request and
    /// response panes keep their minimum widths.
    pub const SIDEBAR_MAX: Pixels = px(480.);
    /// Pane padding.
    pub const PANE_PADDING: Pixels = px(20.);
    /// Canvas padding around the panels and the gap between them.
    pub const GUTTER: Pixels = px(8.);
    /// Height of a panel's header band.
    pub const PANEL_HEADER: Pixels = px(36.);
    /// Height of a panel's footer band.
    pub const PANEL_FOOTER: Pixels = px(28.);
    /// Card padding.
    pub const CARD_PADDING: Pixels = px(16.);
    /// Row padding.
    pub const ROW_PADDING: Pixels = px(8.);
    /// Sidebar content inset from the left row surface edge: the 2 px row
    /// border plus the 8 px row padding, shared by headers and tree rows.
    pub const SIDEBAR_CONTENT_INSET_LEFT: Pixels = px(10.);
    /// Sidebar content inset from the right row surface edge.
    pub const SIDEBAR_CONTENT_INSET_RIGHT: Pixels = px(8.);
    /// Fixed sidebar metadata column for request methods and counts.
    pub const SIDEBAR_META_COLUMN: Pixels = px(56.);
    /// Width of a sidebar row's trailing menu button.
    pub const SIDEBAR_ROW_ACTION: Pixels = px(20.);
    /// Gap between sections.
    pub const SECTION_GAP: Pixels = px(20.);
    /// Gap between a label and its control.
    pub const LABEL_GAP: Pixels = px(6.);
    /// Gap between rows.
    pub const ROW_GAP: Pixels = px(2.);
    /// Border width.
    pub const BORDER: Pixels = px(1.);
    /// Height of the request pane's command bar. One step taller than the
    /// panel bands: it is the pane's primary row, not chrome.
    pub const COMMAND_BAR: Pixels = px(40.);
    /// Inset between a column's edge and its text. Flat fields and the labels
    /// above them share it, so a header label and a cell value start at the
    /// same x inside a table card.
    pub const COLUMN_INSET: Pixels = px(8.);

    // Collection-tree geometry. Indentation grows with depth but stops after
    // six steps so labels keep a usable width in a deep tree.
    /// One level of tree indentation.
    pub const TREE_INDENT: Pixels = px(12.);
    /// Widest tree indent; reached at six levels and shared below that.
    pub const TREE_INDENT_MAX: Pixels = px(72.);
    /// Fixed disclosure-control column before a folder name.
    pub const TREE_CHEVRON: Pixels = px(20.);
    /// Fixed leading slot before a tree label: the disclosure column plus the
    /// 6 px gap. A request reserves the same slot so its name stays on the
    /// folder-name axis at equal depth.
    pub const TREE_LEADING_SLOT: Pixels = px(26.);

    /// Inset applied inside a tree row at `depth`, where the collection row is
    /// depth 0 and its direct children are depth 1.
    pub fn tree_indent(depth: usize) -> Pixels {
        const STEPS: usize = 6;
        px(f32::from(TREE_INDENT) * depth.min(STEPS) as f32)
    }

    /// X offset of the branch guide rail that connects `level`'s children.
    /// The rail sits 4 px left of the content inset it belongs to.
    pub fn tree_rail(level: usize) -> Pixels {
        tree_indent(level) + px(4.)
    }

    // Widths for controls whose label changes between states. The widths are
    // sized for the longest label so a state change never reflows the row.
    /// Request-row method selector.
    pub const METHOD_TRIGGER: Pixels = px(88.);
    /// Send / Cancel action.
    pub const SEND: Pixels = px(76.);
    /// Body copy control (`Copy body` / `Copied`).
    pub const COPY_BODY: Pixels = px(84.);
    /// Save-feedback copy control (`Copy path` / `Copied`). The label swaps in
    /// place, so the width stays put and the message beside it never reflows.
    pub const COPY_PATH: Pixels = px(84.);
    /// Header-row copy control (`Copy` / `Copied`).
    pub const COPY_HEADER: Pixels = px(60.);
    /// Name column of the response headers table. Wide enough for the longest
    /// common header names (`access-control-allow-methods`); longer names
    /// truncate and the row's tooltip carries the full text.
    pub const HEADER_NAME: Pixels = px(220.);
    /// Widest the response status readout may grow before it truncates.
    pub const STATUS_MAX: Pixels = px(220.);
    /// Narrowest the request name field may be while it is edited. The field
    /// sizes itself to the name it holds, so this floor only matters for very
    /// short names; without it a two-character name would leave an edit with
    /// nowhere to go.
    pub const NAME_FIELD_MIN: Pixels = px(180.);
    /// Room the request name field adds around its name: the field's 6 px
    /// padding on each side plus two CJK characters of typing space, so a name
    /// being replaced has somewhere to grow before it scrolls.
    pub const NAME_FIELD_SLACK: Pixels = px(44.);

    // Declared widths for numeric readouts. Each holds the widest form its
    // formatter produces, measured in the face the readout renders in — the
    // 13 px META face in a pane header, the 12 px MICRO face in a row or badge —
    // so the value's digit count never reflows its neighbours. A face without
    // tabular figures still fills the same slot.
    //
    // Inventory: the response header's duration, size, and frame tally
    // (`response_pane`), its status code (`ui::status_badge`), the counts beside
    // section and collection names (`ui::meta_count`, used by the sidebar), and
    // a history row's duration (`sidebar`). The status bar repeats no response
    // readout: its cookie count is a localized control label, and the
    // free-width save sentence absorbs its growth. The response tree's values
    // render in the mono code face, whose fixed advance is the grid, and its
    // table cells already take `TABLE_CELL_WIDTH`. The tab strip shows no
    // count.
    /// Response-header duration (`999 ms`, `59.9 s`, `59m 59s`, `99h 59m`).
    pub const READOUT_DURATION: Pixels = px(56.);
    /// History-row duration, the same forms in the smaller MICRO face.
    pub const READOUT_DURATION_COMPACT: Pixels = px(50.);
    /// Response-header size (`1023 B`, `999.9 MiB`).
    pub const READOUT_SIZE: Pixels = px(64.);
    /// Websocket traffic tally (`↑9999 ↓9999`).
    pub const READOUT_FRAMES: Pixels = px(80.);
    /// A three-digit HTTP status code inside a status badge (`200`, `404`, or
    /// `-` for a session with no handshake).
    pub const READOUT_STATUS: Pixels = px(20.);
    /// A count beside a section or collection name, up to five digits.
    pub const READOUT_COUNT: Pixels = px(34.);

    /// Narrowest a request tab may be. A one- or two-character name still gets
    /// a chip wide enough to read as a tab and to click comfortably.
    pub const TAB_MIN: Pixels = px(88.);
    /// Widest a request tab may be. The request head carries the full name, so
    /// a chip only has to identify its request; the narrower cap keeps more
    /// tabs in view before the strip overflows.
    pub const TAB_MAX: Pixels = px(180.);
    /// Gap between two request tabs. Each chip sits in a slot that clips its
    /// flares at half this gap, so neighbouring feet meet at the gap's midpoint
    /// instead of overlapping. The flare must reach at least half the gap;
    /// beyond that, more reach is simply clipped away.
    pub const TAB_GAP: Pixels = px(6.);
}

/// Window-level dialog geometry. Every dialog takes one width from this scale,
/// so two dialogs never drift to arbitrary sizes.
#[allow(dead_code)]
pub mod modal {
    use gpui::{Pixels, px};

    /// A short confirmation or a dialog with one narrow field.
    pub const NARROW: Pixels = px(360.);
    /// The default dialog width.
    pub const STANDARD: Pixels = px(480.);
    /// A dialog holding a table or code.
    pub const WIDE: Pixels = px(720.);
    /// Tallest body a dialog grows to before its content scrolls.
    pub const TALL_BODY: Pixels = px(520.);
}

/// Corner radii. The documented steps stay available as components grow.
#[allow(dead_code)]
pub mod radius {
    use gpui::{Pixels, px};

    pub const ROW: Pixels = px(4.);
    pub const CONTROL: Pixels = px(6.);
    pub const PANEL: Pixels = px(8.);
    pub const OVERLAY: Pixels = px(10.);
    /// How far a tab's foot opens outward into the strip's bottom edge. The
    /// curve itself is drawn in `tab_strip`; this is only its reach, and it
    /// stays its own token because it is the shape the tab opens out with, not
    /// a control's softened corner. It used to match the control radius; it is
    /// narrower now so the tab gap can stay tight while neighbouring flares
    /// still meet at the gap's midpoint.
    pub const TAB_FLARE: Pixels = px(4.);
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::px;

    fn assert_role(role: TypeRole, size: f32, line_height: f32, weight: FontWeight, mono: bool) {
        assert_eq!(role.size(), px(size), "size");
        assert_eq!(role.line_height(), px(line_height), "line height");
        assert_eq!(role.weight(), weight, "weight");
        assert_eq!(role.is_mono(), mono, "family kind");
    }

    #[test]
    fn type_roles_match_the_documented_scale() {
        assert_role(type_role::DISPLAY, 20., 28., FontWeight::SEMIBOLD, false);
        assert_role(type_role::PANE_TITLE, 16., 24., FontWeight::SEMIBOLD, false);
        assert_role(type_role::SECTION, 13., 20., FontWeight::SEMIBOLD, false);
        assert_role(type_role::SIDEBAR_ITEM, 13., 20., FontWeight::NORMAL, false);
        assert_role(type_role::BODY, 14., 23., FontWeight::NORMAL, false);
        assert_role(
            type_role::BODY_STRONG,
            14.,
            23.,
            FontWeight::SEMIBOLD,
            false,
        );
        assert_role(type_role::FIELD, 14., 22., FontWeight::NORMAL, false);
        assert_role(
            type_role::FIELD_COMPACT,
            13.,
            20.,
            FontWeight::NORMAL,
            false,
        );
        assert_role(type_role::META, 13., 20., FontWeight::NORMAL, false);
        assert_role(type_role::MICRO, 12., 18., FontWeight::NORMAL, false);
        assert_role(
            type_role::MICRO_STRONG,
            12.,
            18.,
            FontWeight::SEMIBOLD,
            false,
        );
        assert_role(type_role::CODE, 14., 22., FontWeight::NORMAL, true);
        assert_role(type_role::CODE_COMPACT, 13., 20., FontWeight::NORMAL, true);
        assert_role(type_role::CONTROL, 13., 20., FontWeight::NORMAL, false);
        assert_role(type_role::ACTION, 13., 20., FontWeight::SEMIBOLD, false);
        assert_role(type_role::GLYPH, 18., 18., FontWeight::SEMIBOLD, false);
    }

    #[test]
    fn role_collisions_are_documented_not_accidental() {
        // A role is a semantic slot, not a unique metric tuple. `SECTION` and
        // `ACTION` are both 13/20/600, and `CONTROL` and `META` are both
        // 13/20/400. The hierarchy is carried by the set of roles in a region,
        // not by every pair being visually distinct, so a future edit must not
        // "fix" these collisions by accident.
        assert_eq!(type_role::SECTION, type_role::ACTION);
        assert_eq!(type_role::CONTROL, type_role::META);
        assert_eq!(type_role::SIDEBAR_ITEM, type_role::CONTROL);
        assert_eq!(type_role::FIELD_COMPACT, type_role::CONTROL);

        // The two collisions still read differently: a section label is
        // heavier than the metadata under it.
        assert_ne!(type_role::SECTION.weight(), type_role::META.weight());
    }

    #[test]
    fn the_editor_font_size_scales_only_code_roles() {
        for size in [12, 14, 16] {
            let code = resolved_role(type_role::CODE, size);
            assert_eq!(code.size(), px(size as f32));
            let code_ratio = 22. / 14.;
            assert!(
                (f32::from(code.line_height()) - size as f32 * code_ratio).abs() < 0.001,
                "CODE keeps its 22/14 line-height ratio at {size} px"
            );

            let compact_size = size.saturating_sub(1).max(11) as f32;
            let compact = resolved_role(type_role::CODE_COMPACT, size);
            assert_eq!(compact.size(), px(compact_size));
            let compact_ratio = 20. / 13.;
            assert!(
                (f32::from(compact.line_height()) - compact_size * compact_ratio).abs() < 0.001,
                "CODE_COMPACT keeps its 20/13 line-height ratio at {size} px"
            );

            for role in [
                type_role::DISPLAY,
                type_role::PANE_TITLE,
                type_role::SECTION,
                type_role::SIDEBAR_ITEM,
                type_role::BODY,
                type_role::BODY_STRONG,
                type_role::FIELD,
                type_role::FIELD_COMPACT,
                type_role::META,
                type_role::MICRO,
                type_role::MICRO_STRONG,
                type_role::CONTROL,
                type_role::ACTION,
                type_role::GLYPH,
            ] {
                assert_eq!(
                    resolved_role(role, size),
                    role,
                    "non-mono roles do not follow the editor size"
                );
            }
        }
    }

    #[test]
    fn the_editor_font_size_is_clamped_to_its_range() {
        assert_eq!(clamp_editor_font_size(1), 12);
        assert_eq!(clamp_editor_font_size(12), 12);
        assert_eq!(clamp_editor_font_size(16), 16);
        assert_eq!(clamp_editor_font_size(40), 16);
        assert_eq!(resolved_role(type_role::CODE_COMPACT, 12).size(), px(11.));
    }

    #[test]
    fn every_role_stays_legible_at_the_minimum_window_size() {
        // The design-system contract keeps user-facing text at 12 px or above.
        for role in [
            type_role::DISPLAY,
            type_role::PANE_TITLE,
            type_role::SECTION,
            type_role::SIDEBAR_ITEM,
            type_role::BODY,
            type_role::BODY_STRONG,
            type_role::FIELD,
            type_role::FIELD_COMPACT,
            type_role::META,
            type_role::MICRO,
            type_role::MICRO_STRONG,
            type_role::CODE,
            type_role::CODE_COMPACT,
            type_role::CONTROL,
            type_role::ACTION,
            type_role::GLYPH,
        ] {
            assert!(
                f32::from(role.size()) >= 12.,
                "role at {} px is below the minimum",
                f32::from(role.size())
            );
        }
    }

    #[test]
    fn body_line_height_is_at_least_1_4_times_the_size() {
        for role in [
            type_role::BODY,
            type_role::BODY_STRONG,
            type_role::FIELD,
            type_role::FIELD_COMPACT,
            type_role::SIDEBAR_ITEM,
            type_role::CODE,
        ] {
            assert!(
                f32::from(role.line_height()) >= f32::from(role.size()) * 1.4,
                "a body role's line height keeps wrapped text readable"
            );
        }
    }

    fn names(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn a_preferred_family_wins_over_the_rest_of_the_host() {
        let available = names(&["DejaVu Sans", "Segoe UI", "Consolas"]);
        let choice = select_family(&available, &["Segoe UI"], &["Arial"]).expect("a choice");
        assert_eq!(choice.family, "Segoe UI");
        assert_eq!(choice.source, FamilySource::Preferred);
    }

    #[test]
    fn preferred_families_match_without_regard_to_case() {
        let available = names(&["segoe ui"]);
        let choice = select_family(&available, &["Segoe UI"], &[]).expect("a choice");
        assert_eq!(choice.family, "segoe ui");
        assert_eq!(choice.source, FamilySource::Preferred);
    }

    #[test]
    fn an_absent_preferred_family_falls_to_the_second_tier() {
        let available = names(&["DejaVu Sans", "Arial"]);
        let choice = select_family(&available, &["Segoe UI"], &["Arial"]).expect("a choice");
        assert_eq!(choice.family, "Arial");
        assert_eq!(choice.source, FamilySource::SecondTier);
    }

    #[test]
    fn a_minimal_host_uses_the_family_it_has() {
        let available = names(&["DejaVu Sans"]);
        let choice = select_family(&available, &["Segoe UI"], &[]).expect("a choice");
        assert_eq!(choice.family, "DejaVu Sans");
        assert_eq!(choice.source, FamilySource::Other);
    }

    #[test]
    fn a_host_without_text_families_yields_no_choice() {
        assert_eq!(select_family(&[], &["Segoe UI"], &["Arial"]), None);

        let icons_only = names(&["Segoe Fluent Icons", "Noto Color Emoji"]);
        assert_eq!(
            select_family(&icons_only, &["Segoe UI"], &["Arial"]),
            None,
            "an icon or emoji face is never accepted as a text family"
        );
    }

    #[test]
    fn the_arbitrary_family_is_deterministic() {
        let available = names(&["Zeta Sans", "alpha sans", "Beta Sans"]);
        let choice = select_family(&available, &[], &[]).expect("a choice");
        assert_eq!(choice.family, "alpha sans");
        assert_eq!(choice.source, FamilySource::Other);
    }

    #[test]
    fn the_platform_preferences_lead_with_a_native_face() {
        #[cfg(target_os = "windows")]
        assert_eq!(UI_FONT_PREFERENCES[0], "Segoe UI");
        #[cfg(target_os = "macos")]
        assert_eq!(UI_FONT_PREFERENCES[0], ".AppleSystemUIFont");
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        assert_eq!(UI_FONT_PREFERENCES[0], "Ubuntu");

        assert!(!ui_font().is_empty());
        assert!(!mono_font().is_empty());
    }

    #[test]
    fn the_bundled_face_wins_when_the_text_system_reports_it() {
        let available = names(&["Segoe UI", "Consolas", crate::fonts::FAMILY]);
        let choice = choose_interface_family(&available);
        assert_eq!(choice.family, crate::fonts::FAMILY);
        assert_eq!(choice.source, FamilySource::Bundled);
    }

    #[test]
    fn without_the_bundled_face_the_platform_family_leads() {
        let available = names(&["Segoe UI", "Consolas"]);
        let choice = choose_interface_family(&available);
        assert_ne!(choice.source, FamilySource::Bundled);
        assert_ne!(choice.family, crate::fonts::FAMILY);
    }

    #[test]
    fn the_han_fallback_chain_follows_its_preference_order() {
        let available = names(&["PingFang SC", "Microsoft YaHei", "Segoe UI"]);
        assert_eq!(
            installed_han_families(&available),
            names(&["Microsoft YaHei", "PingFang SC"])
        );
    }

    #[test]
    fn the_companion_is_never_in_its_own_fallback_chain() {
        // The bundled face is the primary; repeating it as a fallback would
        // ask the text system to resolve a character in the face that just
        // failed to draw it.
        assert!(
            !HAN_FALLBACK_PREFERENCES
                .iter()
                .any(|family| family.eq_ignore_ascii_case(crate::fonts::FAMILY))
        );

        let chain = FontFallbacks::from_fonts(installed_han_families(&names(&[
            crate::fonts::FAMILY,
            "Microsoft YaHei",
        ])));
        assert!(!chain.fallback_list().is_empty());
        assert!(
            !chain
                .fallback_list()
                .iter()
                .any(|family| family.eq_ignore_ascii_case(crate::fonts::FAMILY))
        );
    }

    #[test]
    fn a_role_font_carries_its_family_and_weight_together() {
        let body = role_font(type_role::BODY);
        assert_eq!(body.family.to_string(), ui_font());
        assert_eq!(body.weight, type_role::BODY.weight());

        let code = role_font(type_role::CODE);
        assert_eq!(code.family.to_string(), mono_font());
        assert_eq!(code.weight, type_role::CODE.weight());
    }

    #[test]
    fn a_numeric_role_sets_tabular_figures_on_the_role_face() {
        for role in [type_role::META, type_role::MICRO, type_role::CODE] {
            let plain = role_font(role);
            let numeric = role_font_numeric(role);

            let features = numeric.features.tag_value_list();
            assert_eq!(features.len(), 1, "{role:?} requests one feature");
            assert_eq!(
                features[0],
                ("tnum".to_owned(), 1),
                "{role:?} asks for tnum"
            );

            assert_eq!(numeric.family, plain.family, "{role:?} keeps its family");
            assert_eq!(numeric.weight, plain.weight, "{role:?} keeps its weight");
            assert_eq!(numeric.style, plain.style, "{role:?} keeps its style");
            assert_eq!(
                numeric.fallbacks, plain.fallbacks,
                "{role:?} keeps its fallbacks"
            );
        }

        // Resolution rescales the mono roles; the features survive that path
        // because they live on the font, not on the role.
        let resolved = resolved_role(type_role::CODE, 16);
        let face = role_font_numeric(resolved);
        let features = face.features.tag_value_list();
        assert_eq!(features, &[("tnum".to_owned(), 1)]);
    }

    #[test]
    fn spacing_constants_match_the_grid() {
        assert_eq!(space::S2, px(2.));
        assert_eq!(space::S4, px(4.));
        assert_eq!(space::S6, px(6.));
        assert_eq!(space::S8, px(8.));
        assert_eq!(space::S12, px(12.));
        assert_eq!(space::S16, px(16.));
        assert_eq!(space::S20, px(20.));
        assert_eq!(space::S24, px(24.));
        assert_eq!(space::S32, px(32.));
    }

    #[test]
    fn tree_indentation_caps_after_six_steps() {
        assert_eq!(layout::TREE_INDENT, px(12.));
        assert_eq!(layout::TREE_INDENT_MAX, px(72.));
        assert_eq!(layout::TREE_CHEVRON, px(20.));
        assert_eq!(layout::TREE_LEADING_SLOT, px(26.));
        assert_eq!(layout::TREE_CHEVRON + space::S6, layout::TREE_LEADING_SLOT);
        assert_eq!(layout::TREE_INDENT * 6., layout::TREE_INDENT_MAX);

        assert_eq!(layout::tree_indent(0), px(0.));
        assert_eq!(layout::tree_indent(1), px(12.));
        assert_eq!(layout::tree_indent(6), px(72.));
        assert_eq!(layout::tree_indent(9), px(72.));
        assert_eq!(layout::tree_indent(usize::MAX), px(72.));
    }

    #[test]
    fn layout_and_radius_tokens_match_the_design() {
        assert_eq!(layout::CONTROL, px(32.));
        assert_eq!(layout::CONTROL_COMPACT, px(28.));
        assert_eq!(layout::ROW, px(30.));
        assert_eq!(
            layout::TREE_ROW,
            layout::ROW + space::S2,
            "a tree item is its row plus the existing gap below it"
        );
        assert_eq!(layout::SIDEBAR, px(272.));
        assert_eq!(layout::SIDEBAR_MIN, px(248.));
        assert_eq!(layout::SIDEBAR_MAX, px(480.));
        assert!(layout::SIDEBAR_MIN < layout::SIDEBAR);
        assert!(layout::SIDEBAR < layout::SIDEBAR_MAX);
        assert_eq!(layout::PANE_PADDING, px(20.));
        assert_eq!(layout::GUTTER, px(8.));
        assert_eq!(layout::PANEL_HEADER, px(36.));
        assert_eq!(layout::PANEL_FOOTER, px(28.));
        assert_eq!(layout::COMMAND_BAR, px(40.));
        assert_eq!(layout::COLUMN_INSET, px(8.));
        assert_eq!(layout::SIDEBAR_CONTENT_INSET_LEFT, px(10.));
        assert_eq!(layout::SIDEBAR_CONTENT_INSET_RIGHT, px(8.));
        assert_eq!(layout::SIDEBAR_META_COLUMN, px(56.));
        assert_eq!(layout::SIDEBAR_ROW_ACTION, px(20.));
        assert_eq!(layout::METHOD_TRIGGER, px(88.));
        assert_eq!(layout::SEND, px(76.));
        assert_eq!(layout::COPY_BODY, px(84.));
        assert_eq!(layout::COPY_PATH, px(84.));
        assert_eq!(layout::COPY_HEADER, px(60.));
        assert_eq!(layout::HEADER_NAME, px(220.));
        assert_eq!(layout::STATUS_MAX, px(220.));
        assert!(
            radius::TAB_FLARE >= layout::TAB_GAP / 2.,
            "a flare narrower than half the tab gap leaves a sliver between the feet"
        );
        assert_eq!(radius::ROW, px(4.));
        assert_eq!(radius::CONTROL, px(6.));
        assert_eq!(radius::PANEL, px(8.));
        assert_eq!(radius::OVERLAY, px(10.));
        assert_eq!(radius::TAB_FLARE, px(4.));
    }

    #[test]
    fn modal_tokens_match_the_dialog_scale() {
        assert_eq!(modal::NARROW, px(360.));
        assert_eq!(modal::STANDARD, px(480.));
        assert_eq!(modal::WIDE, px(720.));
        assert_eq!(modal::TALL_BODY, px(520.));
        assert!(
            modal::NARROW < modal::STANDARD && modal::STANDARD < modal::WIDE,
            "the three dialog widths must be distinct steps"
        );
    }

    /// Guards the "views name a role, never a type literal" rule. The scale
    /// lives in this module, so a size, line height, family, weight, or
    /// constructed face under `src/views` is a regression. The offending
    /// `file:line: form` is named so the fix is one edit away.
    #[test]
    fn views_style_text_only_through_roles() {
        fn scan(dir: &std::path::Path, offenders: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).expect("views directory is readable") {
                let path = entry.expect("directory entry is readable").path();
                if path.is_dir() {
                    scan(&path, offenders);
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    let source = std::fs::read_to_string(&path).expect("view source is readable");
                    let production = production_source(&source);
                    for (index, line) in production.lines().enumerate() {
                        if let Some(form) = typography_literal(line) {
                            offenders.push(format!("{}:{}: {form}", path.display(), index + 1));
                        }
                    }
                }
            }
        }

        let views = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/views");
        assert!(views.is_dir(), "the views source directory exists");
        let mut offenders = Vec::new();
        scan(&views, &mut offenders);
        assert!(
            offenders.is_empty(),
            "views must use type roles instead of type literals: {offenders:#?}"
        );
    }

    /// Drops a file's test module, so type literals in tests are not scanned.
    /// Test modules sit last and start at column zero. A Windows checkout
    /// stores the sources with CRLF, so line endings are normalized first.
    fn production_source(source: &str) -> String {
        let normalized = source.replace("\r\n", "\n");
        normalized
            .split("#[cfg(test)]\nmod ")
            .next()
            .unwrap_or(&normalized)
            .to_owned()
    }

    /// Names the first view-local typography literal on `line`, or `None` when
    /// the line only reads roles. Role reads arrive with an empty argument list
    /// (`role.line_height()`, `style.font()`), which every rule allows.
    fn typography_literal(line: &str) -> Option<&'static str> {
        fn argument<'a>(line: &'a str, call: &str) -> Option<&'a str> {
            let start = line.find(call)? + call.len();
            Some(&line[start..])
        }
        fn closes_immediately(rest: &str) -> bool {
            rest.trim_start().starts_with(')')
        }

        if let Some(rest) = argument(line, ".font_family(")
            && rest.contains('"')
            && !closes_immediately(rest)
        {
            return Some(".font_family(");
        }
        if let Some(rest) = argument(line, ".text_size(") {
            let value = rest.split(')').next().unwrap_or(rest);
            if value.contains("px(") || value.contains("Pixels") {
                return Some(".text_size(");
            }
        }
        if let Some(rest) = argument(line, ".line_height(") {
            let value = rest.split(')').next().unwrap_or(rest);
            if value.chars().any(|character| character.is_ascii_digit()) {
                return Some(".line_height(");
            }
        }
        if line.contains(".font_weight(") {
            return Some(".font_weight(");
        }
        for (index, _) in line.match_indices("font(") {
            // A family helper such as `role_font(` or `ui_font(` is not a
            // face constructor, so only a token boundary starts one.
            let starts_token = line[..index]
                .chars()
                .next_back()
                .is_none_or(|before| !before.is_alphanumeric() && before != '_');
            if !starts_token {
                continue;
            }
            if !closes_immediately(&line[index + "font(".len()..]) {
                return Some("font(");
            }
        }
        if line
            .match_indices("Font {")
            .any(|(index, _)| !line[..index].trim_end().ends_with("->"))
        {
            return Some("Font {");
        }
        None
    }

    #[test]
    fn the_typography_guard_accepts_roles_and_rejects_literals() {
        for allowed in [
            "div().text_role(type_role::BODY)",
            "div().text_role_numeric(type_role::META)",
            ".h(type_role::MICRO.line_height())",
            ".h(resolve_type_role(type_role::CODE).line_height())",
            "let font = role_font(type_role::CODE);",
            "font: style.font(),",
            "let face = window.text_style().font().clone();",
            ".text_size(role.size())",
            "fn code_font() -> Font {",
        ] {
            assert_eq!(typography_literal(allowed), None, "{allowed} is allowed");
        }

        for (rejected, form) in [
            (".font_family(\"Segoe UI\")", ".font_family("),
            (".text_size(px(14.))", ".text_size("),
            (".text_size(Pixels::from(14.))", ".text_size("),
            (".line_height(px(22.))", ".line_height("),
            (".line_height(1.5)", ".line_height("),
            (".font_weight(FontWeight::SEMIBOLD)", ".font_weight("),
            (".font(gpui::font(\"mono\"))", "font("),
            ("let face = gpui::font(mono_font());", "font("),
            ("let face = Font { family: family.clone() };", "Font {"),
        ] {
            assert_eq!(
                typography_literal(rejected),
                Some(form),
                "{rejected} is rejected"
            );
        }
    }

    #[test]
    fn the_guard_scans_production_code_only() {
        let source = "fn paint() -> Font {\n    role_font(type_role::CODE)\n}\n\
                      #[cfg(test)]\nmod tests {\n    \
                      let face = gpui::font(\"mono\");\n}\n";
        let production = "fn paint() -> Font {\n    role_font(type_role::CODE)\n}\n";
        assert_eq!(production_source(source), production);

        // A Windows checkout stores the sources with CRLF.
        let crlf = source.replace('\n', "\r\n");
        assert_eq!(production_source(&crlf), production);
    }
}
