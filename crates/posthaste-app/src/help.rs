//! Help destinations, the shared Help entry list, and the macOS app menu.
//!
//! The sidebar popover, the About dialog, and the macOS menu all read from
//! here, so their wording, order, and destinations cannot drift. Links are
//! compile-time constants and never include text from the interface.

use gpui::{Menu, MenuItem};

use crate::Quit;
use crate::i18n::{self, Key};
use crate::views::{AboutPosthaste, CheckForUpdates, OpenGuide, OpenSettings, ReportIssue};

/// The project home.
pub(crate) const REPOSITORY: &str = "https://github.com/Moler1995/posthaste";
/// The user guide in the repository.
pub(crate) const GUIDE: &str = "https://github.com/Moler1995/posthaste/blob/main/docs/guide.md";
/// The new-issue form.
pub(crate) const ISSUES: &str = "https://github.com/Moler1995/posthaste/issues/new";

/// The product name shown in About and the app menu.
pub(crate) const PRODUCT: &str = "Posthaste";

/// One entry in the Help popover and the macOS Help menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HelpEntry {
    Guide,
    ReportIssue,
    CheckForUpdates,
    About,
}

/// The entries in reading order.
pub(crate) const HELP_ENTRIES: [HelpEntry; 4] = [
    HelpEntry::Guide,
    HelpEntry::ReportIssue,
    HelpEntry::CheckForUpdates,
    HelpEntry::About,
];

impl HelpEntry {
    /// The localized label.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Guide => i18n::t(Key::HelpGuide),
            Self::ReportIssue => i18n::t(Key::HelpReportIssue),
            Self::CheckForUpdates => i18n::t(Key::HelpCheckUpdates),
            Self::About => i18n::t(Key::HelpAbout),
        }
    }
}

/// The macOS application menu: Posthaste and Help.
///
/// `set_menus` replaces the whole menu bar, so this list must always carry
/// Quit and Settings. File, Edit, and Window menus are intentionally absent.
pub(crate) fn menus() -> Vec<Menu> {
    vec![
        Menu {
            name: PRODUCT.into(),
            items: vec![
                MenuItem::action(i18n::t(Key::HelpAbout), AboutPosthaste),
                MenuItem::action(i18n::t(Key::HelpCheckUpdates), CheckForUpdates),
                MenuItem::action(i18n::t(Key::MenuSettings), OpenSettings),
                MenuItem::separator(),
                MenuItem::action(i18n::t(Key::MenuQuit), Quit),
            ],
        },
        Menu {
            name: i18n::t(Key::HelpMenu).to_owned().into(),
            items: vec![
                MenuItem::action(i18n::t(Key::HelpGuide), OpenGuide),
                MenuItem::action(i18n::t(Key::HelpReportIssue), ReportIssue),
                MenuItem::action(i18n::t(Key::HelpCheckUpdates), CheckForUpdates),
                MenuItem::separator(),
                MenuItem::action(i18n::t(Key::HelpAbout), AboutPosthaste),
            ],
        },
    ]
}

/// Installs the application menu. macOS renders it; Windows and Linux store
/// the list without drawing a menu bar.
pub(crate) fn install_menus(cx: &gpui::App) {
    cx.set_menus(menus());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(menu: &Menu) -> Vec<(bool, String)> {
        menu.items
            .iter()
            .map(|item| match item {
                MenuItem::Separator => (true, String::new()),
                MenuItem::Action { name, .. } => (false, name.to_string()),
                MenuItem::Submenu(submenu) => (false, submenu.name.to_string()),
                MenuItem::SystemMenu(system) => (false, system.name.to_string()),
            })
            .collect()
    }

    #[test]
    fn the_menu_has_the_two_expected_menus_in_order() {
        let menus = menus();
        assert_eq!(menus.len(), 2);
        assert_eq!(menus[0].name.as_ref(), "Posthaste");
        assert_eq!(menus[1].name.as_ref(), i18n::t(Key::HelpMenu));
    }

    #[test]
    fn the_help_entries_keep_their_order() {
        let labels: Vec<&str> = HELP_ENTRIES.iter().map(|entry| entry.label()).collect();
        assert_eq!(
            labels,
            vec![
                i18n::t(Key::HelpGuide),
                i18n::t(Key::HelpReportIssue),
                i18n::t(Key::HelpCheckUpdates),
                i18n::t(Key::HelpAbout),
            ]
        );
    }

    #[test]
    fn the_posthaste_menu_offers_about_updates_settings_and_quit() {
        let items = names(&menus()[0]);
        let labels: Vec<&str> = items
            .iter()
            .filter(|(separator, _)| !separator)
            .map(|(_, name)| name.as_str())
            .collect();
        assert_eq!(
            labels,
            vec![
                i18n::t(Key::HelpAbout),
                i18n::t(Key::HelpCheckUpdates),
                i18n::t(Key::MenuSettings),
                i18n::t(Key::MenuQuit),
            ]
        );
        assert!(items.iter().any(|(separator, _)| *separator));
    }

    #[test]
    fn the_help_menu_offers_guide_issue_updates_and_about() {
        let items = names(&menus()[1]);
        let labels: Vec<&str> = items
            .iter()
            .filter(|(separator, _)| !separator)
            .map(|(_, name)| name.as_str())
            .collect();
        assert_eq!(
            labels,
            vec![
                i18n::t(Key::HelpGuide),
                i18n::t(Key::HelpReportIssue),
                i18n::t(Key::HelpCheckUpdates),
                i18n::t(Key::HelpAbout),
            ]
        );
    }

    #[test]
    fn destinations_are_fixed_https_urls() {
        for url in [REPOSITORY, GUIDE, ISSUES] {
            assert!(url.starts_with("https://github.com/Moler1995/posthaste"));
        }
    }
}
