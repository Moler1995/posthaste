//! The settings dialog.
//!
//! Every control applies its change through `AppState::update_preferences`, so
//! there is no Save or Cancel step: the value takes effect while the dialog is
//! still open, and the shell persists it after its debounce. The dialog only
//! presents the preferences; it owns no settings state of its own.

use gpui::prelude::*;
use gpui::{AnyElement, Entity, IntoElement, SharedString, div, px};
use posthaste_core::preferences::{Preferences, ThemeChoice};

use crate::app::{AppState, NumberSetting, SettingsNumbers};
use crate::i18n::{self, Key, Lang};
use crate::metrics::{TypeStyle as _, layout, space, type_role};
use crate::theme;
use crate::update::UpdateStatus;

use super::scrollbar::{SCROLLBAR_THICKNESS, ScrollSource, Scrollbars, scroll_frame};
use super::text_input::TextInput;
use super::ui;

/// The dialog's layer. Above the script preview and save picker, below the
/// Cookies dialog, which stays the topmost transient surface.
const SETTINGS_PRIORITY: usize = 110;

pub(crate) fn settings_modal(
    state: Entity<AppState>,
    widgets: &crate::shell_widgets::ShellWidgets,
    shell: Entity<super::AppShell>,
    app: &AppState,
) -> AnyElement {
    let Some(focus) = widgets.settings_focus.clone() else {
        // The focus handle is created when the dialog opens; without one there
        // is nothing to show.
        return div().into_any_element();
    };
    let preferences = app.preferences().clone();
    let error = app.prefs_error().map(str::to_owned);
    let numbers = widgets.settings_numbers().clone();

    let dismiss_shell = shell.clone();
    let dismiss = std::rc::Rc::new(move |window: &mut gpui::Window, cx: &mut gpui::App| {
        dismiss_shell.update(cx, |shell, cx| shell.close_settings(window, cx));
    });
    let section_state = state.clone();

    ui::modal(
        "settings-dialog",
        crate::metrics::modal::STANDARD,
        move |window, cx| dismiss(window, cx),
    )
    .title(i18n::t(Key::SettingsTitle))
    .subtitle(i18n::t(Key::SettingsSubtitle))
    .focus(&focus)
    .priority(SETTINGS_PRIORITY)
    .close_selector("settings-close")
    .body(div().h(px(1.)).bg(theme::border::subtle()))
    .body(
        // The sections grow past a short window; the wrapper gives the
        // scrolling section a measured viewport for its bar.
        scroll_frame(
            state.clone(),
            "settings-scrollbar",
            ScrollSource::Handle(app.settings_scroll().clone()),
            Scrollbars::VERTICAL,
            div()
                .id("settings-content")
                .debug_selector(|| "settings-content".to_owned())
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap(layout::SECTION_GAP)
                // The bar floats over the content's trailing edge; without a
                // reserved gutter the segmented controls and number units run
                // underneath it.
                .pr(SCROLLBAR_THICKNESS + space::S8)
                .overflow_y_scroll()
                .track_scroll(app.settings_scroll())
                .child(appearance_section(section_state.clone(), &preferences))
                .child(language_section(section_state.clone(), &preferences))
                .child(requests_section(&numbers, shell.clone()))
                .child(editing_section(
                    section_state.clone(),
                    &preferences,
                    &numbers,
                    shell.clone(),
                ))
                .child(history_section(&numbers, shell.clone()))
                .child(updates_section(
                    section_state.clone(),
                    app.update_state().status.clone(),
                    &preferences,
                    shell.clone(),
                )),
        )
        .flex()
        .flex_col()
        .min_h_0(),
    )
    .body(div().h(px(1.)).bg(theme::border::subtle()))
    .body(
        div()
            .min_h(px(40.))
            .flex()
            .items_center()
            .child(match error {
                Some(message) => div()
                    .debug_selector(|| "settings-error".to_owned())
                    .text_role(type_role::MICRO)
                    .text_color(theme::status::danger())
                    .child(message),
                None => div()
                    .text_role(type_role::MICRO)
                    .text_color(theme::text::tertiary())
                    .child(i18n::t(Key::SettingsStoredOutside)),
            }),
    )
    .into_any_element()
}

