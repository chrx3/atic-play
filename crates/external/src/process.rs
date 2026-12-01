//! One running adapter: spawn, speak JSON-RPC over stdio, watch it die.
//!
//! The child starts with a CLEAN environment (only a minimal `PATH`, `LANG`,
//! `ATIC_PROVIDER=1`, `NO_COLOR=1` and its own `ATIC_DATA_DIR`): it never sees the user
//! environment or other providers' secrets. `cwd` is the adapter folder. `stdin` carries one
//! JSON-RPC message per line; `stdout` answers the same way; `stderr` is human logs kept in a
//! 64 KiB ring for the «Ver registros» view.
//!
//! Calls are concurrent by id through a pending table; a reader thread never blocks. Dropping
//! the connection closes `stdin`, waits ~2 s and kills the child so no orphans remain.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde_json::Value;

use crate::error::{ExternalError, RpcError};
use crate::limits::{MAX_MESSAGE_BYTES, STDERR_RING_BYTES, method, timeout_for};
use crate::manifest::{AdapterManifest, resolve_entry, sha256_of};
use crate::proto::{Hello, Incoming, PermissionsInUse, RpcRequest, initialize_params};

/// Events the adapter pushes without being asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdapterEvent {
    AuthChanged,
    CatalogChanged,
}

/// A live adapter process with its JSON-RPC connection.
pub struct AdapterConnection {
    manifest: AdapterManifest,
    dir: PathBuf,
    data_dir: PathBuf,
    executable: PathBuf,
    child: Mutex<Option<Child>>,
    stdin: Mutex<Option<ChildStdin>>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, mpsc::Sender<Result<Value, RpcError>>>>,
    events_tx: mpsc::Sender<AdapterEvent>,
    events_rx: Mutex<mpsc::Receiver<AdapterEvent>>,
    stderr_ring: Arc<Mutex<VecDeque<u8>>>,
    dead: AtomicBool,
    hello: Mutex<Hello>,
}

impl AdapterConnection {
    /// Spawns the adapter, handshakes and returns the live connection.
    pub fn spawn(
        manifest: &AdapterManifest,
        dir: &Path,
        data_dir: &Path,
    ) -> Result<Arc<Self>, ExternalError> {
        let executable = resolve_entry(dir, &manifest.command).map_err(ExternalError::Invalid)?;
        let declared = manifest.sha256.to_ascii_lowercase();
        let current = sha256_of(&executable).map_err(ExternalError::Invalid)?;
        if !current.eq_ignore_ascii_case(&declared) {
            return Err(ExternalError::HashChanged);
        }
        std::fs::create_dir_all(data_dir)
            .map_err(|error| ExternalError::Invalid(format!("no se pudo crear su carpeta de datos ({error})")))?;

        let mut command = Command::new(&executable);
        command.current_dir(dir);
        command.args(&manifest.args);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        // A clean environment: nothing of the user, no secrets, no tokens.
        command.env_clear();
        command.env("PATH", minimal_path());
        command.env("LANG", "es_CL.UTF-8");
        command.env("ATIC_PROVIDER", "1");
        command.env("NO_COLOR", "1");
        command.env("ATIC_DATA_DIR", data_dir);
        // Keep the temp dir sane on macOS without leaking anything else.
        if let Ok(tmp) = std::env::var("TMPDIR")
            && !tmp.is_empty()
        {
            command.env("TMPDIR", tmp);
        }

        let mut child = command.spawn().map_err(|error| {
            ExternalError::Unavailable(format!("no se pudo lanzar el adaptador ({error})"))
        })?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or_else(|| ExternalError::Unavailable("el adaptador no habla".into()))?;
        let stderr = child.stderr.take();

        let (events_tx, events_rx) = mpsc::channel();
        let connection = Arc::new(Self {
            manifest: manifest.clone(),
            dir: dir.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            executable,
            child: Mutex::new(Some(child)),
            stdin: Mutex::new(stdin),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            events_tx,
            events_rx: Mutex::new(events_rx),
            stderr_ring: Arc::new(Mutex::new(VecDeque::new())),
            dead: AtomicBool::new(false),
            hello: Mutex::new(Hello {
                provider_id: manifest.provider_id.clone(),
                name: manifest.name.clone(),
                api_version: manifest.api_version.clone(),
                capabilities: Vec::new(),
                permissions_in_use: PermissionsInUse::default(),
            }),
        });

        spawn_stdout_reader(Arc::clone(&connection), stdout);
        spawn_stderr_drain(Arc::clone(&connection), stderr);

        // The handshake: initialize with a timeout, check the version, then notify.
        let hello: Hello = connection.call(method::INITIALIZE, initialize_params())?;
        if hello.provider_id != manifest.provider_id {
            connection.shutdown();
            return Err(ExternalError::Invalid("el adaptador dice ser otro proveedor".into()));
        }
        if !crate::limits::compatible(crate::limits::API_VERSION, &hello.api_version) {
            connection.shutdown();
            return Err(ExternalError::Incompatible);
        }
        // Checks the manifest hash once more: the file must not have changed under us.
        if let Ok(now) = sha256_of(&connection.executable)
            && !now.eq_ignore_ascii_case(&manifest.sha256)
        {
            connection.shutdown();
            return Err(ExternalError::HashChanged);
        }
        let _ = connection.notify(method::INITIALIZED, serde_json::json!({}));

        *connection.hello.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = hello;

        Ok(connection)
    }

