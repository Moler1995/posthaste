//! The sidebar brand row's workspace control and the menu it opens.
//!
//! The control names the open workspace. Its menu is an anchored overlay like
//! the collections menu: the element that opens it draws it, it takes focus so
//! Escape closes it, and its contents stop clicks from reaching the shell-wide
//! outside-click handler.
//!
//! Rows are built here rather than with [`menu_action`] because a recent
//! workspace's labels are known only at runtime, while that helper takes a
//! static label.

use gpui::prelude::*;
use gpui::{AnyElement, App, Entity, FocusHandle, SharedString, WeakEntity, div, img, px, svg};
use posthaste_core::storage::same_directory;
use std::path::{Path, PathBuf};

use crate::app::AppState;
use crate::assets;
use crate::i18n::{self, Key};
use crate::metrics::{TypeStyle as _, layout, radius, space, type_role};
use crate::shell_widgets::ShellWidgets;
use crate::theme;
use crate::views::AppShell;
use crate::views::ui::{menu_action, menu_separator};

/// Width of the workspace menu. Wide enough that a deep path and its short name
/// share a row without the name disappearing.
const MENU_WIDTH: f32 = 320.;

/// Widest the workspace name draws before it ellipsizes; the caption controls
/// must keep their room.
const NAME_MAX_WIDTH: f32 = 220.;

/// Where the workspace control is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Placement {
    /// The sidebar's brand row: a compact chip at the bar's left end. macOS
    /// renders the control in the caption row instead.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Sidebar,
    /// The caption row on macOS: a taller chip at the row's right edge, with
    /// the application mark, and a menu anchored to its right edge.
    Caption,
}

/// The workspace control, with its menu when the menu is open.
pub(crate) fn render(
    state: Entity<AppState>,
    widgets: &ShellWidgets,
    shell: WeakEntity<AppShell>,
    cx: &App,
    placement: Placement,
) -> AnyElement {
    let (name, menu_open, recent, has_workspace) = {
        let app = state.read(cx);
        let has_workspace = app.workspace_root().is_some();
        let name = if has_workspace {
            app.workspace_name().to_owned()
        } else {
            i18n::t(Key::WorkspaceNoWorkspace).to_owned()
        };
        let recent = app
            .recent_workspaces()
            .iter()
            .map(|path| {
                let open = app
                    .workspace_root()
                    .is_some_and(|root| same_directory(root, path));
                (path.clone(), open)
            })
            .collect();
        (name, widgets.workspace_menu_open(), recent, has_workspace)
    };

    let click_shell = shell.clone();
    let caption = placement == Placement::Caption;
    // A compact chip rather than a full-height caption button: the workspace
    // is the window's document, and a chip reads as a selector instead of
    // competing with the window controls on the right. The caption placement
    // is taller, carries the mark, and lives opposite the macOS traffic lights.
    let mut control = div()
        .id("workspace-control")
        .debug_selector(|| "workspace-control".to_owned())
        .group("workspace-control")
        .flex()
        .items_center()
        .justify_center()
        .gap(space::S6)
        .flex_shrink_0()
        .h(if caption { px(30.) } else { px(22.) })
        .px(if caption { px(10.) } else { space::S8 })
        .rounded(radius::CONTROL)
        .cursor_pointer()
        .hover(|style| style.bg(theme::interaction::hover_wash()))
        .active(|style| style.bg(theme::interaction::pressed_wash()))
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            if let Some(shell) = click_shell.upgrade() {
                let focus = shell.update(cx, |shell, cx| shell.toggle_workspace_menu(window, cx));
                if let Some(focus) = focus {
                    window.focus(&focus);
                }
            }
        });
    if caption {
        control = control.child(img(assets::MARK).flex_none().w(px(20.)).h(px(20.)));
    }
    control = control
        .child(super::ui::clipped_label(
            div()
                .max_w(px(NAME_MAX_WIDTH))
                .overflow_hidden()
                .text_ellipsis()
                .text_role(type_role::META)
                .text_color(theme::text::secondary())
                .group_hover("workspace-control", |style| {
                    style.text_color(theme::text::primary())
                }),
            "workspace-control-name",
            name,
            type_role::META,
        ))
        .child(
            svg()
                .path(assets::CHEVRON_DOWN)
                .w(px(10.))
                .h(px(10.))
                .text_color(theme::text_muted()),
        );
    // While the menu is open the chip keeps a wash, so the panel reads as
    // pinned to it rather than floating over the bar.
    let control = if menu_open {
        control.bg(theme::interaction::rest_wash())
    } else {
        control
    };

    let panel = menu_open.then(|| {
        menu_panel(
            widgets.workspace_menu_focus.as_ref(),
            shell,
            recent,
            has_workspace,
            placement,
        )
    });
    control.children(panel).into_any_element()
}