fn appearance_section(state: Entity<AppState>, preferences: &Preferences) -> AnyElement {
    let theme_segments = [
        theme_segment(
            state.clone(),
            ThemeChoice::Dark,
            "settings-theme-dark",
            Key::ThemeDark,
            preferences.appearance.theme == ThemeChoice::Dark,
        ),
        theme_segment(
            state.clone(),
            ThemeChoice::Light,
            "settings-theme-light",
            Key::ThemeLight,
            preferences.appearance.theme == ThemeChoice::Light,
        ),
        theme_segment(
            state.clone(),
            ThemeChoice::Warm,
            "settings-theme-warm",
            Key::ThemeWarm,
            preferences.appearance.theme == ThemeChoice::Warm,
        ),
        theme_segment(
            state.clone(),
            ThemeChoice::System,
            "settings-theme-system",
            Key::ThemeSystem,
            preferences.appearance.theme == ThemeChoice::System,
        ),
    ];

    let wrap = wrap_controls(state.clone(), preferences.appearance.wrap_long_lines);
    section(
        Key::SectionAppearance,
        div()
            .flex()
            .flex_col()
            .gap(space::S12)
            .child(setting_row(
                Key::SettingTheme,
                Key::SettingThemeHint,
                ui::segmented_control(false, theme::accent::base()).children(theme_segments),
            ))
            .child(setting_row(
                Key::SettingWrapLongLines,
                Key::SettingWrapLongLinesHint,
                wrap,
            )),
    )
}

/// The two language options keep their own names in both languages, so the
/// control never changes shape and a reader can always find their language.
fn language_section(state: Entity<AppState>, preferences: &Preferences) -> AnyElement {
    let segments = [
        language_segment(
            state.clone(),
            Lang::English,
            "settings-language-en",
            Key::LanguageEnglish,
            preferences.language == Lang::English,
        ),
        language_segment(
            state,
            Lang::Chinese,
            "settings-language-zh",
            Key::LanguageChinese,
            preferences.language == Lang::Chinese,
        ),
    ];
    section(
        Key::SectionLanguage,
        setting_row(
            Key::SettingLanguage,
            Key::SettingLanguageHint,
            ui::segmented_control(false, theme::accent::base()).children(segments),
        ),
    )
}

fn language_segment(
    state: Entity<AppState>,
    language: Lang,
    id: &'static str,
    label: Key,
    selected: bool,
) -> AnyElement {
    ui::segment(id, i18n::t(label), selected)
        .debug_selector(move || id.to_owned())
        .on_click(move |_, _, cx| {
            state.update(cx, |state, cx| {
                state.update_preferences(cx, |preferences| {
                    preferences.language = language;
                });
            });
        })
        .into_any_element()
}

/// The wrap toggle reuses the segmented pattern so its selected state reads
/// the same way as the theme and autosave controls.
fn wrap_controls(state: Entity<AppState>, enabled: bool) -> AnyElement {
    let off = wrap_segment(
        state.clone(),
        false,
        "settings-wrap-off",
        Key::CommonOff,
        !enabled,
    );
    let on = wrap_segment(state, true, "settings-wrap-on", Key::CommonOn, enabled);
    ui::segmented_control(false, theme::accent::base())
        .children([off, on])
        .into_any_element()
}

fn requests_section(numbers: &SettingsNumbers, shell: Entity<super::AppShell>) -> AnyElement {
    section(
        Key::SectionRequests,
        div()
            .flex()
            .flex_col()
            .gap(space::S12)
            .child(number_row(
                Key::SettingDefaultTimeout,
                Key::SettingDefaultTimeoutHint,
                NumberSetting::Timeout,
                numbers.get(NumberSetting::Timeout).clone(),
                shell.clone(),
            ))
            .child(number_row(
                Key::SettingRedirectLimit,
                Key::SettingRedirectLimitHint,
                NumberSetting::Redirects,
                numbers.get(NumberSetting::Redirects).clone(),
                shell.clone(),
            ))
            .child(number_row(
                Key::SettingMaximumBody,
                Key::SettingMaximumBodyHint,
                NumberSetting::Body,
                numbers.get(NumberSetting::Body).clone(),
                shell,
            )),
    )
}

fn editing_section(
    state: Entity<AppState>,
    preferences: &Preferences,
    numbers: &SettingsNumbers,
    shell: Entity<super::AppShell>,
) -> AnyElement {
    let autosave = preferences.editing.autosave;
    let autosave_segments = [
        autosave_segment(
            state.clone(),
            false,
            "settings-autosave-off",
            Key::CommonOff,
            !autosave,
        ),
        autosave_segment(
            state.clone(),
            true,
            "settings-autosave-on",
            Key::CommonOn,
            autosave,
        ),
    ];
    section(
        Key::SectionEditing,
        div()
            .flex()
            .flex_col()
            .gap(space::S12)
            .child(setting_row(
                Key::SettingAutosave,
                Key::SettingAutosaveHint,
                ui::segmented_control(false, theme::accent::base()).children(autosave_segments),
            ))
            .child(number_row(
                Key::SettingEditorFontSize,
                Key::SettingEditorFontSizeHint,
                NumberSetting::Font,
                numbers.get(NumberSetting::Font).clone(),
                shell,
            )),
    )
}

