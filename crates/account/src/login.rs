//! The login window: a program that lives next to the app and signs in with Google.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use serde::Deserialize;

use crate::Session;

/// The name of the login window.
const LOGIN_BINARY: &str = "atic-play-login";

/// What the login window answers on stdout.
#[derive(Debug, Deserialize)]
struct Answer {
    status: String,
    #[serde(default)]
    message: Option<String>,
}

/// The path of the login window: it lives next to the app.
pub fn login_binary_path() -> PathBuf {
    let name = if cfg!(windows) {
        format!("{LOGIN_BINARY}.exe")
    } else {
        LOGIN_BINARY.to_string()
    };

    match std::env::current_exe() {
        Ok(exe) => exe.with_file_name(name),
        Err(_) => PathBuf::from(name),
    }
}

/// How long the login window can stay open before we close it ourselves.
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// How often we look at the window while we wait for it.
const POLL: Duration = Duration::from_millis(100);

/// How long we wait for the rest of the output once the window process is gone.
const OUTPUT_GRACE: Duration = Duration::from_secs(2);

/// A handle that closes a login window from another thread.
///
/// Clone it, hand one copy to [`run_login_cancellable`] and call [`LoginCancel::cancel`] on the
/// other (for instance when the user leaves the screen that asked for the login).
#[derive(Clone, Debug, Default)]
pub struct LoginCancel {
    cancelled: Arc<AtomicBool>,
}

impl LoginCancel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Asks the login window to close. The waiting call answers `Ok(None)`, as if the user had
    /// closed the window.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// What the window process came to.
#[derive(Debug)]
enum Outcome {
    Answer(Answer),
    Cancelled,
}

/// Opens the login window and waits for it, at most [`LOGIN_TIMEOUT`].
///
/// `Ok(None)` when the user closed the window without signing in. The session itself is written in
/// the keyring by the login window, so it never travels through the pipe.
pub fn run_login() -> anyhow::Result<Option<Session>> {
    run_login_cancellable(&LoginCancel::new(), LOGIN_TIMEOUT)
}

/// Like [`run_login`], with a time limit of your own and a handle to close the window early.
///
/// When the time runs out the window process is killed and the error says so; when `cancel` is
/// used the window is killed and the answer is `Ok(None)`. Either way no process is left behind.
pub fn run_login_cancellable(
    cancel: &LoginCancel,
    timeout: Duration,
) -> anyhow::Result<Option<Session>> {
    let path = login_binary_path();
    if !path.is_file() {
        bail!(
            "falta la ventana de inicio de sesión junto a la app ({}). Compila el workspace \
             completo con `cargo build --workspace`",
            path.display()
        );
    }

    let mut command = Command::new(&path);
    command.stdin(Stdio::null()).stderr(Stdio::inherit());
    let answer = match wait_for_answer(command, cancel, timeout)? {
        Outcome::Answer(answer) => answer,
        Outcome::Cancelled => return Ok(None),
    };

    match answer.status.as_str() {
        "ok" => crate::load(),
        "cancelled" => Ok(None),
        other => bail!(
            "{}",
            answer
                .message
                .unwrap_or_else(|| format!("la ventana de inicio de sesión falló ({other})"))
        ),
    }
}

