//! Author-side conformance checker for third-party adapters.
//!
//! `run_check` validates a folder exactly like the host would use it: strict manifest,
//! same clean environment, same limits and timeouts. It does NOT ask for consent: it is
//! a tool for authors, and it says so out loud. It never approves anything either.
//!
//! For every capability the manifest declares it calls the matching methods with
//! sensible example arguments and validates shapes, limits, native ids, typed errors,
//! answer times, clean stdout, cancellation and clean shutdown.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::error::ExternalError;
use crate::limits::{MAX_CARDS_PER_SHELF, MAX_MESSAGE_BYTES, MAX_SHELVES, MAX_TRACKS, MAX_URL_BYTES, method, timeout_for};
use crate::manifest::{AdapterManifest, KNOWN_CAPABILITIES, resolve_entry, sha256_of};
use crate::process::AdapterConnection;

/// How to read each finding: `Ok` is fine, `Aviso` deserves a look, `Fallo` breaks the check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    Aviso,
    Fallo,
}

impl CheckStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Aviso => "AVISO",
            Self::Fallo => "FALLO",
        }
    }

    fn json(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Aviso => "aviso",
            Self::Fallo => "fallo",
        }
    }
}

/// One verified point: what was checked, how it went and the offending JSON, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckFinding {
    pub status: CheckStatus,
    pub check: String,
    pub detail: String,
    /// The offending answer, trimmed and with urls redacted. `None` when it passed.
    pub offender: Option<String>,
}

impl CheckFinding {
    fn ok(check: &str, detail: impl Into<String>) -> Self {
        Self { status: CheckStatus::Ok, check: check.into(), detail: detail.into(), offender: None }
    }

    fn aviso(check: &str, detail: impl Into<String>) -> Self {
        Self { status: CheckStatus::Aviso, check: check.into(), detail: detail.into(), offender: None }
    }

    fn fallo(check: &str, detail: impl Into<String>, offender: Option<Value>) -> Self {
        Self {
            status: CheckStatus::Fallo,
            check: check.into(),
            detail: detail.into(),
            offender: offender.map(|value| shorten(&redact(&value).to_string(), 500)),
        }
    }
}

/// The whole result of checking one adapter folder.
#[derive(Clone, Debug)]
pub struct CheckReport {
    pub provider_id: String,
    pub dir: PathBuf,
    pub findings: Vec<CheckFinding>,
}

impl CheckReport {
    fn new(provider_id: String, dir: &Path) -> Self {
        Self { provider_id, dir: dir.to_path_buf(), findings: Vec::new() }
    }

    /// How many findings failed.
    pub fn failures(&self) -> usize {
        self.findings.iter().filter(|finding| finding.status == CheckStatus::Fallo).count()
    }

    /// Whether the adapter passes (`true` when no finding failed).
    pub fn passes(&self) -> bool {
        self.failures() == 0
    }

    fn counts(&self) -> (usize, usize, usize) {
        let mut counts = (0, 0, 0);
        for finding in &self.findings {
            match finding.status {
                CheckStatus::Ok => counts.0 += 1,
                CheckStatus::Aviso => counts.1 += 1,
                CheckStatus::Fallo => counts.2 += 1,
            }
        }
        counts
    }

    /// The report as human Spanish text, one line per check plus a summary.
    pub fn human(&self) -> String {
        let (ok, avisos, fallos) = self.counts();
        let mut out = format!(
            "Verificación del adaptador «{}» ({})\n\
            Aviso: esta herramienta EJECUTA el adaptador como lo haría Atic Play (mismo entorno \
            limpio y mismos límites), sin pedir consentimiento porque es para su autor. Úsala \
            con una cuenta de prueba: un adaptador puede cambiar tus datos.\n",
            self.provider_id,
            self.dir.to_string_lossy()
        );
        for finding in &self.findings {
            out.push_str(&format!("[{}] {}: {}", finding.status.label(), finding.check, finding.detail));
            if let Some(offender) = &finding.offender {
                out.push_str(&format!(" (respuesta: {offender})"));
            }
            out.push('\n');
        }
        out.push_str(&format!("Resumen: {ok} OK · {avisos} avisos · {fallos} fallos\n"));
        out
    }

    /// The report as JSON (for CI): statuses are `ok`, `aviso` and `fallo`.
    pub fn to_json(&self) -> Value {
        let (ok, avisos, fallos) = self.counts();
        json!({
            "adapter": self.provider_id,
            "dir": self.dir.to_string_lossy(),
            "summary": { "ok": ok, "avisos": avisos, "fallos": fallos },
            "findings": self.findings.iter().map(|finding| {
                let mut item = json!({
                    "status": finding.status.json(),
                    "check": finding.check,
                    "detail": finding.detail,
                });
                if let Some(offender) = &finding.offender {
                    item["offender"] = Value::String(offender.clone());
                }
                item
            }).collect::<Vec<_>>(),
        })
    }
}

/// What to verify. `quick` skips the slow probes (Range download, cancellation wait).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckOptions {
    pub quick: bool,
}

impl CheckOptions {
    pub fn new(quick: bool) -> Self {
        Self { quick }
    }
}

