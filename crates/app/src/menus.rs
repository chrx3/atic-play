//! The menu bar of macOS.
//!
//! GPUI only draws menus on macOS; on Windows and Linux every command is reached by its keys.
//! The items send the actions the shell already handles, so the menu adds discoverability and
//! the system commands (Quit, Close, Minimize, editing) without a second way of doing things.

use gpui::{App, KeyBinding, Menu, MenuItem, OsAction, actions};

use crate::shortcuts::{
    CycleRepeat, FocusSearch, NextTrack, PreviousTrack, SeekBack, SeekForward, ShowShortcuts,
    ToggleLike, ToggleMute, ToggleNow, TogglePlay, ToggleQueue, ToggleShuffle,
};

/// What the Finder and the menu bar call the app.
const APP_NAME: &str = "Atic Play";

actions!(menus, [
    About,
    Preferences,
    Fullscreen,
    Quit,
    CloseWindow,
    MinimizeWindow,
    ZoomWindow,
    Hide,
    HideOthers,
    ShowAll,
]);

pub fn init(cx: &mut App) {
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &CloseWindow, cx| {
        // The action runs while its window is being updated, so the window is touched afterwards.
        cx.defer(|cx| {
            let Some(window) = cx.active_window() else {
                return;
            };
            // The same decision as the red button: hide the window, or close it and quit.
            window
                .update(cx, |_, window, cx| {
                    if crate::tray::request_close(window, cx) {
                        window.remove_window();
                    }
                })
                .ok();
        });
    });
    cx.on_action(|_: &MinimizeWindow, cx| {
        // Like `CloseWindow` above: the action runs while its window is being updated, so the
        // window is touched afterwards.
        cx.defer(|cx| {
            let Some(window) = cx.active_window() else {
                return;
            };
            window.update(cx, |_, window, _| window.minimize_window()).ok();
        });
    });
    cx.on_action(|_: &ZoomWindow, cx| {
        cx.defer(|cx| {
            let Some(window) = cx.active_window() else {
                return;
            };
            window.update(cx, |_, window, _| window.zoom_window()).ok();
        });
    });
    cx.on_action(|_: &Fullscreen, cx| {
        cx.defer(|cx| {
            let Some(window) = cx.active_window() else {
                return;
            };
            window.update(cx, |_, window, _| window.toggle_fullscreen()).ok();
        });
    });
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());

    // The keys of the system commands, so Cmd+Q/W/M/H work as everywhere else on macOS.
    cx.bind_keys([
        KeyBinding::new("cmd-,", Preferences, None),
        KeyBinding::new("ctrl-cmd-f", Fullscreen, None),
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-m", MinimizeWindow, None),
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("cmd-alt-h", HideOthers, None),
    ]);

    cx.set_menus(menus());
    cx.set_dock_menu(vec![
        MenuItem::action("Reproducir o pausar", TogglePlay),
        MenuItem::action("Siguiente", NextTrack),
        MenuItem::action("Anterior", PreviousTrack),
    ]);
}

fn menus() -> Vec<Menu> {
    vec![
        Menu {
            name: APP_NAME.into(),
            items: vec![
                MenuItem::action(format!("Acerca de {APP_NAME}"), About),
                MenuItem::action("Preferencias…", Preferences),
                MenuItem::separator(),
                MenuItem::action("Atajos de teclado…", ShowShortcuts),
                MenuItem::separator(),
                MenuItem::os_submenu("Servicios", gpui::SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action(format!("Ocultar {APP_NAME}"), Hide),
                MenuItem::action("Ocultar otros", HideOthers),
                MenuItem::action("Mostrar todo", ShowAll),
                MenuItem::separator(),
                MenuItem::action(format!("Salir de {APP_NAME}"), Quit),
            ],
        },
        Menu {
            name: "Edición".into(),
            items: vec![
                MenuItem::os_action("Cortar", gpui_m3::Cut, OsAction::Cut),
                MenuItem::os_action("Copiar", gpui_m3::Copy, OsAction::Copy),
                MenuItem::os_action("Pegar", gpui_m3::Paste, OsAction::Paste),
                MenuItem::os_action("Seleccionar todo", gpui_m3::SelectAll, OsAction::SelectAll),
                MenuItem::separator(),
                MenuItem::action("Buscar", FocusSearch),
            ],
        },
        Menu {
            name: "Reproducción".into(),
            items: vec![
                MenuItem::action("Siguiente", NextTrack),
                MenuItem::action("Anterior", PreviousTrack),
                MenuItem::action("Me gusta", ToggleLike),
                MenuItem::separator(),
                MenuItem::action("Cola", ToggleQueue),
                MenuItem::action("Reproduciendo", ToggleNow),
                MenuItem::separator(),
                MenuItem::action("Retroceder 5 s", SeekBack),
                MenuItem::action("Adelantar 5 s", SeekForward),
                MenuItem::action("Silenciar", ToggleMute),
                MenuItem::action("Aleatorio", ToggleShuffle),
                MenuItem::action("Repetir", CycleRepeat),
            ],
        },
        Menu {
            name: "Ver".into(),
            items: vec![MenuItem::action("Pantalla completa", Fullscreen)],
        },
        Menu {
            name: "Ventana".into(),
            items: vec![
                MenuItem::action("Minimizar", MinimizeWindow),
                MenuItem::action("Zoom", ZoomWindow),
                MenuItem::separator(),
                MenuItem::action("Cerrar ventana", CloseWindow),
            ],
        },
    ]
}
