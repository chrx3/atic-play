//! The keyboard: one action per thing the app can do from anywhere, the bindings that reach them
//! and the list the shortcut dialog shows.
//!
//! The bindings hang off the `Shell` key context, so they only fire inside the app window, and
//! they step aside while a text field or text area has the keys: a space in the search box is a
//! space, not a play/pause, and an arrow moves the caret, not the song.
//!
//! `secondary` is Ctrl on Windows and Linux and ⌘ on macOS.

use gpui::{App, KeyBinding, actions};

actions!(shortcuts, [
    TogglePlay,
    FocusSearch,
    GoBack,
    NextTrack,
    PreviousTrack,
    VolumeUp,
    VolumeDown,
    ToggleLike,
    ToggleQueue,
    ToggleNow,
    SeekBack,
    SeekForward,
    ToggleMute,
    ToggleShuffle,
    CycleRepeat,
    SpeedUp,
    SpeedDown,
    ShowShortcuts,
    CloseDialog,
]);

/// How far the arrow keys jump, in seconds.
pub const SEEK_STEP: f32 = 5.;

/// The key context the bindings hang off: the root of the shell.
pub const CONTEXT: &str = "Shell";

/// Everything is bound under the shell, and never while a text field or text area has the focus.
const SHELL: &str = "Shell && !M3TextField && !M3TextArea";

/// The reference the shortcut dialog shows, in the order it shows it. The names follow the
/// platform: ⌘ on macOS, Ctrl everywhere else.
#[cfg(target_os = "macos")]
pub const BINDINGS: &[(&str, &str)] = &[
    ("Espacio", "Reproducir o pausar"),
    ("←", "Retroceder 5 s"),
    ("→", "Adelantar 5 s"),
    ("M", "Silenciar o activar el sonido"),
    ("S", "Aleatorio"),
    ("R", "Repetir"),
    ("[", "Bajar la velocidad"),
    ("]", "Subir la velocidad"),
    ("⌘F", "Buscar"),
    ("⌘[", "Volver"),
    ("⌘→", "Siguiente"),
    ("⌘←", "Anterior"),
    ("⌘↑", "Subir el volumen"),
    ("⌘↓", "Bajar el volumen"),
    ("⌘L", "Me gusta"),
    ("⌘C", "Abrir o cerrar la cola"),
    ("⌘N", "Abrir o cerrar Reproduciendo"),
    ("⌘/", "Ver estos atajos"),
];
#[cfg(not(target_os = "macos"))]
pub const BINDINGS: &[(&str, &str)] = &[
    ("Espacio", "Reproducir o pausar"),
    ("←", "Retroceder 5 s"),
    ("→", "Adelantar 5 s"),
    ("M", "Silenciar o activar el sonido"),
    ("S", "Aleatorio"),
    ("R", "Repetir"),
    ("[", "Bajar la velocidad"),
    ("]", "Subir la velocidad"),
    ("Ctrl+F", "Buscar"),
    ("Alt+←", "Volver"),
    ("Ctrl+→", "Siguiente"),
    ("Ctrl+←", "Anterior"),
    ("Ctrl+↑", "Subir el volumen"),
    ("Ctrl+↓", "Bajar el volumen"),
    ("Ctrl+L", "Me gusta"),
    ("Ctrl+C", "Abrir o cerrar la cola"),
    ("Ctrl+N", "Abrir o cerrar Reproduciendo"),
    ("Ctrl+/", "Ver estos atajos"),
];

/// Every key binding of the shell. The shortcut dialog lists them from [`BINDINGS`]; the test
/// below keeps both in step.
fn bindings() -> Vec<KeyBinding> {
    let mut bindings = vec![
        KeyBinding::new("space", TogglePlay, Some(SHELL)),
        KeyBinding::new("left", SeekBack, Some(SHELL)),
        KeyBinding::new("right", SeekForward, Some(SHELL)),
        KeyBinding::new("m", ToggleMute, Some(SHELL)),
        KeyBinding::new("s", ToggleShuffle, Some(SHELL)),
        KeyBinding::new("r", CycleRepeat, Some(SHELL)),
        KeyBinding::new("[", SpeedDown, Some(SHELL)),
        KeyBinding::new("]", SpeedUp, Some(SHELL)),
        KeyBinding::new("secondary-f", FocusSearch, Some(SHELL)),
        KeyBinding::new("alt-left", GoBack, Some(SHELL)),
        KeyBinding::new("secondary-right", NextTrack, Some(SHELL)),
        KeyBinding::new("secondary-left", PreviousTrack, Some(SHELL)),
        KeyBinding::new("secondary-up", VolumeUp, Some(SHELL)),
        KeyBinding::new("secondary-down", VolumeDown, Some(SHELL)),
        KeyBinding::new("secondary-l", ToggleLike, Some(SHELL)),
        KeyBinding::new("secondary-c", ToggleQueue, Some(SHELL)),
        KeyBinding::new("secondary-n", ToggleNow, Some(SHELL)),
        KeyBinding::new("secondary-/", ShowShortcuts, Some(SHELL)),
        // Escape puts away whatever dialog is up; the text fields handle their own.
        KeyBinding::new("escape", CloseDialog, Some(SHELL)),
    ];
    // macOS goes back like a browser: ⌘[ (and Alt+← still works).
    #[cfg(target_os = "macos")]
    bindings.push(KeyBinding::new("cmd-[", GoBack, Some(SHELL)));
    bindings
}

/// Registers the bindings. Called once, before the first window opens.
pub fn install(cx: &mut App) {
    cx.bind_keys(bindings());
}

/// A one-line reminder of the transport shortcuts, for the account sheet and the empty states.
#[cfg(target_os = "macos")]
pub fn summary() -> &'static str {
    "Espacio reproduce y pausa · ← → saltan 5 s · ⌘← → cambia de canción · ⌘L da Me gusta"
}

/// A one-line reminder of the transport shortcuts, for the account sheet and the empty states.
#[cfg(not(target_os = "macos"))]
pub fn summary() -> &'static str {
    "Espacio reproduce y pausa · ← → saltan 5 s · Ctrl+← → cambia de canción · Ctrl+L da Me gusta"
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bindings the dialog does not list on purpose: Escape (it just closes things) and, on
    /// macOS, Alt+← next to ⌘[ for going back.
    const UNLISTED: usize = if cfg!(target_os = "macos") { 2 } else { 1 };

    #[test]
    fn the_reference_matches_the_bindings() {
        // The dialog must not promise what is not bound, nor hide what is.
        assert_eq!(BINDINGS.len() + UNLISTED, bindings().len());
        for (keys, what) in BINDINGS {
            assert!(!keys.is_empty());
            assert!(!what.is_empty());
        }
        assert!(BINDINGS.iter().any(|(_, what)| what.contains("Me gusta")));
        assert!(BINDINGS.iter().any(|(keys, _)| *keys == "Espacio"));
        assert!(BINDINGS.iter().any(|(keys, _)| *keys == "←"));
        assert!(BINDINGS.iter().any(|(keys, _)| *keys == "→"));
    }

    #[test]
    fn the_context_steps_aside_for_text_fields() {
        assert!(SHELL.contains("!M3TextField"));
        assert!(SHELL.contains("!M3TextArea"));
        assert!(CONTEXT == "Shell");
    }
}