/// Verifies `adapter_dir` like the host would use it. Never hangs forever: every wait
/// uses the protocol timeouts, and the shutdown probe is bounded to ~2 s.
pub fn run_check(adapter_dir: &Path, options: CheckOptions) -> CheckReport {
    let folder = adapter_dir.file_name().and_then(|name| name.to_str()).unwrap_or("?").to_string();
    let mut report = CheckReport::new(folder, adapter_dir);

    // --- the manifest, strictly like the host.
    let manifest = match AdapterManifest::load(adapter_dir) {
        Err(detail) => {
            report.findings.push(CheckFinding::fallo("manifiesto", detail, None));
            return report;
        }
        Ok(manifest) => manifest,
    };
    report.provider_id = manifest.provider_id.clone();
    report.findings.push(CheckFinding::ok("manifiesto", format!(
        "«{}» {} habla {} con {}",
        manifest.provider_id,
        manifest.version,
        manifest.api_version,
        manifest.capabilities.join(", ")
    )));
    if manifest.provider_id
        != adapter_dir.file_name().and_then(|name| name.to_str()).unwrap_or_default()
    {
        report.findings.push(CheckFinding::fallo(
            "manifiesto",
            "el providerId no coincide con su carpeta",
            None,
        ));
        return report;
    }
    let executable = match resolve_entry(adapter_dir, &manifest.command) {
        Err(detail) => {
            report.findings.push(CheckFinding::fallo("manifiesto", detail, None));
            return report;
        }
        Ok(path) => path,
    };
    match sha256_of(&executable) {
        Err(detail) => {
            report.findings.push(CheckFinding::fallo("manifiesto", detail, None));
            return report;
        }
        Ok(current) if !current.eq_ignore_ascii_case(&manifest.sha256) => {
            report.findings.push(CheckFinding::fallo(
                "manifiesto",
                "el sha256 declarado no coincide con el ejecutable real; calcúlalo de nuevo",
                None,
            ));
            return report;
        }
        Ok(_) => report.findings.push(CheckFinding::ok(
            "manifiesto",
            "el ejecutable existe dentro de su carpeta y el sha256 coincide",
        )),
    }

    // --- raw stdout probe: only protocol may travel there.
    let noise = raw_stdout_probe(&manifest, adapter_dir);
    let noise_failed = noise.status == CheckStatus::Fallo;
    report.findings.push(noise);
    if noise_failed {
        report.findings.push(CheckFinding::fallo(
            "apagado",
            "sin un saludo válido no se puede seguir",
            None,
        ));
        return report;
    }

    // --- the real session, with the same environment and limits as the host.
    let data_dir = adapter_dir.join(".check-data");
    let _ = std::fs::remove_dir_all(&data_dir);
    let connection = match AdapterConnection::spawn(&manifest, adapter_dir, &data_dir) {
        Err(error) => {
            report.findings.push(CheckFinding::fallo(
                "saludo (initialize)",
                format!("no arranca como lo haría el host: {error}"),
                None,
            ));
            let _ = std::fs::remove_dir_all(&data_dir);
            return report;
        }
        Ok(connection) => connection,
    };
    report.findings.push(CheckFinding::ok(
        "saludo (initialize)",
        format!("responde en el plazo de 5 s como «{}»", connection.hello().provider_id),
    ));
    check_hello(&mut report, &manifest, &connection.hello());
    if connection.notify(method::INITIALIZED, json!({})).is_err() || connection.is_dead() {
        report.findings.push(CheckFinding::fallo("initialized", "se cayó tras el saludo", None));
        finish(&connection, &data_dir);
        return report;
    }
    report.findings.push(CheckFinding::ok("initialized", "sigue vivo tras la notificación"));
    report.findings.push(CheckFinding::ok(
        "entorno",
        "arranca sin heredar el entorno del padre (PATH mínimo, ATIC_PROVIDER=1 y su propio ATIC_DATA_DIR)",
    ));
    probe_test_env(&mut report, &connection);

    // --- one sample of each kind, taken from a real search.
    let mut samples = Samples::default();
    if manifest.capabilities.iter().any(|capability| capability == "catalog") {
        check_catalog(&mut report, &connection, &mut samples);
    }
    if manifest.capabilities.iter().any(|capability| capability == "stream") {
        check_stream(&mut report, &connection, &samples, options.quick);
    }
    if manifest.capabilities.iter().any(|capability| capability == "lyrics") {
        check_lyrics(&mut report, &connection, &samples);
    }
    if manifest.capabilities.iter().any(|capability| capability == "library") {
        check_library(&mut report, &connection);
    }
    if manifest.capabilities.iter().any(|capability| capability == "history") {
        probe_track_call(&mut report, &connection, "historial", method::HISTORY, json!({}));
    }
    if manifest.capabilities.iter().any(|capability| capability == "write") {
        check_write(&mut report, &connection, &samples);
    }
    check_account(&mut report, &connection);
    check_auth_status(&mut report, &connection);
    check_error_codes(&mut report, &connection);
    if options.quick {
        report.findings.push(CheckFinding::aviso(
            "cancelación",
            "omitida en modo rápido; corre sin --quick para probarla",
        ));
    } else {
        check_cancel(&mut report, &connection);
    }
    check_shutdown(&mut report, &connection);
    let _ = std::fs::remove_dir_all(&data_dir);
    report
}

fn finish(connection: &AdapterConnection, data_dir: &Path) {
    connection.shutdown();
    let _ = std::fs::remove_dir_all(data_dir);
}

// ------------------------------------------------------------ hello

fn check_hello(report: &mut CheckReport, manifest: &AdapterManifest, hello: &crate::proto::Hello) {
    if hello.provider_id != manifest.provider_id {
        report.findings.push(CheckFinding::fallo(
            "saludo (initialize)",
            "dice ser otro proveedor",
            None,
        ));
    }
    if hello.name.trim().is_empty() {
        report.findings.push(CheckFinding::fallo(
            "saludo (initialize)",
            "el nombre viene vacío",
            None,
        ));
    }
    for capability in &hello.capabilities {
        if !KNOWN_CAPABILITIES.contains(&capability.as_str()) {
            report.findings.push(CheckFinding::aviso(
                "saludo (initialize)",
                format!("declara una capability desconocida («{capability}»); el host la ignora"),
            ));
        }
    }
    for host in &hello.permissions_in_use.network_hosts {
        if !valid_host(host) {
            report.findings.push(CheckFinding::fallo(
                "saludo (initialize)",
                format!("permissionsInUse trae un host no válido («{host}»)"),
                None,
            ));
        }
    }
}

/// Same hostname rules as the manifest: informational, never a scheme or a path.
fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.contains(['/', ':', '?', '#', '@', ' ', '\n'])
        && !host.contains("..")
        && host.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

// ------------------------------------------------------------ raw stdout probe