    /// What the handshake learned.
    pub fn hello(&self) -> Hello {
        self.hello.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    /// The validated manifest this connection runs.
    pub fn manifest(&self) -> &AdapterManifest {
        &self.manifest
    }

    /// The adapter folder (`cwd` of the child).
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The private data folder given to the child as `ATIC_DATA_DIR`.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Whether the process already died.
    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    /// The last bytes of `stderr`, for the «Ver registros» view (bounded to 64 KiB).
    pub fn stderr_log(&self) -> String {
        let ring = self.stderr_ring.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        String::from_utf8_lossy(&ring.iter().copied().collect::<Vec<u8>>()).to_string()
    }

    /// Drains adapter notifications received so far.
    pub fn drain_events(&self) -> Vec<AdapterEvent> {
        let rx = self.events_rx.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut out = Vec::new();
        while let Ok(event) = rx.try_recv() {
            out.push(event);
        }
        out
    }

    /// Calls `method` and decodes the result. Times out per method; on timeout a
    /// `$/cancelRequest` is sent and the error maps to `Network`.
    pub fn call<T: serde::de::DeserializeOwned>(
        &self,
        rpc_method: &str,
        params: Value,
    ) -> Result<T, ExternalError> {
        let value = self.call_raw(rpc_method, params)?;
        serde_json::from_value(value)
            .map_err(|error| ExternalError::Invalid(format!("el adaptador respondió algo inesperado ({error})")))
    }

    /// Calls `method` and answers the raw JSON result. Times out per method; on timeout a
    /// `$/cancelRequest` is sent and the error maps to `Network`.
    pub fn call_raw(&self, rpc_method: &str, params: Value) -> Result<Value, ExternalError> {
        let timeout = timeout_for(rpc_method);
        let call = self.start_call(rpc_method, params)?;
        self.wait_call(call, timeout)
    }

    /// Calls with an explicit timeout (tests use it for fast cancellation checks).
    pub fn call_raw_with_timeout(
        &self,
        rpc_method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ExternalError> {
        let call = self.start_call(rpc_method, params)?;
        self.wait_call(call, timeout)
    }

    /// Starts a call without waiting: the caller waits with [`wait_call`](Self::wait_call)
    /// and may [`cancel`](Self::cancel) it meanwhile through `call.id`.
    pub fn start_call(&self, rpc_method: &str, params: Value) -> Result<StartedCall, ExternalError> {
        if self.is_dead() {
            return Err(ExternalError::Unavailable("el adaptador se cerró".into()));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        {
            let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            pending.insert(id, tx);
        }
        let request = RpcRequest::call(id, rpc_method, params);
        if let Err(error) = self.send_line(&request) {
            self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&id);
            return Err(error);
        }
        Ok(StartedCall { id, rx: Some(rx) })
    }

    /// Waits for a call started with [`start_call`](Self::start_call). On timeout a
    /// `$/cancelRequest` is sent and the error is `Network`.
    pub fn wait_call(&self, call: StartedCall, timeout: Duration) -> Result<Value, ExternalError> {
        let StartedCall { id, rx } = call;
        let rx = rx.expect("a started call waits exactly once");
        match rx.recv_timeout(timeout) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(rpc)) => Err(map_rpc_error(rpc)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&id);
                let _ = self.notify(method::CANCEL, serde_json::json!({ "id": id }));
                Err(ExternalError::Network("se agotó el tiempo de espera".into()))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ExternalError::Unavailable("el adaptador se cerró".into())),
        }
    }

    /// Sends `$/cancelRequest{id}` for a call started with [`call_raw`](Self::call_raw).
    /// The adapter answers the original id with `REQUEST_CANCELLED`.
    pub fn cancel(&self, id: u64) {
        let _ = self.notify(method::CANCEL, serde_json::json!({ "id": id }));
    }

    /// Sends a notification (no answer expected).
    pub fn notify(&self, rpc_method: &str, params: Value) -> Result<(), ExternalError> {
        if self.is_dead() {
            return Err(ExternalError::Unavailable("el adaptador se cerró".into()));
        }
        self.send_line(&RpcRequest::notify(rpc_method, params))
    }

    fn send_line(&self, request: &RpcRequest) -> Result<(), ExternalError> {
        let mut line = serde_json::to_string(request)
            .map_err(|error| ExternalError::Invalid(format!("no se pudo codificar el pedido ({error})")))?;
        if line.len() > MAX_MESSAGE_BYTES {
            return Err(ExternalError::Invalid("el pedido supera los 8 MiB".into()));
        }
        line.push('\n');
        let mut stdin = self.stdin.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(pipe) = stdin.as_mut() else {
            return Err(ExternalError::Unavailable("el adaptador se cerró".into()));
        };
        pipe.write_all(line.as_bytes()).map_err(|_| ExternalError::Unavailable("el adaptador se cerró".into()))?;
        pipe.flush().map_err(|_| ExternalError::Unavailable("el adaptador se cerró".into()))?;
        Ok(())
    }

    /// Closes `stdin`, waits ~2 s and kills the child; reaps it so no orphans remain.
    pub fn shutdown(&self) {
        self.dead.store(true, Ordering::SeqCst);
        // Fails every pending call so nobody hangs.
        {
            let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(RpcError::new(-32603, "adapter closed")));
            }
        }
        // Closing stdin is the polite stop: most adapters exit on EOF.
        {
            let mut stdin = self.stdin.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            *stdin = None;
        }
        // Gives it ~2 s, then kills it (and reaps it either way).
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let done = {
                let mut child = self.child.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                match child.as_mut() {
                    None => true,
                    Some(process) => match process.try_wait() {
                        Ok(Some(_)) => {
                            let _ = child.take();
                            true
                        }
                        Ok(None) => false,
                        Err(_) => true,
                    },
                }
            };
            if done || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        {
            let mut child = self.child.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(mut process) = child.take() {
                let _ = process.kill();
                let _ = process.wait();
            }
        }
    }

    fn on_stdout_eof(&self) {
        self.dead.store(true, Ordering::SeqCst);
        let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for (_, tx) in pending.drain() {
            let _ = tx.send(Err(RpcError::new(-32603, "adapter closed")));
        }
    }

    fn on_line(&self, line: &str) {
        if line.len() > MAX_MESSAGE_BYTES {
            log::debug!("external {}: adapter sent a line over 8 MiB; dropping it", self.manifest.provider_id);
            self.on_stdout_eof();
            return;
        }
        let incoming: Result<Incoming, _> = serde_json::from_str(line);
        let Ok(incoming) = incoming else {
            log::debug!("external {}: adapter sent unparsable JSON", self.manifest.provider_id);
            return;
        };
        if let Some(rpc_method) = incoming.method {
            // A notification from the adapter (no id) or an unknown call.
            if incoming.id.is_none() {
                let event = match rpc_method.as_str() {
                    method::AUTH_CHANGED => Some(AdapterEvent::AuthChanged),
                    method::CATALOG_CHANGED => Some(AdapterEvent::CatalogChanged),
                    _ => None,
                };
                if let Some(event) = event {
                    let _ = self.events_tx.send(event);
                }
                return;
            }
            // The adapter should never call us; answer "unknown method" would need a
            // stdout write from the reader, so we just log and drop it.
            log::debug!("external {}: unexpected call {rpc_method} from adapter", self.manifest.provider_id);
            return;
        }
        // A response: the id travels as a number.
        let Some(id_value) = incoming.id else { return };
        let id = id_value.as_u64().or_else(|| id_value.as_str()?.parse().ok());
        let Some(id) = id else { return };
        let sender = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&id);
        let Some(sender) = sender else { return };
        if let Some(error) = incoming.error {
            let _ = sender.send(Err(error.into()));
        } else if let Some(result) = incoming.result {
            let _ = sender.send(Ok(result));
        } else {
            let _ = sender.send(Err(RpcError::new(-32603, "empty response")));
        }
    }
}