/// The recent rows followed by the two commands that bring in another
/// workspace, and — when one is open — the commands that reload its structure
/// and show its folder.
///
/// A machine with no recents still shows both commands, so the menu reads as
/// the entry point rather than as an empty list.
fn menu_panel(
    focus: Option<&FocusHandle>,
    shell: WeakEntity<AppShell>,
    recent: Vec<(PathBuf, bool)>,
    has_workspace: bool,
    placement: Placement,
) -> AnyElement {
    let rows: Vec<AnyElement> = recent
        .into_iter()
        .enumerate()
        .map(|(index, (path, open))| recent_row(shell.clone(), index, path, open))
        .collect();

    let open_shell = shell.clone();
    let new_shell = shell.clone();
    let reload_shell = shell.clone();
    let reveal_shell = shell.clone();
    let escape_shell = shell.clone();
    let panel = div()
        .id("workspace-menu-panel")
        .debug_selector(|| "workspace-menu-panel".to_owned())
        .key_context("WorkspaceMenu")
        .absolute()
        .top(layout::CAPTION);
    // The sidebar control sits at the bar's left end, so its panel opens from
    // the left edge and grows rightwards. The macOS caption control sits at the
    // window's right edge, so its panel grows leftwards instead.
    let panel = match placement {
        Placement::Sidebar => panel.left(px(0.)),
        Placement::Caption => panel.right(px(0.)),
    };
    let panel = panel
        .w(px(MENU_WIDTH))
        .p(space::S4)
        .flex()
        .flex_col()
        .gap(px(2.))
        .rounded(radius::OVERLAY)
        .bg(theme::surface::overlay())
        .border_1()
        .border_color(theme::border::default())
        .on_click(|_, _, cx| cx.stop_propagation())
        .occlude()
        .on_key_down(move |event, _, cx| {
            if event.keystroke.key == "escape" {
                cx.stop_propagation();
                if let Some(shell) = escape_shell.upgrade() {
                    shell.update(cx, |shell, cx| shell.close_workspace_menu(cx));
                }
            }
        })
        .children(rows)
        .child(menu_separator())
        .child(menu_action(
            SharedString::from("workspace-menu-open"),
            i18n::t(Key::WorkspaceOpenMenu),
            false,
            move |_, window, cx| {
                cx.stop_propagation();
                if let Some(shell) = open_shell.upgrade() {
                    shell.update(cx, |shell, cx| shell.choose_workspace_directory(window, cx));
                }
            },
        ))
        .child(menu_action(
            SharedString::from("workspace-menu-new"),
            i18n::t(Key::WorkspaceNewMenu),
            false,
            move |_, window, cx| {
                cx.stop_propagation();
                if let Some(shell) = new_shell.upgrade() {
                    shell.update(cx, |shell, cx| shell.open_new_workspace(window, cx));
                }
            },
        ))
        .children(has_workspace.then(|| {
            div()
                .w_full()
                .child(menu_separator())
                .child(menu_action(
                    SharedString::from("workspace-menu-reload"),
                    i18n::t(Key::WorkspaceReload),
                    false,
                    move |_, _, cx| {
                        cx.stop_propagation();
                        if let Some(shell) = reload_shell.upgrade() {
                            shell.update(cx, |shell, cx| shell.reload_workspace(cx));
                        }
                    },
                ))
                .child(menu_action(
                    SharedString::from("workspace-menu-reveal"),
                    i18n::t(Key::WorkspaceReveal),
                    false,
                    move |_, _, cx| {
                        cx.stop_propagation();
                        if let Some(shell) = reveal_shell.upgrade() {
                            shell.update(cx, |shell, cx| shell.show_workspace_folder(cx));
                        }
                    },
                ))
        }));
    let panel = match focus {
        Some(focus) => panel.track_focus(focus),
        None => panel,
    };
    gpui::deferred(panel).with_priority(10).into_any_element()
}

