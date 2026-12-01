//! The login window of Atic Play: Google in a web view, then the session in the keyring.
//!
//! The window opens the sign in page of Google. When the user is done, the navigation reaches
//! `music.youtube.com` and the account is in the cookies of the web view: we keep the ones we
//! need, write them in the keyring and answer `{"status":"ok"}` on stdout.
//!
//! The answer is always one line of JSON:
//!
//! - `{"status":"ok"}`: the account is signed in and the session is in the keyring.
//! - `{"status":"cancelled"}`: the user closed the window.
//! - `{"status":"error","message":"..."}`: something went wrong.

// The window is a program of its own: it should not open a console next to it.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::cell::Cell;
use std::rc::Rc;
use std::thread;
use std::time::{Duration, SystemTime};

use play_account::{self, Cookie, Session};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};

use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use wry::{WebContext, WebViewBuilder};

#[path = "../mac_menu.rs"]
mod mac_menu;

/// The sign in page of Google, which sends us to YouTube Music.
const LOGIN_URL: &str = "https://accounts.google.com/ServiceLogin?service=youtube&continue=https%3A%2F%2Fmusic.youtube.com%2F";

/// The title of the window.
const TITLE: &str = "Iniciar sesión — Atic Play";

/// How often we look at the cookies of the web view. Short, because the window hides as soon as
/// the login ends: a slow tick would leave YouTube Music on screen for longer than needed.
const TICK: Duration = Duration::from_millis(150);

/// How long we wait for the session after the browser reaches YouTube Music before showing the
/// window again, in ticks (three seconds).
const HIDE_WAIT_TICKS: u32 = 20;

/// What the web view says it is.
///
/// WKWebView's own user agent makes YouTube Music answer with a "browser not supported" page, and
/// the login flow ends on that site; the Mac window presents itself as Safari instead. WebView2 is
/// Chromium and is accepted as it is.
#[cfg(target_os = "macos")]
const USER_AGENT: Option<&str> = Some(
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) \
     Version/18.6 Safari/605.1.15",
);
#[cfg(not(target_os = "macos"))]
const USER_AGENT: Option<&str> = None;

/// How many times in a row we try to save a session that is ready before giving up (about six
/// seconds). A keyring that is busy gets better; one that is broken never will.
const MAX_SAVE_ATTEMPTS: u32 = 40;

/// The tick of the clock that looks at the cookies.
struct Tick;

fn main() {
    logger::init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let printed = Rc::new(Cell::new(false));

    let result = if args.iter().any(|arg| arg == "--logout") {
        play_account::logout()
            .map(|()| "ok")
            .map_err(|err| format!("could not log out: {err:#}"))
    } else {
        login(&printed)
    };

    // The window answers by itself and the process ends with it; this is only for the `--logout`.
    match result {
        Ok(status) => report(&printed, status, None),
        Err(message) => {
            report(&printed, "error", Some(&message));
            std::process::exit(1);
        }
    }
}