fn history_section(numbers: &SettingsNumbers, shell: Entity<super::AppShell>) -> AnyElement {
    section(
        Key::SectionHistory,
        number_row(
            Key::SettingRetainedEntries,
            Key::SettingRetainedEntriesHint,
            NumberSetting::History,
            numbers.get(NumberSetting::History).clone(),
            shell,
        ),
    )
}

fn updates_section(
    state: Entity<AppState>,
    status: UpdateStatus,
    preferences: &Preferences,
    shell: Entity<super::AppShell>,
) -> AnyElement {
    let auto = preferences.updates.auto_check;
    let auto_segments = [
        update_auto_segment(
            state.clone(),
            false,
            "settings-auto-update-off",
            Key::CommonOff,
            !auto,
        ),
        update_auto_segment(
            state.clone(),
            true,
            "settings-auto-update-on",
            Key::CommonOn,
            auto,
        ),
    ];
    let check_state = state.clone();
    let check_button = ui::ghost_button("settings-check-updates", i18n::t(Key::ActionCheckUpdates))
        .debug_selector(|| "settings-check-updates".to_owned())
        .h(px(26.))
        .px(space::S8)
        .text_role(type_role::MICRO)
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            check_state.update(cx, |state, cx| state.check_for_updates(true, cx));
        });
    let _ = shell;

    let version_row = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(space::S12)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .text_role(type_role::BODY)
                        .text_color(theme::text::primary())
                        .child(i18n::t(Key::SettingCurrentVersion)),
                )
                .child(
                    div()
                        .debug_selector(|| "settings-current-version".to_owned())
                        .text_role(type_role::MICRO)
                        .text_color(theme::text::tertiary())
                        .child(env!("CARGO_PKG_VERSION")),
                ),
        )
        .child(check_button);

    let status_row = update_status_row(state, status);
    section(
        Key::SectionUpdates,
        div()
            .flex()
            .flex_col()
            .gap(space::S12)
            .child(setting_row(
                Key::SettingAutoUpdate,
                Key::SettingAutoUpdateHint,
                ui::segmented_control(false, theme::accent::base()).children(auto_segments),
            ))
            .child(version_row)
            .children(status_row),
    )
}

fn update_auto_segment(
    state: Entity<AppState>,
    enabled: bool,
    id: &'static str,
    label: Key,
    selected: bool,
) -> AnyElement {
    ui::segment(id, i18n::t(label), selected)
        .debug_selector(move || id.to_owned())
        .on_click(move |_, _, cx| {
            state.update(cx, |state, cx| {
                state.update_preferences(cx, |preferences| {
                    preferences.updates.auto_check = enabled;
                });
            });
        })
        .into_any_element()
}

fn update_action_button(
    state: Entity<AppState>,
    id: &'static str,
    label: impl Into<gpui::SharedString>,
    action: fn(&mut AppState, &mut gpui::Context<AppState>),
) -> AnyElement {
    ui::ghost_button(id, label)
        .debug_selector(move || id.to_owned())
        .h(px(26.))
        .px(space::S8)
        .text_role(type_role::MICRO)
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            state.update(cx, action);
        })
        .into_any_element()
}

fn update_status_row(state: Entity<AppState>, status: UpdateStatus) -> Option<AnyElement> {
    let (message, actions): (SharedString, Vec<AnyElement>) = match status {
        UpdateStatus::Idle => return None,
        UpdateStatus::Checking => (
            i18n::msg(i18n::MessageKey::UpdateChecking, &[]).into(),
            vec![],
        ),
        UpdateStatus::UpToDate => (
            i18n::msg(i18n::MessageKey::UpdateUpToDate, &[]).into(),
            vec![],
        ),
        UpdateStatus::Available { version, .. } => (
            i18n::msg(i18n::MessageKey::UpdateAvailable, &[&version]).into(),
            vec![
                update_action_button(
                    state.clone(),
                    "settings-update-download",
                    i18n::t(Key::UpdateDownloadInstall),
                    AppState::download_update,
                ),
                update_action_button(
                    state.clone(),
                    "settings-update-notes",
                    i18n::t(Key::UpdateNotes),
                    |state, _| state.open_update_notes(),
                ),
                update_action_button(
                    state.clone(),
                    "settings-update-later",
                    i18n::t(Key::UpdateLater),
                    AppState::update_later,
                ),
                update_action_button(
                    state.clone(),
                    "settings-update-skip",
                    i18n::t(Key::UpdateSkip),
                    AppState::update_skip,
                ),
            ],
        ),
        UpdateStatus::Downloading {
            downloaded, total, ..
        } => (
            i18n::msg(i18n::MessageKey::UpdateDownloading, &[&downloaded, &total]).into(),
            vec![],
        ),
        UpdateStatus::Installing { version } => (
            i18n::msg(i18n::MessageKey::UpdateInstalling, &[&version]).into(),
            vec![],
        ),
        UpdateStatus::Failed { message } => (
            i18n::msg(i18n::MessageKey::UpdateFailed, &[&message]).into(),
            vec![update_action_button(
                state.clone(),
                "settings-update-retry",
                i18n::t(Key::UpdateRetry),
                AppState::update_retry,
            )],
        ),
    };
    let mut row = div()
        .debug_selector(|| "settings-update-status".to_owned())
        .flex()
        .flex_col()
        .gap(space::S8)
        .child(
            div()
                .text_role(type_role::MICRO)
                .text_color(theme::text::secondary())
                .child(message),
        );
    if !actions.is_empty() {
        row = row.child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(space::S8)
                .children(actions),
        );
    }
    Some(row.into_any_element())
}