impl Drop for AdapterConnection {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A call started with [`AdapterConnection::start_call`]: wait with
/// [`AdapterConnection::wait_call`], cancel with [`AdapterConnection::cancel`].
pub struct StartedCall {
    /// The JSON-RPC id, for `$/cancelRequest`.
    pub id: u64,
    rx: Option<mpsc::Receiver<Result<Value, RpcError>>>,
}

/// Minimal `PATH` for adapters: nothing of the user.
fn minimal_path() -> String {
    "/usr/bin:/bin:/usr/sbin:/sbin".to_string()
}

/// Turns a typed adapter error into the host error the provider layer maps.
fn map_rpc_error(error: RpcError) -> ExternalError {
    match error.code {
        1007 => ExternalError::Cancelled,
        -32603 if error.message == "adapter closed" => {
            ExternalError::Unavailable("el adaptador se cerró".into())
        }
        _ => ExternalError::Adapter(error),
    }
}

fn spawn_stdout_reader(connection: Arc<AdapterConnection>, stdout: std::process::ChildStdout) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            // `read_line` without a byte cap: the length is checked after, and a line over
            // 8 MiB fails the connection instead of growing forever (the adapter is local,
            // so one giant line costs one allocation before it is dropped).
            match reader.read_line(&mut line) {
                Ok(0) => {
                    connection.on_stdout_eof();
                    break;
                }
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if !trimmed.is_empty() {
                        // Copies the line before handling it so a huge line is freed right away.
                        let owned = trimmed.to_string();
                        if owned.len() > MAX_MESSAGE_BYTES {
                            log::debug!("external: adapter exceeded 8 MiB in one message");
                            connection.on_stdout_eof();
                            break;
                        }
                        connection.on_line(&owned);
                    }
                    if connection.is_dead() {
                        break;
                    }
                }
                Err(_) => {
                    connection.on_stdout_eof();
                    break;
                }
            }
        }
    });
}

fn spawn_stderr_drain(connection: Arc<AdapterConnection>, stderr: Option<std::process::ChildStderr>) {
    let Some(stderr) = stderr else { return };
    let ring = Arc::clone(&connection.stderr_ring);
    std::thread::spawn(move || {
        use std::io::Read;
        let mut reader = BufReader::new(stderr);
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let mut ring = ring.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    ring.extend(chunk[..read].iter().copied());
                    while ring.len() > STDERR_RING_BYTES {
                        ring.pop_front();
                    }
                }
            }
        }
    });
}

/// The process id of a live connection, for orphan tests.
pub fn connection_pid(connection: &AdapterConnection) -> Option<u32> {
    connection.child.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_ref().map(|child| child.id())
}