/// Spawns the adapter with the host environment, sends `initialize` and reads the
/// first lines straight from stdout: anything that is not JSON-RPC is noise, and noise
/// breaks the host framing. Stderr noise is fine (it is the log channel).
fn raw_stdout_probe(manifest: &AdapterManifest, dir: &Path) -> CheckFinding {
    const CHECK: &str = "protocolo (stdout)";
    let executable = match resolve_entry(dir, &manifest.command) {
        Err(detail) => return CheckFinding::fallo(CHECK, detail, None),
        Ok(path) => path,
    };
    let mut command = Command::new(&executable);
    command.current_dir(dir);
    command.args(&manifest.args);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    command.env_clear();
    command.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    command.env("LANG", "es_CL.UTF-8");
    command.env("ATIC_PROVIDER", "1");
    command.env("NO_COLOR", "1");
    command.env("ATIC_DATA_DIR", dir.join(".check-data-probe"));
    let mut child = match command.spawn() {
        Err(error) => return CheckFinding::fallo(CHECK, format!("no se pudo lanzar ({error})"), None),
        Ok(child) => child,
    };
    let(stdin, stdout) = (child.stdin.take(), child.stdout.take());
    let (mut stdin, stdout) = match (stdin, stdout) {
        (Some(stdin), Some(stdout)) => (stdin, stdout),
        _ => {
            kill_and_reap(&mut child);
            return CheckFinding::fallo(CHECK, "el adaptador no habla por stdio", None);
        }
    };
    // Asks `initialize` with id 1, exactly like the host.
    let request = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "host": { "apiVersion": crate::limits::API_VERSION, "maxMessageBytes": MAX_MESSAGE_BYTES, "locale": "es-CL" } },
    });
    let mut line = serde_json::to_string(&request).unwrap_or_default();
    line.push('\n');
    if stdin.write_all(line.as_bytes()).is_err() || stdin.flush().is_err() {
        kill_and_reap(&mut child);
        return CheckFinding::fallo(CHECK, "no acepta pedidos por stdin", None);
    }
    // Reads BEFORE closing stdin: some adapters exit on EOF and could win the race
    // against their own answer if stdin closed first.
    let reader = BufReader::new(stdout);
    let lines = read_lines(reader, 3, Duration::from_secs(5), Duration::from_millis(500));
    drop(stdin);
    kill_and_reap(&mut child);
    if lines.is_empty() {
        return CheckFinding::fallo(CHECK, "se cerró sin responder al initialize (¿ruido antes del JSON?)", None);
    }
    let first: Value = match serde_json::from_str(&lines[0]) {
        Err(_) => {
            return CheckFinding::fallo(
                CHECK,
                "su primera línea no es JSON-RPC; el ruido va a stderr, nunca a stdout",
                Some(Value::String(shorten(&lines[0], 300))),
            );
        }
        Ok(value) => value,
    };
    if first.get("id").is_none() || (first.get("result").is_none() && first.get("error").is_none()) {
        return CheckFinding::fallo(
            CHECK,
            "responde algo que no es una respuesta JSON-RPC (id + result/error)",
            Some(first),
        );
    }
    for extra in lines.iter().skip(1) {
        if extra.trim().is_empty() {
            continue;
        }
        if serde_json::from_str::<Value>(extra).is_err() {
            return CheckFinding::fallo(
                CHECK,
                "imprime ruido a stdout entre el protocolo; mándalo a stderr",
                Some(Value::String(shorten(extra, 300))),
            );
        }
    }
    CheckFinding::ok(CHECK, "solo viaja JSON-RPC por stdout")
}

/// Reads up to `max` lines: the first gets `first_budget`, the rest share a short
/// grace period to catch trailing noise. Lines stream over a channel, so an adapter
/// that answers once and waits does not force the whole budget. The reader runs on a
/// thread so a silent adapter cannot hang the check.
fn read_lines(
    reader: BufReader<ChildStdout>,
    max: usize,
    first_budget: Duration,
    extra_budget: Duration,
) -> Vec<String> {
    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    std::thread::spawn(move || {
        let mut reader = reader;
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let oversized = line.len() > MAX_MESSAGE_BYTES;
                    if tx.send(Some(line.trim_end_matches(['\r', '\n']).to_string())).is_err() {
                        break;
                    }
                    if oversized {
                        break;
                    }
                }
            }
        }
        let _ = tx.send(None);
    });
    let mut lines = Vec::new();
    let mut budget = first_budget;
    while let Ok(Some(line)) = rx.recv_timeout(budget) {
        lines.push(line);
        if lines.len() >= max {
            break;
        }
        budget = extra_budget;
    }
    lines
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

// ------------------------------------------------------------ calls

#[derive(Default)]
struct Samples {
    track: Option<String>,
    album: Option<String>,
    artist: Option<String>,
    playlist: Option<String>,
}

/// Calls and measures; maps transport failures to findings on the spot.
fn timed_call(connection: &AdapterConnection, rpc_method: &str, params: Value) -> Result<(Value, Duration), CheckFinding> {
    let check = rpc_method.to_string();
    let start = Instant::now();
    let answer = connection.call_raw(rpc_method, params);
    let elapsed = start.elapsed();
    let limit = timeout_for(rpc_method);
    match answer {
        Ok(value) if elapsed <= limit => Ok((value, elapsed)),
        Ok(value) => Err(CheckFinding::fallo(
            &check,
            format!("respondió en {} ms y el plazo es de {} s", elapsed.as_millis(), limit.as_secs()),
            Some(value),
        )),
        Err(ExternalError::Adapter(error)) if known_code(error.code) => Err(CheckFinding::aviso(
            &check,
            format!("responde el error tipado {} (coherente cuando no tiene ese dato)", error.code),
        )),
        Err(ExternalError::Network(_)) => Err(CheckFinding::fallo(
            &check,
            format!("superó el plazo de {} s", limit.as_secs()),
            None,
        )),
        Err(error) => Err(CheckFinding::fallo(&check, format!("falló la llamada: {error}"), None)),
    }
}

/// Whether `code` is a protocol error the host understands.
fn known_code(code: i64) -> bool {
    matches!(code, -32700 | -32600 | -32601 | -32602 | -32603) || (1001..=1008).contains(&code)
}

/// A typed error answer (`{"code": …}`) is coherent when the host knows the code.
fn check_typed(value: &Value, check: &str, report: &mut CheckReport, what_ok: &str) {
    let code = value.get("error").and_then(|error| error.get("code")).and_then(Value::as_i64);
    match code {
        Some(code) if known_code(code) => report.findings.push(CheckFinding::ok(
            check,
            format!("{what_ok} (error tipado {code}, coherente)"),
        )),
        Some(code) => report.findings.push(CheckFinding::fallo(
            check,
            format!("usa un código de error desconocido ({code}); usa 1001–1008"),
            Some(value.clone()),
        )),
        None => report.findings.push(CheckFinding::fallo(
            check,
            "responde algo que no es ni el tipo esperado ni un error tipado",
            Some(value.clone()),
        )),
    }
}