/// Opens the login window and waits for the user.
///
/// It never comes back: the window answers and the process ends with it.
fn login(printed: &Rc<Cell<bool>>) -> ! {
    let mut event_loop = EventLoopBuilder::<Tick>::with_user_event().build();
    // The window belongs to Atic Play: it is not a second app, and it is gone as soon as the
    // session is in.
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
        event_loop.set_dock_visibility(false);
    }
    // The Edit menu (Cmd+C/X/V/A/Z in the web view) needs a main menu; an `Accessory`
    // app has none by default. This keeps the policy and the Dock as they are.
    mac_menu::install();
    let proxy = event_loop.create_proxy();

    let window = match WindowBuilder::new()
        .with_title(TITLE)
        .with_inner_size(LogicalSize::new(480.0, 720.0))
        .with_min_inner_size(LogicalSize::new(360.0, 480.0))
        // Shown once the page is on its way: the window never paints an empty rectangle.
        .with_visible(false)
        .build(&event_loop)
    {
        Ok(window) => window,
        Err(err) => {
            report(
                printed,
                "error",
                Some(&format!("could not open the window: {err}")),
            );
            std::process::exit(1);
        }
    };

    set_icon(&window);

    // The web view runs incognito. On macOS that store lives in memory and the data directory
    // would stay empty, so it is not created; WebView2 on Windows needs a folder of its own.
    let data_dir = if cfg!(target_os = "macos") {
        None
    } else {
        let data_dir = play_account::webview_data_dir();
        if let Err(err) = std::fs::create_dir_all(&data_dir) {
            report(
                printed,
                "error",
                Some(&format!("could not create {}: {err}", data_dir.display())),
            );
            std::process::exit(1);
        }
        Some(data_dir)
    };
    let mut context = WebContext::new(data_dir);

    // Set when the browser lands on YouTube Music (the login ends there: the window hides so the
    // site is not left on screen while the session goes to the keyring) and when the first page
    // starts loading (the window shows then).
    let arrived = Rc::new(Cell::new(false));
    let arrived_in_handler = arrived.clone();
    let started = Rc::new(Cell::new(false));
    let started_in_handler = started.clone();

    let mut builder = WebViewBuilder::new_with_web_context(&mut context)
        .with_url("about:blank")
        // Nothing of the browser survives the window: the session only lives where we put it.
        .with_incognito(true)
        .with_navigation_handler(move |url| {
            // Only the host goes to the log: the path and the query can carry login codes.
            log::debug!("navigation: {}", navigation_host(&url));
            if url.starts_with("https://") {
                started_in_handler.set(true);
            }
            if is_music_url(&url) {
                arrived_in_handler.set(true);
            }
            true
        });
    if let Some(user_agent) = USER_AGENT {
        builder = builder.with_user_agent(user_agent);
    }
    let webview = match builder.build(&window) {
        Ok(webview) => webview,
        Err(err) => {
            report(
                printed,
                "error",
                Some(&format!("could not open the web view: {err}")),
            );
            std::process::exit(1);
        }
    };

    // Older versions kept the web view store on disk (macOS used the store of the system even
    // with a data directory): those leftovers may hold a signed-in session and must not be left
    // around. The window now runs incognito, so this is the last time they are needed.
    #[cfg(target_os = "macos")]
    if let Err(err) = play_account::clear_macos_browser_leftovers() {
        log::warn!("could not delete the old browser leftovers: {err:#}");
    }
    if let Err(err) = webview.clear_all_browsing_data() {
        log::warn!("could not clear the browser of the login window: {err}");
    }
    if let Err(err) = webview.load_url(LOGIN_URL) {
        report(
            printed,
            "error",
            Some(&format!("could not open the sign in page: {err}")),
        );
        std::process::exit(1);
    }

    // A clock that wakes us up to look at the cookies while the user signs in.
    thread::spawn(move || {
        loop {
            thread::sleep(TICK);
            if proxy.send_event(Tick).is_err() {
                break;
            }
        }
    });

    let printed = printed.clone();
    let mut hidden = false;
    let mut shown = false;
    let mut waited = 0;
    let mut save_failures = 0;
    event_loop.run(move |event, _, control_flow| {
        match event {
            Event::UserEvent(Tick) => {
                // The first page is on its way: show the window now (not before: an empty window
                // would flash for a moment).
                if started.get() && !shown && !hidden {
                    window.set_visible(true);
                    window.set_focus();
                    shown = true;
                }
                // The login is over: hide the window before the keyring write, which can take a
                // moment, and before the music site has time to paint.
                if arrived.get() && !hidden {
                    window.set_visible(false);
                    hidden = true;
                }
                match session_in_webview(&webview) {
                    Some(session) => {
                        window.set_visible(false);
                        match play_account::save(&session) {
                            Ok(()) => {
                                // The session now lives in Atic Play's own file; the browser's
                                // copy goes away, as it does on Windows with its throwaway profile.
                                let _ = webview.clear_all_browsing_data();
                                report(&printed, "ok", None);
                                *control_flow = ControlFlow::Exit;
                            }
                            Err(err) => {
                                log::error!("could not save the session: {err:#}");
                                save_failures += 1;
                                if save_failures >= MAX_SAVE_ATTEMPTS {
                                    // Not a busy keyring anymore: stop trying and say so.
                                    let _ = webview.clear_all_browsing_data();
                                    report(
                                        &printed,
                                        "error",
                                        Some(&format!(
                                            "No se pudo guardar la sesión en este equipo: {err:#}"
                                        )),
                                    );
                                    std::process::exit(1);
                                }
                                // The keyring may be busy: we try again with the next tick.
                                window.set_visible(true);
                                hidden = false;
                            }
                        }
                    }
                    None if hidden => {
                        // The session did not show up: give the window back so the user can see
                        // what the browser is asking for.
                        waited += 1;
                        if waited > HIDE_WAIT_TICKS {
                            log::warn!("no session after the login; showing the window again");
                            window.set_visible(true);
                            window.set_focus();
                            hidden = false;
                            shown = true;
                            waited = 0;
                            arrived.set(false);
                        }
                    }
                    None => {}
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            }
            | Event::WindowEvent {
                event: WindowEvent::Destroyed,
                ..
            } => {
                // The browser must not keep the account on disk after the window closes.
                let _ = webview.clear_all_browsing_data();
                report(&printed, "cancelled", None);
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    })
}

/// The session of the account, when the web view already has it.
fn session_in_webview(webview: &wry::WebView) -> Option<Session> {
    let url = webview.url().ok()?;
    // Only YouTube Music: a Google page that sets the YouTube cookies (accounts.youtube.com)
    // comes before the login is really over.
    if !is_music_url(&url) {
        return None;
    }

    // Every cookie of the web view, not `cookies_for_url`: wry compares the cookie's domain with
    // the URL's exactly, and YouTube's session cookies belong to `.youtube.com`, which never
    // equals `music.youtube.com`.
    let cookies: Vec<Cookie> = webview
        .cookies()
        .ok()?
        .iter()
        .map(|cookie| Cookie {
            name: cookie.name().to_string(),
            value: cookie.value().to_string(),
            domain: cookie.domain().map(str::to_string),
        })
        .collect();

    // Filter first: the session is built out of the kept cookies, so that is what has to be
    // complete (a SID family that only exists under another Google domain would be dropped).
    let kept = play_account::cookies::filter(&cookies);
    if !play_account::cookies::has_complete_session(&kept) {
        return None;
    }

    let header = play_account::cookies::header(&kept);
    if header.is_empty() {
        return None;
    }

    Some(Session {
        cookies: header,
        saved_at: SystemTime::now(),
    })
}

/// The host of a navigation url, for the logs: the path and the query can carry login codes.
fn navigation_host(url: &str) -> &str {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// `true` when the url is YouTube Music, where the session is complete.
fn is_music_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    host.eq_ignore_ascii_case("music.youtube.com")
}

/// Writes the answer on stdout: one line of JSON and nothing else.
///
/// The cookies never go through here: the session is in the keyring.
fn report(printed: &Cell<bool>, status: &str, message: Option<&str>) {
    if printed.replace(true) {
        return;
    }

    let mut line = format!("{{\"status\":\"{status}\"");
    if let Some(message) = message {
        line.push_str(&format!(",\"message\":{}", json_string(message)));
    }
    line.push('}');

    println!("{line}");
}

/// A string as JSON.
fn json_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string())
}