fn section(title: Key, body: impl IntoElement) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(space::S12)
        .child(
            div()
                .text_role(type_role::SECTION)
                .text_color(theme::text::secondary())
                .child(i18n::t(title)),
        )
        .child(body)
        .into_any_element()
}

fn setting_row(label: Key, hint: Key, control: impl IntoElement) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(space::S16)
        .child(
            // The hint is as wide as its sentence unless the column may shrink,
            // which would push the control past the dialog's edge; the row
            // keeps the control beside its label and wraps the hint instead.
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .gap(px(2.))
                .child(
                    div()
                        .text_role(type_role::BODY)
                        .text_color(theme::text::primary())
                        .child(i18n::t(label)),
                )
                .child(
                    div()
                        .text_role(type_role::MICRO)
                        .text_color(theme::text::tertiary())
                        .child(i18n::t(hint)),
                ),
        )
        .child(control)
        .into_any_element()
}

/// A bounded number with a typed field between two step buttons.
///
/// The field and the buttons apply through the same `NumberSetting`, so typing
/// `20` and clicking `+` cannot disagree about the range.
fn number_row(
    label: Key,
    hint: Key,
    setting: NumberSetting,
    input: Entity<TextInput>,
    shell: Entity<super::AppShell>,
) -> AnyElement {
    let decrease_shell = shell.clone();
    let increase_shell = shell;
    let id = setting.id();
    let unit = setting.unit();
    let decrease_selector = format!("settings-{id}-decrease");
    let value_selector = format!("settings-{id}-value");
    let increase_selector = format!("settings-{id}-increase");

    let control = div()
        .flex()
        .items_center()
        .gap(space::S6)
        .child(
            ui::quiet_button((id, 0u64), "-")
                .debug_selector(move || decrease_selector.clone())
                .on_click(move |_, _, cx| {
                    decrease_shell.update(cx, |shell, cx| {
                        shell.step_settings_number(setting, false, cx);
                    });
                }),
        )
        .child(
            div()
                .debug_selector(move || value_selector.clone())
                .flex()
                .items_center()
                .w(px(72.))
                .h(layout::CONTROL)
                .child(input),
        )
        .child(
            ui::quiet_button((id, 1u64), "+")
                .debug_selector(move || increase_selector.clone())
                .on_click(move |_, _, cx| {
                    increase_shell.update(cx, |shell, cx| {
                        shell.step_settings_number(setting, true, cx);
                    });
                }),
        )
        .children((!unit.is_empty()).then(|| {
            div()
                .text_role(type_role::MICRO)
                .text_color(theme::text::tertiary())
                .child(unit)
                .into_any_element()
        }));

    setting_row(label, hint, control)
}

fn theme_segment(
    state: Entity<AppState>,
    choice: ThemeChoice,
    id: &'static str,
    label: Key,
    selected: bool,
) -> AnyElement {
    ui::segment(id, i18n::t(label), selected)
        .debug_selector(move || id.to_owned())
        .on_click(move |_, _, cx| {
            state.update(cx, |state, cx| {
                state.update_preferences(cx, |preferences| {
                    preferences.appearance.theme = choice;
                });
            });
        })
        .into_any_element()
}

fn autosave_segment(
    state: Entity<AppState>,
    enabled: bool,
    id: &'static str,
    label: Key,
    selected: bool,
) -> AnyElement {
    ui::segment(id, i18n::t(label), selected)
        .debug_selector(move || id.to_owned())
        .on_click(move |_, _, cx| {
            state.update(cx, |state, cx| {
                state.update_preferences(cx, |preferences| {
                    preferences.editing.autosave = enabled;
                });
            });
        })
        .into_any_element()
}

fn wrap_segment(
    state: Entity<AppState>,
    enabled: bool,
    id: &'static str,
    label: Key,
    selected: bool,
) -> AnyElement {
    ui::segment(id, i18n::t(label), selected)
        .debug_selector(move || id.to_owned())
        .on_click(move |_, _, cx| {
            state.update(cx, |state, cx| {
                state.update_preferences(cx, |preferences| {
                    preferences.appearance.wrap_long_lines = enabled;
                });
            });
        })
        .into_any_element()
}