fn ms(elapsed: Duration) -> String {
    format!("{} ms", elapsed.as_millis())
}

// ------------------------------------------------------------ catalog

fn check_catalog(report: &mut CheckReport, connection: &AdapterConnection, samples: &mut Samples) {
    // Search first: its answers seed every other probe.
    match timed_call(connection, method::SEARCH, json!({ "query": "test", "limit": 25 })) {
        Err(finding) => {
            push_call(report, finding);
        }
        Ok((value, elapsed)) => validate_search(report, &value, samples, elapsed),
    }
    match timed_call(connection, method::SUGGESTIONS, json!({ "query": "test" })) {
        Err(finding) => push_call(report, finding),
        Ok((value, elapsed)) => validate_suggestions(report, &value, elapsed),
    }
    match timed_call(connection, method::HOME, json!({})) {
        Err(finding) => push_call(report, finding),
        Ok((value, elapsed)) => validate_home(report, &value, elapsed),
    }
    // Detail probes with real ids when the search gave any, else with a bogus id to
    // at least verify the typed NOT_FOUND path.
    let album_id = samples.album.clone().unwrap_or_else(|| "__atic_check_missing__".into());
    match timed_call(connection, method::ALBUM, json!({ "albumId": album_id })) {
        Err(finding) => push_call(report, finding),
        Ok((value, elapsed)) => validate_album(report, &value, elapsed, samples.album.is_some()),
    }
    let artist_id = samples.artist.clone().unwrap_or_else(|| "__atic_check_missing__".into());
    match timed_call(connection, method::ARTIST, json!({ "artistId": artist_id })) {
        Err(finding) => push_call(report, finding),
        Ok((value, elapsed)) => validate_artist(report, &value, elapsed, samples.artist.is_some()),
    }
    let playlist_id = samples.playlist.clone().unwrap_or_else(|| "__atic_check_missing__".into());
    match timed_call(connection, method::PLAYLIST, json!({ "playlistId": playlist_id })) {
        Err(finding) => push_call(report, finding),
        Ok((value, elapsed)) => {
            if samples.playlist.is_some() {
                validate_track_array(report, method::PLAYLIST, &value, "la lista", Some(elapsed));
            } else {
                check_bogus_detail(report, method::PLAYLIST, &value, track_list_shape_ok(&value));
            }
        }
    }
    let track_id = samples.track.clone().unwrap_or_else(|| "__atic_check_missing__".into());
    match timed_call(connection, method::UP_NEXT, json!({ "trackId": track_id })) {
        Err(finding) => push_call(report, finding),
        Ok((value, elapsed)) => {
            if samples.track.is_some() {
                validate_track_array(report, method::UP_NEXT, &value, "a continuación", Some(elapsed));
            } else {
                check_bogus_detail(report, method::UP_NEXT, &value, track_list_shape_ok(&value));
            }
        }
    }
    match timed_call(connection, method::LOOKUP_ISRC, json!({ "isrc": "ZZZZZZZZZZZZ" })) {
        Err(finding) => push_call(report, finding),
        Ok((value, elapsed)) => {
            let track = value.get("track").cloned().unwrap_or(Value::Null);
            if track.is_null() {
                report.findings.push(CheckFinding::ok(
                    method::LOOKUP_ISRC,
                    format!("responde null sin tenerla, en {}", ms(elapsed)),
                ));
            } else if track.is_object() {
                validate_track(report, method::LOOKUP_ISRC, &track, elapsed);
            } else {
                report.findings.push(CheckFinding::fallo(
                    method::LOOKUP_ISRC,
                    "«track» debe ser un objeto o null",
                    Some(value),
                ));
            }
        }
    }
}

/// A transport-level failure of a call: avisos stay, fallos fail.
fn push_call(report: &mut CheckReport, finding: CheckFinding) {
    report.findings.push(finding);
}

fn validate_search(report: &mut CheckReport, value: &Value, samples: &mut Samples, elapsed: Duration) {
    const CHECK: &str = method::SEARCH;
    let object = match value.as_object() {
        None => {
            report.findings.push(CheckFinding::fallo(CHECK, "debe responder un objeto", Some(value.clone())));
            return;
        }
        Some(object) => object,
    };
    let mut total = 0;
    for key in ["songs", "albums", "artists", "playlists"] {
        match object.get(key) {
            None => report.findings.push(CheckFinding::aviso(
                CHECK,
                format!("falta «{key}»; responde listas vacías en vez de omitirlas"),
            )),
            Some(list) if !list.is_array() => {
                report.findings.push(CheckFinding::fallo(
                    CHECK,
                    format!("«{key}» debe ser una lista"),
                    Some(value.clone()),
                ));
                return;
            }
            Some(list) => {
                let list = list.as_array().cloned().unwrap_or_default();
                total += list.len();
                for item in &list {
                    if !valid_card(key, item) {
                        report.findings.push(CheckFinding::fallo(
                            CHECK,
                            format!("un elemento de «{key}» no tiene la forma {{id+title}} esperada"),
                            Some(item.clone()),
                        ));
                        return;
                    }
                    if let Some(id) = item.get(id_key(key)).and_then(Value::as_str)
                        && !is_native_id(id)
                    {
                        report.findings.push(CheckFinding::fallo(
                            CHECK,
                            "los ids nativos no llevan «:» ni saltos de línea",
                            Some(item.clone()),
                        ));
                        return;
                    }
                }
            }
        }
    }
    if total > MAX_TRACKS {
        report.findings.push(CheckFinding::fallo(
            CHECK,
            format!("responde {total} elementos y el límite es {}", MAX_TRACKS),
            None,
        ));
        return;
    }
    // Seeds the rest of the probes with real ids.
    let first = |key: &str, id_key: &str| {
        object
            .get(key)
            .and_then(|list| list.as_array())
            .and_then(|list| list.first())
            .and_then(|item| item.get(id_key))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    samples.track = first("songs", "id");
    samples.album = first("albums", "id");
    samples.artist = first("artists", "id");
    samples.playlist = first("playlists", "id");
    report.findings.push(CheckFinding::ok(
        CHECK,
        format!("responde {total} resultados válidos en {}", ms(elapsed)),
    ));
}

fn id_key(list: &str) -> &'static str {
    if list == "artists" { "name" } else { "id" }
}