/// The icon of the app, when we find it.
#[cfg(all(windows, target_pointer_width = "64"))]
fn icon_path() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;

    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;

    let candidates = [
        dir.join("atic-play.ico"),
        dir.join("assets").join("brand").join("atic-play.ico"),
        // While we develop, the icon is still in the app crate.
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("app")
            .join("assets")
            .join("brand")
            .join("atic-play.ico"),
    ];

    candidates.into_iter().find(|path| path.is_file())
}

/// Puts the icon of the app in the window.
#[cfg(all(windows, target_pointer_width = "64"))]
fn set_icon(window: &tao::window::Window) {
    use std::os::windows::ffi::OsStrExt;
    use tao::platform::windows::WindowExtWindows;

    let Some(path) = icon_path() else {
        return;
    };
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let module = win::GetModuleHandleW(std::ptr::null());
        let big = win::LoadImageW(
            module,
            wide.as_ptr(),
            win::IMAGE_ICON,
            win::GetSystemMetrics(win::SM_CXICON),
            win::GetSystemMetrics(win::SM_CYICON),
            win::LR_LOADFROMFILE,
        );
        if big.is_null() {
            log::debug!("the icon {} could not be loaded", path.display());
            return;
        }

        let small = win::LoadImageW(
            module,
            wide.as_ptr(),
            win::IMAGE_ICON,
            win::GetSystemMetrics(win::SM_CXSMICON),
            win::GetSystemMetrics(win::SM_CYSMICON),
            win::LR_LOADFROMFILE,
        );

        let hwnd = window.hwnd() as *mut _;
        win::SendMessageW(hwnd, win::WM_SETICON, win::ICON_BIG as usize, big as isize);
        if !small.is_null() {
            win::SendMessageW(
                hwnd,
                win::WM_SETICON,
                win::ICON_SMALL as usize,
                small as isize,
            );
        }
    }
}