/// Runs the window process and reads its one-line answer, with a time limit and a way out.
fn wait_for_answer(
    mut command: Command,
    cancel: &LoginCancel,
    timeout: Duration,
) -> anyhow::Result<Outcome> {
    let mut child = command
        .stdout(Stdio::piped())
        .spawn()
        .context("no se pudo abrir la ventana de inicio de sesión")?;

    // The pipe is read on its own thread so a full buffer never blocks the window.
    let mut stdout = child.stdout.take();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut text = String::new();
        if let Some(stdout) = stdout.as_mut() {
            let mut bytes = Vec::new();
            let _ = stdout.read_to_end(&mut bytes);
            text = String::from_utf8_lossy(&bytes).into_owned();
        }
        let _ = sender.send(text);
    });

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(err) => {
                kill_and_reap(&mut child);
                return Err(err).context("no se pudo esperar la ventana de inicio de sesión");
            }
        }

        if cancel.is_cancelled() {
            kill_and_reap(&mut child);
            return Ok(Outcome::Cancelled);
        }
        if started.elapsed() >= timeout {
            kill_and_reap(&mut child);
            bail!(
                "el inicio de sesión tardó demasiado y se cerró la ventana. Inténtalo de nuevo"
            );
        }
        thread::sleep(POLL);
    };

    // The process is gone, so its pipe closes and the reader finishes; the limit only protects us
    // from a stray child that kept the pipe open.
    let stdout = receiver.recv_timeout(OUTPUT_GRACE).unwrap_or_default();
    let line = stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| {
            anyhow!(
                "la ventana de inicio de sesión no respondió (código {})",
                status
            )
        })?;

    let answer: Answer = serde_json::from_str(line)
        .context("la ventana de inicio de sesión respondió algo que no se pudo leer")?;
    Ok(Outcome::Answer(answer))
}

/// Kills the window process and collects it, so it does not stay around as a zombie.
fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script).stdin(Stdio::null());
        command
    }

    fn process_is_alive(pid: u32) -> bool {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// A script that writes its pid in a temp file and then sleeps as the same process.
    fn sleeper(name: &str) -> (Command, std::path::PathBuf) {
        let pid_file = std::env::temp_dir().join(format!(
            "atic-login-test-{name}-{}.pid",
            std::process::id()
        ));
        let script = format!("echo $$ > '{}'; exec sleep 30", pid_file.display());
        (shell(&script), pid_file)
    }

    fn pid_of(pid_file: &std::path::Path) -> u32 {
        let text = std::fs::read_to_string(pid_file).expect("the script wrote its pid");
        let _ = std::fs::remove_file(pid_file);
        text.trim().parse().expect("a pid")
    }

    #[test]
    fn it_reads_the_answer_of_the_window() {
        let command = shell("echo '{\"status\":\"cancelled\"}'");
        let outcome = wait_for_answer(command, &LoginCancel::new(), Duration::from_secs(10)).unwrap();
        match outcome {
            Outcome::Answer(answer) => assert_eq!(answer.status, "cancelled"),
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[test]
    fn an_error_answer_carries_its_message() {
        let command = shell("echo '{\"status\":\"error\",\"message\":\"algo falló\"}'");
        let outcome = wait_for_answer(command, &LoginCancel::new(), Duration::from_secs(10)).unwrap();
        match outcome {
            Outcome::Answer(answer) => assert_eq!(answer.message.as_deref(), Some("algo falló")),
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[test]
    fn a_window_that_says_nothing_is_an_error() {
        let result = wait_for_answer(shell("exit 3"), &LoginCancel::new(), Duration::from_secs(10));
        let message = result.unwrap_err().to_string();
        assert!(message.contains("no respondió"), "unexpected: {message}");
    }

    #[test]
    fn a_window_that_never_ends_is_killed_after_the_timeout() {
        let (command, pid_file) = sleeper("timeout");
        let started = Instant::now();
        let result = wait_for_answer(command, &LoginCancel::new(), Duration::from_millis(1200));
        let message = result.unwrap_err().to_string();
        assert!(message.contains("tardó demasiado"), "unexpected: {message}");
        assert!(started.elapsed() < Duration::from_secs(10));

        let pid = pid_of(&pid_file);
        assert!(!process_is_alive(pid), "the window process was left behind");
    }

    #[test]
    fn cancelling_kills_the_window_and_answers_none() {
        let (command, pid_file) = sleeper("cancel");
        let cancel = LoginCancel::new();
        let from_other_thread = cancel.clone();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(900));
            from_other_thread.cancel();
        });

        let outcome = wait_for_answer(command, &cancel, Duration::from_secs(60)).unwrap();
        canceller.join().unwrap();
        assert!(matches!(outcome, Outcome::Cancelled));

        let pid = pid_of(&pid_file);
        assert!(!process_is_alive(pid), "the window process was left behind");
    }
}
