//! Minimal main menu for the login window (macOS only).
//!
//! This module is only used by the `atic-play-login` binary (see `bin/atic-play-login.rs`);
//! the library never touches a GUI.
//!
//! The login window is an `Accessory` app without a menu bar menu, so AppKit has no Edit
//! menu and the standard key equivalents (Cmd+C/X/V/A/Z) never reach the web view: a
//! password or a 2FA code cannot be pasted. Installing a main menu with an `Edición`
//! submenu whose items use the standard responder selectors (`cut:`, `copy:`, `paste:`,
//! `selectAll:`, `undo:`, `redo:`) with no explicit target lets AppKit walk the responder
//! chain, and the focused web view handles them.
//!
//! This changes neither the activation policy nor the Dock visibility: it only gives the
//! app a menu bar menu while it is active.

/// One item of the Edit menu.
#[cfg(any(target_os = "macos", test))]
pub(crate) struct EditItem {
    /// The title shown in the menu.
    pub title: &'static str,
    /// The responder selector, e.g. `"paste:"`.
    pub selector: &'static str,
    /// The key equivalent (Command is implied; `shift` adds Shift).
    pub key: &'static str,
    /// Whether the key equivalent also needs Shift (Redo: Cmd+Shift+Z).
    pub shift: bool,
}

/// One row of the Edit menu: an item or a separator.
#[cfg(any(target_os = "macos", test))]
pub(crate) enum EditEntry {
    Item(EditItem),
    Separator,
}

/// The rows of the Edit menu, in order: Undo, Redo, Cut, Copy, Paste, Select All, with
/// the separators where the platform puts them.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn edit_menu() -> [EditEntry; 8] {
    use EditEntry::{Item, Separator};
    [
        Item(EditItem { title: "Deshacer", selector: "undo:", key: "z", shift: false }),
        Item(EditItem { title: "Rehacer", selector: "redo:", key: "z", shift: true }),
        Separator,
        Item(EditItem { title: "Cortar", selector: "cut:", key: "x", shift: false }),
        Item(EditItem { title: "Copiar", selector: "copy:", key: "c", shift: false }),
        Item(EditItem { title: "Pegar", selector: "paste:", key: "v", shift: false }),
        Separator,
        Item(EditItem {
            title: "Seleccionar todo",
            selector: "selectAll:",
            key: "a",
            shift: false,
        }),
    ]
}

/// Installs the main menu with the Edit submenu. No-op outside macOS.
#[cfg(target_os = "macos")]
pub(crate) fn install() {
    use objc2::{MainThreadMarker, MainThreadOnly as _, sel};
    use objc2_app_kit::{NSEventModifierFlags, NSApplication, NSMenu, NSMenuItem};
    use objc2_foundation::NSString;

    let Some(mtm) = MainThreadMarker::new() else {
        // The window still opens; only the shortcuts are lost.
        log::warn!("login: no main thread, skipping the Edit menu");
        return;
    };

    let main_menu = NSMenu::new(mtm);
    let edit = NSMenu::new(mtm);
    edit.setTitle(&NSString::from_str("Edición"));
    for entry in edit_menu() {
        match entry {
            EditEntry::Separator => edit.addItem(&NSMenuItem::separatorItem(mtm)),
            EditEntry::Item(item) => {
                let action = match item.selector {
                    "undo:" => sel!(undo:),
                    "redo:" => sel!(redo:),
                    "cut:" => sel!(cut:),
                    "copy:" => sel!(copy:),
                    "paste:" => sel!(paste:),
                    "selectAll:" => sel!(selectAll:),
                    unknown => {
                        log::warn!("login: unknown edit selector {unknown}");
                        continue;
                    }
                };
                // SAFETY: standard `NSResponder` actions taking the sender. The item keeps
                // no target on purpose: a nil target makes AppKit walk the responder chain
                // down to the focused web view.
                let menu_item = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        NSMenuItem::alloc(mtm),
                        &NSString::from_str(item.title),
                        Some(action),
                        &NSString::from_str(item.key),
                    )
                };
                if item.shift {
                    menu_item.setKeyEquivalentModifierMask(
                        NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
                    );
                }
                edit.addItem(&menu_item);
            }
        }
    }

    let edit_parent = NSMenuItem::new(mtm);
    edit_parent.setTitle(&NSString::from_str("Edición"));
    edit_parent.setSubmenu(Some(&edit));
    main_menu.addItem(&edit_parent);
    NSApplication::sharedApplication(mtm).setMainMenu(Some(&main_menu));
}

/// Installs the main menu with the Edit submenu. No-op outside macOS.
#[cfg(not(target_os = "macos"))]
pub(crate) fn install() {}

#[cfg(test)]
mod tests {
    use super::*;

    fn items() -> Vec<EditItem> {
        edit_menu()
            .into_iter()
            .filter_map(|entry| match entry {
                EditEntry::Item(item) => Some(item),
                EditEntry::Separator => None,
            })
            .collect()
    }

    #[test]
    fn edit_menu_has_the_standard_items_in_order() {
        let items = items();
        let titles: Vec<&str> = items.iter().map(|item| item.title).collect();
        assert_eq!(
            titles,
            [
                "Deshacer",
                "Rehacer",
                "Cortar",
                "Copiar",
                "Pegar",
                "Seleccionar todo"
            ]
        );
        let selectors: Vec<&str> = items.iter().map(|item| item.selector).collect();
        assert_eq!(
            selectors,
            ["undo:", "redo:", "cut:", "copy:", "paste:", "selectAll:"]
        );
        let keys: Vec<&str> = items.iter().map(|item| item.key).collect();
        assert_eq!(keys, ["z", "z", "x", "c", "v", "a"]);
    }

    #[test]
    fn only_redo_needs_shift() {
        let items = items();
        for item in &items {
            assert_eq!(item.shift, item.selector == "redo:", "shift flag of {}", item.title);
        }
    }

    #[test]
    fn separators_match_the_platform_layout() {
        let menu = edit_menu();
        // Undo, Redo | Cut, Copy, Paste | Select All.
        let separators: Vec<usize> = menu
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| match entry {
                EditEntry::Separator => Some(index),
                EditEntry::Item(_) => None,
            })
            .collect();
        assert_eq!(separators, [2, 6]);
    }

    #[test]
    fn selectors_are_responder_actions() {
        for item in items() {
            assert!(
                item.selector.ends_with(':'),
                "selector {} must take the sender",
                item.selector
            );
            assert!(
                ["undo:", "redo:", "cut:", "copy:", "paste:", "selectAll:"]
                    .contains(&item.selector),
                "unexpected selector {}",
                item.selector
            );
        }
    }
}