/// Whether `item` looks like a card of `list` (only the mandatory fields are checked).
fn valid_card(list: &str, item: &Value) -> bool {
    let id_field = if list == "artists" { "name" } else { "id" };
    let title_field = if list == "songs" || list == "albums" { "title" } else { id_field };
    let id = item.get(id_field).and_then(Value::as_str).unwrap_or_default();
    let title = item.get(title_field).and_then(Value::as_str).unwrap_or_default();
    !id.trim().is_empty() && !title.trim().is_empty()
}

/// Native ids: short, no colon (the Hub composes `proveedor:id`), no line breaks.
fn is_native_id(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= 256 && !id.contains([':', '\n', '\r', '\0'])
}

fn validate_suggestions(report: &mut CheckReport, value: &Value, elapsed: Duration) {
    const CHECK: &str = method::SUGGESTIONS;
    let list = value.get("suggestions").cloned().unwrap_or_else(|| value.clone());
    let list = match list.as_array() {
        None => {
            report.findings.push(CheckFinding::fallo(CHECK, "debe responder una lista", Some(value.clone())));
            return;
        }
        Some(list) => list,
    };
    if list.len() > crate::limits::MAX_SUGGESTIONS {
        report.findings.push(CheckFinding::fallo(
            CHECK,
            format!("responde {} sugerencias y el límite es {}", list.len(), crate::limits::MAX_SUGGESTIONS),
            None,
        ));
        return;
    }
    if list.iter().any(|item| !item.is_string() || item.as_str().unwrap_or_default().trim().is_empty()) {
        report.findings.push(CheckFinding::fallo(CHECK, "toda sugerencia es texto no vacío", Some(value.clone())));
        return;
    }
    report.findings.push(CheckFinding::ok(CHECK, format!("responde {} sugerencias en {}", list.len(), ms(elapsed))));
}

fn validate_home(report: &mut CheckReport, value: &Value, elapsed: Duration) {
    const CHECK: &str = method::HOME;
    let shelves = value.get("shelves").cloned().unwrap_or_else(|| value.clone());
    let shelves = match shelves.as_array() {
        None => {
            report.findings.push(CheckFinding::fallo(CHECK, "debe responder estantes", Some(value.clone())));
            return;
        }
        Some(shelves) => shelves,
    };
    if shelves.len() > MAX_SHELVES {
        report.findings.push(CheckFinding::fallo(
            CHECK,
            format!("responde {} estantes y el límite es {MAX_SHELVES}", shelves.len()),
            None,
        ));
        return;
    }
    for shelf in shelves {
        let title = shelf.get("title").and_then(Value::as_str).unwrap_or_default();
        if title.trim().is_empty() {
            report.findings.push(CheckFinding::fallo(CHECK, "todo estante lleva título", Some(shelf.clone())));
            return;
        }
        let cards = match shelf.get("cards").and_then(Value::as_array) {
            None => {
                report.findings.push(CheckFinding::fallo(CHECK, "todo estante lleva «cards»", Some(shelf.clone())));
                return;
            }
            Some(cards) => cards,
        };
        if cards.len() > MAX_CARDS_PER_SHELF {
            report.findings.push(CheckFinding::fallo(
                CHECK,
                format!("un estante trae {} tarjetas y el límite es {MAX_CARDS_PER_SHELF}", cards.len()),
                None,
            ));
            return;
        }
        for card in cards {
            if !valid_home_card(card) {
                report.findings.push(CheckFinding::fallo(
                    CHECK,
                    "una tarjeta no tiene la forma {kind, id, title}",
                    Some(card.clone()),
                ));
                return;
            }
        }
    }
    report.findings.push(CheckFinding::ok(CHECK, format!("responde {} estantes válidos en {}", shelves.len(), ms(elapsed))));
}

fn valid_home_card(card: &Value) -> bool {
    let kind = card.get("kind").and_then(Value::as_str).unwrap_or_default();
    if !["song", "album", "artist", "playlist"].contains(&kind) {
        return false;
    }
    let id = card.get("id").and_then(Value::as_str).unwrap_or_default();
    let title = card.get("title").and_then(Value::as_str).unwrap_or(kind);
    !id.trim().is_empty() && !title.trim().is_empty() && is_native_id(id)
}

fn validate_album(report: &mut CheckReport, value: &Value, elapsed: Duration, had_id: bool) {
    const CHECK: &str = method::ALBUM;
    if value.get("album").is_none() && value.get("error").is_some() {
        check_typed(value, CHECK, report, "sin ese álbum responde un error tipado");
        return;
    }
    if !had_id {
        check_bogus_detail(report, CHECK, value, album_shape_ok(value));
        return;
    }
    let album = match value.get("album") {
        Some(album) if album.is_object() => album,
        _ => {
            report.findings.push(CheckFinding::fallo(CHECK, "debe responder {album, tracks}", Some(value.clone())));
            return;
        }
    };
    if album.get("id").and_then(Value::as_str).unwrap_or_default().trim().is_empty()
        || album.get("title").and_then(Value::as_str).unwrap_or_default().trim().is_empty()
    {
        report.findings.push(CheckFinding::fallo(CHECK, "el álbum lleva id y título", Some(value.clone())));
        return;
    }
    validate_track_array(report, "pistas del álbum", &value.get("tracks").cloned().unwrap_or(Value::Null), "el álbum", Some(elapsed));
}