/// Puts the icon of the app in the window.
#[cfg(not(all(windows, target_pointer_width = "64")))]
fn set_icon(_window: &tao::window::Window) {}

/// The few calls to Windows we need for the icon.
#[cfg(all(windows, target_pointer_width = "64"))]
mod win {
    use std::ffi::c_void;

    pub const IMAGE_ICON: u32 = 1;
    pub const LR_LOADFROMFILE: u32 = 0x0010;
    pub const WM_SETICON: u32 = 0x0080;
    pub const ICON_BIG: u32 = 1;
    pub const ICON_SMALL: u32 = 0;
    pub const SM_CXICON: i32 = 11;
    pub const SM_CYICON: i32 = 12;
    pub const SM_CXSMICON: i32 = 49;
    pub const SM_CYSMICON: i32 = 50;

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn LoadImageW(
            hinst: *mut c_void,
            name: *const u16,
            image_type: u32,
            cx: i32,
            cy: i32,
            load: u32,
        ) -> *mut c_void;

        pub fn SendMessageW(hwnd: *mut c_void, message: u32, wparam: usize, lparam: isize)
        -> isize;

        pub fn GetSystemMetrics(index: i32) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn GetModuleHandleW(module: *const u16) -> *mut c_void;
    }
}

/// A logger that writes to stderr, so the app that opened the window sees what it is doing.
mod logger {
    use log::{Level, Metadata, Record};

    struct Stderr;

    static LOGGER: Stderr = Stderr;

    impl log::Log for Stderr {
        fn enabled(&self, metadata: &Metadata) -> bool {
            metadata.level() <= level()
        }

        fn log(&self, record: &Record) {
            if self.enabled(record.metadata()) {
                eprintln!("[login] {}: {}", record.level(), record.args());
            }
        }

        fn flush(&self) {}
    }

    /// The level of the messages, from `RUST_LOG`.
    fn level() -> Level {
        match std::env::var("RUST_LOG")
            .unwrap_or_default()
            .to_lowercase()
            .as_str()
        {
            "trace" => Level::Trace,
            "debug" => Level::Debug,
            "warn" => Level::Warn,
            "error" => Level::Error,
            _ => Level::Info,
        }
    }

    pub fn init() {
        let _ = log::set_logger(&LOGGER);
        log::set_max_level(level().to_level_filter());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_host_is_logged() {
        assert_eq!(
            navigation_host("https://music.youtube.com/watch?v=abc&code=secret-code"),
            "music.youtube.com"
        );
        assert_eq!(
            navigation_host("https://accounts.google.com/ServiceLogin?continue=https%3A%2F%2Fsecret"),
            "accounts.google.com"
        );
        assert_eq!(navigation_host("about:blank"), "about:blank");
    }
}