/// One recent workspace: its last path segment over the full path, with a dot
/// marking the workspace already open.
fn recent_row(shell: WeakEntity<AppShell>, index: usize, path: PathBuf, open: bool) -> AnyElement {
    let selector = format!("workspace-recent-{index}");
    let click_selector = selector.clone();
    let label = workspace_label(&path);
    let full = path.display().to_string();
    let click_path = path;
    div()
        .id(SharedString::from(selector))
        .debug_selector(move || click_selector.clone())
        .w_full()
        .px(space::S6)
        .py(px(4.))
        .flex()
        .flex_col()
        .gap(px(1.))
        .rounded(radius::ROW)
        .cursor_pointer()
        .hover(|style| style.bg(theme::interaction::hover_wash()))
        // The panel has a fixed width, so a path that outgrows it ends in an
        // ellipsis instead of painting past the edge.
        .child(
            div()
                .flex()
                .items_center()
                .gap(space::S4)
                .child(
                    div()
                        .min_w(px(0.))
                        .flex_1()
                        .overflow_hidden()
                        .text_ellipsis()
                        .text_role(type_role::MICRO)
                        .text_color(theme::text::primary())
                        .child(label),
                )
                .children(open.then(|| {
                    div()
                        .debug_selector(|| "workspace-open-marker".to_owned())
                        .flex_none()
                        .w(px(6.))
                        .h(px(6.))
                        .rounded_full()
                        .bg(theme::accent::base())
                })),
        )
        .child(super::ui::clipped_label(
            div()
                .min_w(px(0.))
                .w_full()
                .overflow_hidden()
                .text_ellipsis()
                .text_role(type_role::MICRO)
                .text_color(theme::text::tertiary()),
            SharedString::from(format!("workspace-recent-path-{index}")),
            full,
            type_role::MICRO,
        ))
        // Shift opens the workspace beside this one without asking; a plain
        // click asks where it should open, as the menu's own actions do.
        .on_click(move |event, window, cx| {
            cx.stop_propagation();
            let shift = event.modifiers().shift;
            if let Some(shell) = shell.upgrade() {
                shell.update(cx, |shell, cx| {
                    if shift {
                        shell.choose_workspace_in_new_window(click_path.clone(), window, cx);
                    } else {
                        shell.choose_workspace(click_path.clone(), window, cx);
                    }
                });
            }
        })
        .into_any_element()
}

/// The short name for a recent workspace: its last path segment, or the whole
/// path when the directory has none (a drive root).
///
/// Both separators count, whatever the host: a recents list synced from
/// Windows still reads as folder names on a Unix host, and `Path` there treats
/// backslashes as ordinary name bytes.
fn workspace_label(path: &Path) -> String {
    let Some(name) = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
    else {
        return path.display().to_string();
    };
    match name.rsplit(['/', '\\']).next() {
        Some(tail) if !tail.is_empty() => tail.to_owned(),
        _ => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recent_workspace_is_labelled_by_its_last_segment() {
        assert_eq!(workspace_label(Path::new("D:\\work\\payments")), "payments");
        assert_eq!(workspace_label(Path::new("/home/me/invoices")), "invoices");
    }

    #[test]
    fn a_drive_root_is_labelled_by_its_whole_path() {
        assert_eq!(workspace_label(Path::new("D:\\")), "D:\\");
    }
}