fn validate_artist(report: &mut CheckReport, value: &Value, elapsed: Duration, had_id: bool) {
    const CHECK: &str = method::ARTIST;
    if value.get("artist").is_none() && value.get("error").is_some() {
        check_typed(value, CHECK, report, "sin ese artista responde un error tipado");
        return;
    }
    if !had_id {
        check_bogus_detail(report, CHECK, value, artist_shape_ok(value));
        return;
    }
    let artist = match value.get("artist") {
        Some(artist) if artist.is_object() => artist,
        _ => {
            report.findings.push(CheckFinding::fallo(CHECK, "debe responder {artist, topSongs, albums}", Some(value.clone())));
            return;
        }
    };
    if artist.get("id").and_then(Value::as_str).unwrap_or_default().trim().is_empty()
        || artist.get("name").and_then(Value::as_str).unwrap_or_default().trim().is_empty()
    {
        report.findings.push(CheckFinding::fallo(CHECK, "el artista lleva id y nombre", Some(value.clone())));
        return;
    }
    report.findings.push(CheckFinding::ok(CHECK, format!("responde el artista en {}", ms(elapsed))));
}

/// Validates a track-list answer: the bare array or `{tracks: [...]}`.
fn validate_track_array(
    report: &mut CheckReport,
    check: &str,
    value: &Value,
    what: &str,
    elapsed: Option<Duration>,
) {
    let list = value.get("tracks").cloned().unwrap_or_else(|| value.clone());
    let list = match list.as_array() {
        None => {
            report.findings.push(CheckFinding::fallo(
                check,
                format!("{what} debe responder una lista de pistas"),
                Some(value.clone()),
            ));
            return;
        }
        Some(list) => list,
    };
    if list.len() > MAX_TRACKS {
        report.findings.push(CheckFinding::fallo(
            check,
            format!("responde {} pistas y el límite es {MAX_TRACKS}", list.len()),
            None,
        ));
        return;
    }
    for track in list {
        if !valid_track_shape(track) {
            report.findings.push(CheckFinding::fallo(
                check,
                "una pista no tiene id ni título",
                Some(track.clone()),
            ));
            return;
        }
    }
    let when = elapsed.map(|elapsed| format!(" en {}", ms(elapsed))).unwrap_or_default();
    report.findings.push(CheckFinding::ok(check, format!("responde {} pistas de {what}{when}", list.len())));
}

/// Calls a track-list method and validates the answer.
fn probe_track_call(
    report: &mut CheckReport,
    connection: &AdapterConnection,
    check: &str,
    rpc_method: &str,
    params: Value,
) {
    match timed_call(connection, rpc_method, params) {
        Err(finding) => push_call(report, finding),
        Ok((value, elapsed)) => validate_track_array(report, check, &value, check, Some(elapsed)),
    }
}

/// Whether `item` looks like a track (only the mandatory fields are checked).
fn valid_track_shape(track: &Value) -> bool {
    let id = track.get("id").and_then(Value::as_str).unwrap_or_default();
    let title = track.get("title").and_then(Value::as_str).unwrap_or_default();
    !id.trim().is_empty() && !title.trim().is_empty() && is_native_id(id)
}

/// Whether `value` looks like a track-list answer (the bare array or `{tracks: [...]}`).
fn track_list_shape_ok(value: &Value) -> bool {
    let list = value.get("tracks").cloned().unwrap_or_else(|| value.clone());
    match list.as_array() {
        None => false,
        Some(items) => items.len() <= MAX_TRACKS && items.iter().all(valid_track_shape),
    }
}

/// Whether `value` looks like an album detail (`{album: {id, title}, tracks: [...]}`).
fn album_shape_ok(value: &Value) -> bool {
    let album = match value.get("album") {
        Some(album) if album.is_object() => album,
        _ => return false,
    };
    if album.get("id").and_then(Value::as_str).unwrap_or_default().trim().is_empty()
        || album.get("title").and_then(Value::as_str).unwrap_or_default().trim().is_empty()
    {
        return false;
    }
    match value.get("tracks") {
        None => true,
        Some(tracks) => track_list_shape_ok(&serde_json::json!({ "tracks": tracks })),
    }
}

/// Whether `value` looks like an artist detail.
fn artist_shape_ok(value: &Value) -> bool {
    let artist = match value.get("artist") {
        Some(artist) if artist.is_object() => artist,
        _ => return false,
    };
    if artist.get("id").and_then(Value::as_str).unwrap_or_default().trim().is_empty()
        || artist.get("name").and_then(Value::as_str).unwrap_or_default().trim().is_empty()
    {
        return false;
    }
    match value.get("topSongs") {
        None => true,
        Some(tracks) => track_list_shape_ok(&serde_json::json!({ "tracks": tracks })),
    }
}

/// A detail answer for a bogus id: a typed error is coherent, valid data is tolerated
/// with a warning (the adapter is lenient), anything else fails.
fn check_bogus_detail(report: &mut CheckReport, check: &str, value: &Value, valid: bool) {
    if valid {
        report.findings.push(CheckFinding::aviso(
            check,
            "responde datos para un id inexistente; considera NOT_FOUND (1002)",
        ));
    } else {
        check_typed(value, check, report, "con un id inexistente responde un error tipado");
    }
}

fn validate_track(report: &mut CheckReport, check: &str, track: &Value, elapsed: Duration) {
    if !valid_track_shape(track) {
        report.findings.push(CheckFinding::fallo(check, "la pista no tiene id ni título", Some(track.clone())));
        return;
    }
    report.findings.push(CheckFinding::ok(check, format!("responde la pista en {}", ms(elapsed))));
}

// ------------------------------------------------------------ stream

