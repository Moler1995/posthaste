//! The sidebar Help popover and the About Posthaste dialog.
//!
//! Both read their entries and destinations from [`crate::help`], the same
//! model the macOS application menu is built from.

use gpui::prelude::*;
use gpui::{AnyElement, Entity, Window, div, img, px};

use super::AppShell;
use super::ui;
use crate::app::AppState;
use crate::assets;
use crate::help::{self, HELP_ENTRIES, HelpEntry};
use crate::i18n::{self, Key};
use crate::metrics::{TypeStyle as _, radius, space, type_role};
use crate::shell_widgets::ShellWidgets;
use crate::theme;

/// The Help popover, anchored above the sidebar footer's controls.
pub(crate) fn popover(shell: gpui::WeakEntity<AppShell>, widgets: &ShellWidgets) -> AnyElement {
    let escape_shell = shell.clone();
    let mut panel = div()
        .id("help-menu-panel")
        .debug_selector(|| "help-menu-panel".to_owned())
        .key_context("HelpMenu")
        .absolute()
        .left_0()
        .bottom(px(34.))
        .w(px(200.))
        .p(space::S4)
        .flex()
        .flex_col()
        .gap(px(2.))
        .rounded(radius::OVERLAY)
        .bg(theme::surface::overlay())
        .border_1()
        .border_color(theme::border::default())
        .occlude()
        .on_click(|_, _, cx| cx.stop_propagation())
        .on_key_down(move |event, window, cx| {
            if event.keystroke.key != "escape" {
                return;
            }
            cx.stop_propagation();
            if let Some(shell) = escape_shell.upgrade() {
                shell.update(cx, |shell, cx| shell.close_help_menu(window, cx));
            }
        });

    for entry in HELP_ENTRIES {
        let id = match entry {
            HelpEntry::Guide => "help-guide",
            HelpEntry::ReportIssue => "help-report-issue",
            HelpEntry::CheckForUpdates => "help-check-updates",
            HelpEntry::About => "help-about",
        };
        let entry_shell = shell.clone();
        panel = panel.child(ui::menu_action(
            id.into(),
            entry.label(),
            false,
            move |_, window, cx| {
                if let Some(shell) = entry_shell.upgrade() {
                    shell.update(cx, |shell, cx| match entry {
                        HelpEntry::Guide => {
                            shell.close_help_menu(window, cx);
                            shell.open_help_link(help::GUIDE, cx);
                        }
                        HelpEntry::ReportIssue => {
                            shell.close_help_menu(window, cx);
                            shell.open_help_link(help::ISSUES, cx);
                        }
                        HelpEntry::CheckForUpdates => {
                            shell.close_help_menu(window, cx);
                            shell.check_for_updates(cx);
                        }
                        HelpEntry::About => shell.open_about(window, cx),
                    });
                }
            },
        ));
    }

    if let Some(focus) = widgets.help_menu_focus.as_ref() {
        panel = panel.track_focus(focus);
    }
    panel.into_any_element()
}

/// The version line shown in About.
pub(crate) fn version_line() -> String {
    format!(
        "{} {}",
        i18n::t(Key::AboutVersion),
        env!("CARGO_PKG_VERSION")
    )
}

/// The About dialog: mark, name, version, description, license, and links.
pub(crate) fn about_modal(
    widgets: &ShellWidgets,
    shell: Entity<AppShell>,
    _app: &AppState,
) -> AnyElement {
    let Some(focus) = widgets.about_focus.clone() else {
        return div().into_any_element();
    };
    let dismiss_shell = shell.clone();
    let dismiss = std::rc::Rc::new(move |window: &mut Window, cx: &mut gpui::App| {
        dismiss_shell.update(cx, |shell, cx| shell.close_about(window, cx));
    });

    let link = |id: &'static str, label: &'static str, url: &'static str| {
        let link_shell = shell.clone();
        ui::menu_action(id.into(), label, false, move |_, _, cx| {
            link_shell.update(cx, |shell, cx| shell.open_help_link(url, cx));
        })
    };

    ui::modal(
        "about-dialog",
        crate::metrics::modal::STANDARD,
        move |window, cx| dismiss(window, cx),
    )
    .title(i18n::t(Key::AboutTitle))
    .focus(&focus)
    .close_selector("about-close")
    .body(
        div()
            .debug_selector(|| "about-content".to_owned())
            .flex()
            .flex_col()
            .items_center()
            .gap(space::S12)
            .pb(space::S8)
            .child(
                img(assets::MARK)
                    .debug_selector(|| "about-mark".to_owned())
                    .w(px(36.))
                    .h(px(36.)),
            )
            .child(
                div()
                    .text_role(type_role::DISPLAY)
                    .text_color(theme::text::primary())
                    .child(help::PRODUCT),
            )
            .child(
                div()
                    .debug_selector(|| "about-version".to_owned())
                    .text_role(type_role::META)
                    .text_color(theme::text::secondary())
                    .child(version_line()),
            )
            .child(
                div()
                    .text_role(type_role::BODY)
                    .text_color(theme::text::secondary())
                    .child(i18n::t(Key::AboutDescription)),
            )
            .child(
                div()
                    .debug_selector(|| "about-license".to_owned())
                    .text_role(type_role::MICRO)
                    .text_color(theme::text::tertiary())
                    .child(i18n::t(Key::AboutLicense)),
            ),
    )
    .body(
        div()
            .flex()
            .flex_col()
            .gap(px(2.))
            .border_t_1()
            .border_color(theme::border::subtle())
            .pt(space::S8)
            .child(link(
                "about-repository",
                i18n::t(Key::AboutRepository),
                help::REPOSITORY,
            ))
            .child(link("about-guide", i18n::t(Key::HelpGuide), help::GUIDE))
            .child(link(
                "about-issue",
                i18n::t(Key::HelpReportIssue),
                help::ISSUES,
            )),
    )
    .into_any_element()
}