fn check_stream(report: &mut CheckReport, connection: &AdapterConnection, samples: &Samples, quick: bool) {
    const CHECK: &str = method::RESOLVE;
    let track = samples.track.clone().unwrap_or_else(|| "__atic_check_missing__".into());
    let params = json!({ "trackId": track, "quality": { "preference": "high", "maxBitrateKb": 320 } });
    let (value, elapsed) = match timed_call(connection, CHECK, params) {
        Err(finding) => {
            push_call(report, finding);
            return;
        }
        Ok(answer) => answer,
    };
    if value.get("kind").is_none() && value.get("error").is_some() {
        check_typed(&value, CHECK, report, "sin esa pista responde un error tipado");
        return;
    }
    let kind = value.get("kind").and_then(Value::as_str).unwrap_or_default();
    if kind == "http" {
        let url = value.get("url").and_then(Value::as_str).unwrap_or_default();
        if url.len() > MAX_URL_BYTES {
            report.findings.push(CheckFinding::fallo(CHECK, format!("la url supera los {MAX_URL_BYTES} bytes"), None));
            return;
        }
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("https://") || lower.starts_with("http://")) {
            report
                .findings
                .push(CheckFinding::fallo(CHECK, "la url usa un esquema no_soportado", Some(redact(&value))));
            return;
        }
        report.findings.push(CheckFinding::ok(CHECK, format!("resuelve un stream http en {}", ms(elapsed))));
        if quick {
            report.findings.push(CheckFinding::aviso(
                CHECK,
                "sondeo de Range omitido en modo rápido; corre sin --quick para probarlo",
            ));
        } else {
            probe_ranges(report, &value);
        }
    } else if kind == "file" {
        let path = value.get("path").and_then(Value::as_str).unwrap_or_default();
        if path.trim().is_empty() {
            report.findings.push(CheckFinding::fallo(CHECK, "el stream file lleva «path»", Some(value.clone())));
        } else {
            report.findings.push(CheckFinding::ok(CHECK, format!("resuelve un stream file en {}", ms(elapsed))));
        }
    } else {
        report.findings.push(CheckFinding::fallo(CHECK, "«kind» es http o file", Some(redact(&value))));
    }
}

/// Asks the resolved url for its first byte, like the player does before seeking.
fn probe_ranges(report: &mut CheckReport, source: &Value) {
    const CHECK: &str = "audio.resolve (Range)";
    let url = source.get("url").and_then(Value::as_str).unwrap_or_default().to_string();
    let headers: Vec<(String, String)> = source
        .get("headers")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|header| {
                    Some((
                        header.get("name")?.as_str()?.to_string(),
                        header.get("value")?.as_str()?.to_string(),
                    ))
                })
                .take(16)
                .collect()
        })
        .unwrap_or_default();
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .http_status_as_error(false)
            .build(),
    );
    let mut request = agent.get(&url);
    for (name, value) in &headers {
        request = request.header(name, value);
    }
    let response = request.header("Range", "bytes=0-0").call();
    match response {
        Err(_) => report.findings.push(CheckFinding::aviso(
            CHECK,
            "no se pudo hablar con la url (revisa tu red o la firma)",
        )),
        Ok(mut response) => {
            let status = response.status().as_u16();
            let accepts: Option<String> = response
                .headers()
                .get("accept-ranges")
                .and_then(|value| value.to_str().ok())
                .map(|value| value.to_string());
            let ranged = response
                .headers()
                .get("content-range")
                .and_then(|value| value.to_str().ok())
                .is_some();
            // Drain the body so the connection does not linger.
            let _ = response.body_mut().with_config().limit(64 * 1024).read_to_string();
            match status {
                206 => report.findings.push(CheckFinding::ok(CHECK, "la url acepta rangos (206)")),
                200 if accepts.is_some_and(|value| value.eq_ignore_ascii_case("bytes")) => report
                    .findings
                    .push(CheckFinding::ok(CHECK, "la url anuncia rangos (Accept-Ranges: bytes)")),
                401 | 403 => report.findings.push(CheckFinding::aviso(
                    CHECK,
                    "la url pide iniciar sesión; el adaptador debería firmarla",
                )),
                _ if ranged => report.findings.push(CheckFinding::ok(CHECK, "la url acepta rangos")),
                _ => report.findings.push(CheckFinding::aviso(
                    CHECK,
                    format!("la url no permite saltar (HTTP {status}); el host la rechaza"),
                )),
            }
        }
    }
}

// ------------------------------------------------------------ the rest

fn check_lyrics(report: &mut CheckReport, connection: &AdapterConnection, samples: &Samples) {
    const CHECK: &str = method::LYRICS;
    let track = samples.track.clone().unwrap_or_else(|| "__atic_check_missing__".to_string());
    match timed_call(connection, CHECK, json!({ "trackId": track })) {
        Err(finding) => push_call(report, finding),
        Ok((value, elapsed)) => {
            let lrc = value.get("lrc").and_then(Value::as_str).unwrap_or_default();
            if !lrc.trim().is_empty() {
                report.findings.push(CheckFinding::ok(CHECK, format!("responde la letra en {}", ms(elapsed))));
            } else if value.get("error").is_some() {
                check_typed(&value, CHECK, report, "sin letra responde un error tipado");
            } else {
                report.findings.push(CheckFinding::fallo(CHECK, "responde {lrc} o un error tipado", Some(value)));
            }
        }
    }
}

fn check_library(report: &mut CheckReport, connection: &AdapterConnection) {
    match timed_call(connection, method::LIKED, json!({})) {
        Err(finding) => push_call(report, finding),
        Ok((value, elapsed)) => validate_track_array(report, method::LIKED, &value, "me gusta", Some(elapsed)),
    }
    for (rpc_method, key) in [
        (method::LIB_PLAYLISTS, "listas"),
        (method::LIB_ALBUMS, "álbumes"),
        (method::LIB_ARTISTS, "artistas"),
    ] {
        match timed_call(connection, rpc_method, json!({})) {
            Err(finding) => push_call(report, finding),
            Ok((value, elapsed)) => {
                let list = value.get(key.trim_end_matches('s')).cloned().unwrap_or_else(|| value.clone());
                let list = value.get(list_key(rpc_method)).cloned().unwrap_or(list);
                match list.as_array() {
                    None => report.findings.push(CheckFinding::fallo(
                        rpc_method,
                        "debe responder una lista",
                        Some(value),
                    )),
                    Some(items) => report.findings.push(CheckFinding::ok(
                        rpc_method,
                        format!("responde {} {key} en {}", items.len(), ms(elapsed)),
                    )),
                }
            }
        }
    }
}

fn list_key(rpc_method: &str) -> &'static str {
    match rpc_method {
        method::LIB_PLAYLISTS => "playlists",
        method::LIB_ALBUMS => "albums",
        method::LIB_ARTISTS => "artists",
        _ => "tracks",
    }
}

fn check_write(report: &mut CheckReport, connection: &AdapterConnection, samples: &Samples) {
    const CHECK: &str = method::SET_LIKED;
    let track = samples.track.clone().unwrap_or_else(|| "__atic_check_missing__".into());
    // Likes and unlikes again so the probe leaves no trace.
    let like = timed_call(connection, CHECK, json!({ "trackId": track, "liked": true }));
    let unlike = timed_call(connection, CHECK, json!({ "trackId": track, "liked": false }));
    match (like, unlike) {
        (Ok(_), Ok(_)) => report.findings.push(CheckFinding::ok(CHECK, "marca y desmarca sin dejar rastro")),
        (Err(finding), _) | (_, Err(finding)) => {
            if finding.status == CheckStatus::Aviso {
                report.findings.push(CheckFinding::ok(CHECK, "responde un error tipado (coherente)"));
            } else {
                push_call(report, finding);
            }
        }
    }
    report.findings.push(CheckFinding::aviso(
        "write.*",
        "addToPlaylist y createPlaylist no se prueban para no crear datos; pruébalos a mano",
    ));
}

fn check_account(report: &mut CheckReport, connection: &AdapterConnection) {
    const CHECK: &str = method::ACCOUNT;
    match timed_call(connection, CHECK, json!({})) {
        Err(finding) => push_call(report, finding),
        Ok((value, elapsed)) => {
            if value.get("name").and_then(Value::as_str).unwrap_or_default().trim().is_empty() {
                if value.get("error").is_some() {
                    check_typed(&value, CHECK, report, "responde un error tipado");
                } else {
                    report.findings.push(CheckFinding::fallo(CHECK, "«name» no puede venir vacío", Some(value)));
                }
            } else {
                report.findings.push(CheckFinding::ok(CHECK, format!("responde la cuenta en {}", ms(elapsed))));
            }
        }
    }
}

fn check_auth_status(report: &mut CheckReport, connection: &AdapterConnection) {
    const CHECK: &str = method::AUTH_STATUS;
    match timed_call(connection, CHECK, json!({})) {
        Err(finding) => push_call(report, finding),
        Ok((value, elapsed)) => match value.get("signedIn") {
            Some(Value::Bool(_)) => {
                report.findings.push(CheckFinding::ok(CHECK, format!("responde signedIn en {}", ms(elapsed))));
            }
            _ if value.get("error").is_some() => check_typed(&value, CHECK, report, "responde un error tipado"),
            _ => report.findings.push(CheckFinding::fallo(CHECK, "debe responder {signedIn}", Some(value))),
        },
    }
}

fn check_error_codes(report: &mut CheckReport, connection: &AdapterConnection) {
    const CHECK: &str = "errores tipados";
    match timed_call(connection, method::ALBUM, json!({ "albumId": "__atic_check_missing__" })) {
        Err(finding) if finding.status == CheckStatus::Aviso => {
            report.findings.push(CheckFinding::ok(CHECK, "con un id inexistente usa un error conocido"));
        }
        Err(finding) => push_call(report, finding),
        Ok((value, _)) => {
            if value.get("album").is_some() {
                report.findings.push(CheckFinding::fallo(
                    CHECK,
                    "responde un álbum para un id inexistente",
                    Some(value),
                ));
            } else {
                check_typed(&value, CHECK, report, "con un id inexistente usa un error conocido");
            }
        }
    }
}

fn check_cancel(report: &mut CheckReport, connection: &AdapterConnection) {
    const CHECK: &str = "cancelación";
    let call = match connection.start_call(method::SEARCH, json!({ "query": "slow" })) {
        Err(error) => {
            report.findings.push(CheckFinding::fallo(CHECK, format!("no se pudo pedir: {error}"), None));
            return;
        }
        Ok(call) => call,
    };
    std::thread::sleep(Duration::from_millis(400));
    connection.cancel(call.id);
    match connection.wait_call(call, Duration::from_secs(10)) {
        Err(ExternalError::Cancelled) => {
            report.findings.push(CheckFinding::ok(CHECK, "responde REQUEST_CANCELLED al $/cancelRequest"));
        }
        Ok(_) => report.findings.push(CheckFinding::aviso(
            CHECK,
            "respondió de inmediato y no se pudo probar la cancelación",
        )),
        Err(ExternalError::Network(_)) => {
            report.findings.push(CheckFinding::fallo(CHECK, "ignora el $/cancelRequest y se cuelga", None));
        }
        Err(error) => {
            report.findings.push(CheckFinding::fallo(CHECK, format!("falló la llamada: {error}"), None));
        }
    }
}

fn check_shutdown(report: &mut CheckReport, connection: &AdapterConnection) {
    const CHECK: &str = "apagado";
    let pid = crate::process::connection_pid(connection);
    let start = Instant::now();
    connection.close_stdin();
    if connection.wait_exit(Duration::from_secs(2)) {
        report.findings.push(CheckFinding::ok(
            CHECK,
            format!("sale solo al cerrar stdin en {} (sin huérfanos)", ms(start.elapsed())),
        ));
        connection.shutdown();
    } else {
        let _ = pid;
        report.findings.push(CheckFinding::fallo(
            CHECK,
            "no sale al cerrar stdin en 2 s; hay que matarlo (revisa tu bucle de lectura)",
            None,
        ));
        connection.shutdown();
    }
}

/// When the adapter implements the demo-only `test.env` probe, verifies the clean
/// environment for real. Generic adapters skip it silently: the spawn itself already
/// proves they start without the parent environment.
fn probe_test_env(report: &mut CheckReport, connection: &AdapterConnection) {
    let answer = connection.call_raw("test.env", json!({}));
    let value = match answer {
        Err(_) => return,
        Ok(value) => value,
    };
    const CHECK: &str = "entorno (test.env)";
    for key in ["hasParentSecret", "hasOtherToken", "hasHome"] {
        if value.get(key).and_then(Value::as_bool) == Some(true) {
            report.findings.push(CheckFinding::fallo(CHECK, format!("el entorno del padre se filtra ({key})"), None));
            return;
        }
    }
    report.findings.push(CheckFinding::ok(CHECK, "no ve secretos ni HOME del padre"));
}

// ------------------------------------------------------------ redaction

/// Hides urls and headers before they land in a report: resolve urls are often signed.
fn redact(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| {
                    let lower = key.to_ascii_lowercase();
                    if lower == "url" || lower == "headers" || lower == "value" {
                        (key.clone(), Value::String("…".to_string()))
                    } else {
                        (key.clone(), redact(item))
                    }
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        _ => value.clone(),
    }
}

fn shorten(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}
// touch 1796168590
