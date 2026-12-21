//! Hand-rolled minimal LSP client (multi-server): diagnostics only.
//!
//! Depends on `lsp-types` only for protocol type primitives (`InitializeParams`/`Diagnostic`,
//! etc.); JSON-RPC framing (Content-Length), the handshake, server process management, and the
//! `publishDiagnostics` cache are all hand-rolled — no heavy LSP client wrapper dependency.
//!
//! Architecture (high cohesion, low coupling):
//! - Pure functions (no I/O, unit-testable): `frame_message` / `decode_frames` frame
//!   encode/decode, `build_*` message construction, `parse_publish_diagnostics` /
//!   `flatten_diagnostic` parsing.
//! - `LspClient` (stateful): starts one server (argv given by the caller) and spawns
//!   reader / driver background threads for reading stdout / writing stdin; diagnostics are
//!   cached in `Arc<Mutex<HashMap<…>>>` for the tool layer to read. Startup or handshake
//!   failures are recorded in `state.error`; the tool layer sees them via `health()` and
//!   degrades to shell commands.
//! - `LspManager`: lazily routes each file's language to the matching server (processes are
//!   shared). Routing rules are not hard-coded — the constructor injects
//!   `impl Fn(&Path) -> Option<LspServerSpec>` (typically wrapping
//!   `lang::lsp_spec_for_path`); `ClientInfo` (the client identity in the initialize
//!   handshake) is likewise injected at construction.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use lsp_types::{
    ClientCapabilities, Diagnostic, DiagnosticSeverity, DidChangeTextDocumentParams,
    DidCloseTextDocumentParams, DidOpenTextDocumentParams, DidSaveTextDocumentParams,
    InitializeParams, InitializedParams, NumberOrString, PublishDiagnosticsClientCapabilities,
    PublishDiagnosticsParams, TextDocumentClientCapabilities, TextDocumentContentChangeEvent,
    TextDocumentIdentifier, TextDocumentItem, Url, VersionedTextDocumentIdentifier,
    WorkspaceFolder,
    notification::{
        DidChangeTextDocument, DidCloseTextDocument, DidOpenTextDocument, DidSaveTextDocument,
        Initialized, Notification, PublishDiagnostics,
    },
    request::{Initialize, Request},
};
use serde_json::{Value, json};

/// Protocol type re-export: consumers can build `ClientInfo` without depending on lsp-types
/// directly.
pub use lsp_types::ClientInfo;

/// Handshake (initialize response) timeout. Generous on purpose: some servers
/// bootstrap before answering (ruby-lsp runs a `bundle install` for its composed
/// bundle, jdtls boots a JVM), and a slow first handshake must degrade to
/// "unavailable" — never to a false "no diagnostics".
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(60);

/// Resolved LSP server launch spec (argv; the first element is the binary name).
///
/// `command` is a `Vec<String>` rather than the registry's `&'static [&'static str]`: the
/// resolver is injected, so specs may be constructed at runtime (not from a static table).
#[derive(Debug, Clone)]
pub struct LspServerSpec {
    pub command: Vec<String>,
    /// Whether diagnostics arrive via `textDocument/diagnostic` pulls only
    /// (ruby-lsp) rather than `publishDiagnostics` pushes. Push-style servers
    /// must stay `false` — a pull can overwrite their pushed cache with a
    /// thinner answer (jdtls does exactly that).
    pub pull_diagnostics: bool,
}

/// Path → the LSP server spec for that language. `None` means the language has no server
/// (the tool layer degrades).
///
/// code-intel binds to no built-in language registry: routing rules are injected by the
/// consumer at `LspManager` construction.
pub type SpecResolver = dyn Fn(&Path) -> Option<LspServerSpec> + Send + Sync;

// ---------------- Flattened diagnostics ----------------

/// Flattened diagnostic severity (decoupled from lsp_types' `DiagnosticSeverity`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
    Information,
    Hint,
}

impl Severity {
    /// Label column in the summary (fallback when the diagnostic has no code).
    pub fn label(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Information => "info",
            Severity::Hint => "hint",
        }
    }
}

/// Flattened diagnostic entry: 1-based line/column, message, optional error code. The tool
/// layer never sees protocol types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticEntry {
    pub severity: Severity,
    pub line: u32,
    pub column: u32,
    pub message: String,
    pub code: Option<String>,
}

// ---------------- Pure functions (no I/O, unit-testable) ----------------

/// Encode one JSON-RPC message into a Content-Length frame (body counted in **bytes**).
pub fn frame_message(body: &Value) -> String {
    let body = serde_json::to_string(body).expect("lsp message serializes");
    format!("Content-Length: {}\r\n\r\n{}", body.len(), body)
}

/// Parse complete frames out of a byte buffer.
///
/// Returns `(parsed JSON messages, consumed byte count)`. Stops on an incomplete frame
/// header/body and keeps the unconsumed bytes — `pos` points at the first unparsed byte so
/// the caller can truncate the buffer with `drain(..pos)`.
pub fn decode_frames(buf: &[u8]) -> (Vec<Value>, usize) {
    let mut frames = Vec::new();
    let mut pos = 0usize;

    while let Some(off) = buf[pos..].windows(4).position(|w| w == &b"\r\n\r\n"[..]) {
        let header_end = pos + off;
        let header = &buf[pos..header_end];

        let mut content_len = None;
        if let Ok(h) = std::str::from_utf8(header) {
            for line in h.split("\r\n") {
                if let Some(v) = line.strip_prefix("Content-Length:") {
                    content_len = v.trim().parse::<usize>().ok();
                }
            }
        }
        let Some(len) = content_len else {
            // Header missing Content-Length: skip one byte and continue to avoid an infinite loop.
            pos += 1;
            continue;
        };

        let body_start = header_end + 4;
        let body_end = body_start + len;
        if buf.len() < body_end {
            break; // Incomplete body; wait for more bytes.
        }
        if let Ok(v) = serde_json::from_slice::<Value>(&buf[body_start..body_end]) {
            frames.push(v);
        }
        pos = body_end;
    }

    (frames, pos)
}

/// JSON-RPC envelopes for requests / notifications / responses.
fn request(id: u64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}
fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

/// Absolute path → `file://` URI (rust-analyzer identifies documents by URI).
pub fn uri_from_path(path: &Path) -> Url {
    Url::from_file_path(path).unwrap_or_else(|()| {
        // Fallback: in practice `from_file_path` always succeeds for absolute paths.
        Url::parse(&format!("file://{}", path.to_string_lossy())).expect("path converts to url")
    })
}

/// `file://` URI → absolute path; returns None for non-file schemes or invalid paths.
pub fn path_from_uri(uri: &Url) -> Option<PathBuf> {
    if uri.scheme() != "file" {
        return None;
    }
    uri.to_file_path().ok()
}

/// Build the `initialize` request (declares only `workspaceFolders`, avoiding the
/// deprecated `rootUri`).
///
/// `client_info` is the client identity (name/version) in the handshake, injected by the
/// consumer rather than hard-coded.
pub fn build_initialize_request(id: u64, workspace_root: &Path, client_info: ClientInfo) -> Value {
    let uri = uri_from_path(workspace_root);
    let name = workspace_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace")
        .to_string();
    let params = InitializeParams {
        process_id: Some(std::process::id()),
        workspace_folders: Some(vec![WorkspaceFolder { uri, name }]),
        capabilities: ClientCapabilities {
            // The one capability this client really implements: consuming
            // `textDocument/publishDiagnostics`. Declaring it is not cosmetic —
            // servers like typescript-language-server gate their diagnostics
            // stream on it, and an empty capabilities object gets silence.
            text_document: Some(TextDocumentClientCapabilities {
                publish_diagnostics: Some(PublishDiagnosticsClientCapabilities::default()),
                ..Default::default()
            }),
            ..Default::default()
        },
        client_info: Some(client_info),
        ..Default::default()
    };
    request(
        id,
        Initialize::METHOD,
        serde_json::to_value(params).expect("initialize params serialize"),
    )
}

/// Build the `initialized` notification (second handshake step).
pub fn build_initialized_notification() -> Value {
    notification(
        Initialized::METHOD,
        serde_json::to_value(InitializedParams {}).expect("initialized params serialize"),
    )
}

/// Build the `textDocument/didOpen` notification (version=1). `language_id` comes from the
/// registry (`lang::lsp_language_id`), e.g. "rust"/"typescript"/"cpp".
pub fn build_did_open(uri: &Url, text: &str, language_id: &str) -> Value {
    let params = DidOpenTextDocumentParams {
        text_document: TextDocumentItem::new(uri.clone(), language_id.into(), 1, text.to_string()),
    };
    notification(
        DidOpenTextDocument::METHOD,
        serde_json::to_value(params).expect("didOpen serialize"),
    )
}

/// Build the `textDocument/didChange` notification (full sync: omitting range = whole
/// document replacement).
pub fn build_did_change(uri: &Url, version: i32, text: &str) -> Value {
    let params = DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier::new(uri.clone(), version),
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: text.to_string(),
        }],
    };
    notification(
        DidChangeTextDocument::METHOD,
        serde_json::to_value(params).expect("didChange serialize"),
    )
}

/// Build the `textDocument/didClose` notification (half of the re-sync pair;
/// see the driver's `LspCommand::Sync` handling for why re-sync is
/// close + reopen).
pub fn build_did_close(uri: &Url) -> Value {
    let params = DidCloseTextDocumentParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
    };
    notification(
        DidCloseTextDocument::METHOD,
        serde_json::to_value(params).expect("didClose serialize"),
    )
}

/// Build the `textDocument/didSave` notification (with text, triggering rust-analyzer's
/// checkOnSave → cargo check → publishDiagnostics).
pub fn build_did_save(uri: &Url, text: &str) -> Value {
    let params = DidSaveTextDocumentParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        text: Some(text.to_string()),
    };
    notification(
        DidSaveTextDocument::METHOD,
        serde_json::to_value(params).expect("didSave serialize"),
    )
}

/// Flatten lsp_types' `Diagnostic` into a `DiagnosticEntry` (0-based → 1-based).
pub fn flatten_diagnostic(d: &Diagnostic) -> DiagnosticEntry {
    let severity = if d.severity == Some(DiagnosticSeverity::ERROR) {
        Severity::Error
    } else if d.severity == Some(DiagnosticSeverity::WARNING) {
        Severity::Warning
    } else if d.severity == Some(DiagnosticSeverity::INFORMATION) {
        Severity::Information
    } else if d.severity == Some(DiagnosticSeverity::HINT) {
        Severity::Hint
    } else {
        // severity is optional per the spec; conservatively treat it as error to highlight it.
        Severity::Error
    };
    let code = match &d.code {
        Some(NumberOrString::Number(n)) => Some(n.to_string()),
        Some(NumberOrString::String(s)) => Some(s.clone()),
        None => None,
    };
    DiagnosticEntry {
        severity,
        line: d.range.start.line + 1,
        column: d.range.start.character + 1,
        // rust-analyzer sometimes emits multi-line messages (e.g.
        // `mismatched types\nexpected …`); collapse them to one line so each diagnostic is
        // one line in the summary (aligned with verify's `--> file:line:col`).
        message: d.message.split_whitespace().collect::<Vec<_>>().join(" "),
        code,
    }
}

/// Build a `textDocument/diagnostic` pull request (LSP 3.17 pull model).
///
/// Push and pull are two halves of the same protocol, and some servers only
/// speak the second one: ruby-lsp answers pulls and never publishes. The
/// driver therefore pulls after every sync — harmless for push-style servers,
/// whose responses carry the same entries into the same cache.
pub fn build_diagnostic_request(id: u64, uri: &Url) -> Value {
    request(
        id,
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": uri } }),
    )
}

/// Flatten a `textDocument/diagnostic` pull response's items into cache
/// entries. Returns `None` for anything that is not a fresh full report —
/// errors, `kind: "unchanged"` continuations, or unrelated responses — so the
/// cache keeps what it had.
fn pull_response_entries(msg: &Value) -> Option<Vec<DiagnosticEntry>> {
    let items = msg.pointer("/result/items")?.as_array()?;
    Some(
        items
            .iter()
            .filter_map(|item| serde_json::from_value::<Diagnostic>(item.clone()).ok())
            .map(|d| flatten_diagnostic(&d))
            .collect(),
    )
}

/// Extract `(absolute path, diagnostic list)` from `textDocument/publishDiagnostics` params.
///
/// Returns None for non-file schemes or deserialization failure (the message is ignored).
pub fn parse_publish_diagnostics(params: &Value) -> Option<(PathBuf, Vec<DiagnosticEntry>)> {
    let p: PublishDiagnosticsParams = serde_json::from_value(params.clone()).ok()?;
    let path = path_from_uri(&p.uri)?;
    let entries = p.diagnostics.iter().map(flatten_diagnostic).collect();
    Some((path, entries))
}

// ---------------- Stateful client ----------------

/// Commands sent to the driver thread.
enum LspCommand {
    /// Sync one file's content (didOpen or close+reopen, then didSave to
    /// trigger save-time checks).
    Sync {
        path: PathBuf,
        content: String,
        language_id: String,
    },
}

/// Observable state: read by the tool layer, written by the driver thread.
#[derive(Default)]
struct LspState {
    ready: bool,
    error: Option<String>,
}

/// A diagnostics observer: `(path, entries)`, fired on every server answer
/// (a `publishDiagnostics` push or a pull response, empty included). The
/// empty answer is news: it clears the cache and lets a consumer retract a
/// stale pending notice. code-intel only says what arrived; the product
/// decides what deserves the model's attention.
pub type PublishHook = Arc<dyn Fn(&Path, &[DiagnosticEntry]) + Send + Sync>;

/// Handle to an LSP server client. Cloning it shares the same process and cache.
pub struct LspClient {
    server_name: String,
    tx: Sender<LspCommand>,
    diagnostics: Arc<Mutex<HashMap<PathBuf, Vec<DiagnosticEntry>>>>,
    state: Arc<Mutex<LspState>>,
    child: Arc<Mutex<Option<Child>>>,
    reader: Mutex<Option<JoinHandle<()>>>,
    driver: Mutex<Option<JoinHandle<()>>>,
    /// Late-binding observer (tool-adjustment-design §3.7 推送层): set after
    /// `start`, read by the driver thread at publish time.
    on_publish: Arc<Mutex<Option<PublishHook>>>,
    /// Staleness bookkeeping for the tool layer's false-clean guard: synced
    /// docs await their first server answer (see [`PublishTracker`]).
    tracker: Arc<PublishTracker>,
}

impl LspClient {
    /// Attach the publish observer (tool-adjustment-design §3.7 推送层). The
    /// hook fires on the driver thread — keep it cheap (mount + queue a line).
    pub fn set_publish_hook(&self, hook: PublishHook) {
        *self.on_publish.lock().unwrap() = Some(hook);
    }

    /// Start one LSP server and complete the handshake in the background.
    ///
    /// `command` is the argv (first element is the binary name, the rest are args);
    /// `pull_diagnostics` routes the cache feed (pulls for pull-only servers like
    /// ruby-lsp, pushes for everyone else). Never panics: a spawn failure records
    /// the error in `state.error`, which `health()` reports; `sync` / `snapshot`
    /// become no-ops / empty, and the tool layer degrades accordingly.
    /// `client_info` reports the client identity in the initialize handshake.
    pub fn start(
        workspace_root: &Path,
        command: &[&str],
        pull_diagnostics: bool,
        client_info: ClientInfo,
    ) -> Arc<LspClient> {
        let server_name = command.first().copied().unwrap_or("lsp-server");
        let args = command.get(1..).unwrap_or(&[]);

        let diagnostics = Arc::new(Mutex::new(HashMap::new()));
        let state = Arc::new(Mutex::new(LspState::default()));
        let child = Arc::new(Mutex::new(None::<Child>));
        let on_publish: Arc<Mutex<Option<PublishHook>>> = Arc::new(Mutex::new(None));
        let tracker = Arc::new(PublishTracker::default());
        let (tx, rx) = mpsc::channel::<LspCommand>();

        let client = Arc::new(LspClient {
            server_name: server_name.to_string(),
            tx,
            diagnostics: diagnostics.clone(),
            state: state.clone(),
            child: child.clone(),
            reader: Mutex::new(None),
            driver: Mutex::new(None),
            on_publish: on_publish.clone(),
            tracker: tracker.clone(),
        });

        // Run the server inside the workspace it serves. One reason is jdtls:
        // its launcher keys the persistent workspace cache on the spawn cwd's
        // basename (`~/.cache/jdtls/jdtls-sha1(basename)`), so a shared cwd
        // pools unrelated workspaces into one Eclipse workspace — stale
        // projects keep publishing diagnostics for files long gone.
        let mut proc = match std::process::Command::new(server_name)
            .args(args)
            .current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(p) => p,
            Err(e) => {
                state.lock().unwrap().error = Some(format!("failed to spawn {server_name}: {e}"));
                return client;
            }
        };

        let stdin = proc.stdin.take();
        let stdout = proc.stdout.take();
        *child.lock().unwrap() = Some(proc);

        let (Some(mut stdin), Some(stdout)) = (stdin, stdout) else {
            state.lock().unwrap().error =
                Some(format!("{server_name} did not expose stdin/stdout"));
            return client;
        };

        // Reader thread: blocking reads from stdout, decodes frames, sends JSON messages to
        // the driver.
        let (msg_tx, msg_rx) = mpsc::channel::<Value>();
        let reader = std::thread::spawn(move || {
            let mut buf: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 8192];
            let mut stdout = stdout;
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) => break, // EOF: process exited or pipe closed.
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(_) => break,
                }
                let (frames, consumed) = decode_frames(&buf);
                buf.drain(..consumed);
                for f in frames {
                    if msg_tx.send(f).is_err() {
                        return; // Driver already exited.
                    }
                }
            }
            // EOF: explicitly drop the sender so the driver's recv sees Disconnected.
            drop(msg_tx);
        });

        // Driver thread: handshake + handling server messages + consuming sync commands.
        let workspace = workspace_root.to_path_buf();
        let diag = diagnostics.clone();
        let hook_slot = on_publish;
        let tracker_slot = tracker;
        let st = state.clone();
        let name = server_name.to_string();
        let driver = std::thread::spawn(move || {
            // 1) initialize.
            if stdin_write(
                &mut stdin,
                &build_initialize_request(1, &workspace, client_info),
            )
            .is_err()
            {
                st.lock().unwrap().error = Some("failed to write initialize".into());
                return;
            }
            // 2) Wait for the initialize response (skipping leading window/logMessage
            // notifications).
            'init: loop {
                match msg_rx.recv_timeout(INITIALIZE_TIMEOUT) {
                    Ok(msg) => {
                        if msg.get("id").and_then(Value::as_u64) == Some(1) {
                            if msg.get("error").is_some() {
                                st.lock().unwrap().error =
                                    Some("initialize returned an error".into());
                                return;
                            }
                            break 'init;
                        }
                        // Ignore other pre-response messages (logMessage etc.).
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        st.lock().unwrap().error =
                            Some("timed out waiting for initialize response".into());
                        return;
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        st.lock().unwrap().error = Some(format!("{name} exited during handshake"));
                        return;
                    }
                }
            }
            // 3) initialized.
            if stdin_write(&mut stdin, &build_initialized_notification()).is_err() {
                st.lock().unwrap().error = Some("failed to write initialized".into());
                return;
            }
            st.lock().unwrap().ready = true;

            // Last-synced content per open file (written exclusively by the
            // driver): an unchanged re-sync sends nothing at all.
            let mut open_docs: HashMap<PathBuf, String> = HashMap::new();
            // Outstanding `textDocument/diagnostic` pulls, id → path.
            let mut pull_ids: HashMap<u64, PathBuf> = HashMap::new();
            let mut next_pull_id: u64 = 2; // 1 is the initialize handshake.

            loop {
                // Drain sync commands first (non-blocking, so commands queued before
                // startup are handled too).
                loop {
                    match rx.try_recv() {
                        Ok(LspCommand::Sync {
                            path,
                            content,
                            language_id,
                        }) => {
                            let uri = uri_from_path(&path);
                            match open_docs.get(&path) {
                                // Unchanged and already open: nothing to say.
                                Some(prev) if *prev == content => {}
                                Some(_) => {
                                    // Re-sync as close + reopen, never didChange:
                                    // servers disagree about textDocumentSync —
                                    // ruby-lsp assumes incremental and crashes on a
                                    // range-less change — while close + reopen is
                                    // unambiguous for every sync kind and resets the
                                    // document to exactly the text on disk.
                                    let _ = stdin_write(&mut stdin, &build_did_close(&uri));
                                    let _ = stdin_write(
                                        &mut stdin,
                                        &build_did_open(&uri, &content, &language_id),
                                    );
                                    open_docs.insert(path.clone(), content.clone());
                                }
                                None => {
                                    let _ = stdin_write(
                                        &mut stdin,
                                        &build_did_open(&uri, &content, &language_id),
                                    );
                                    open_docs.insert(path.clone(), content.clone());
                                }
                            }
                            // didSave triggers save-time checks (e.g. rust-analyzer's
                            // checkOnSave → cargo check → publish).
                            let _ = stdin_write(&mut stdin, &build_did_save(&uri, &content));
                            // Pull-only servers (ruby-lsp) need the LSP 3.17
                            // `textDocument/diagnostic` request to answer at all.
                            // Push-style servers must NOT be asked: their pull
                            // response can overwrite the pushed cache with a
                            // thinner answer (jdtls loses syntax errors that way).
                            if pull_diagnostics {
                                pull_ids.insert(next_pull_id, path.clone());
                                let _ = stdin_write(
                                    &mut stdin,
                                    &build_diagnostic_request(next_pull_id, &uri),
                                );
                                next_pull_id += 1;
                            }
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => return, // Client was dropped.
                    }
                }

                // Handle one server message (block up to 100ms so sync commands can
                // interleave).
                match msg_rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(msg) => handle_server_message(
                        &msg,
                        &diag,
                        &hook_slot,
                        &tracker_slot,
                        &mut pull_ids,
                        &mut stdin,
                    ),
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return, // rust-analyzer exited.
                }
            }
        });

        *client.reader.lock().unwrap() = Some(reader);
        *client.driver.lock().unwrap() = Some(driver);
        client
    }

    /// Report whether the client is currently usable. Returns an error on startup/handshake
    /// failure so the tool layer can degrade.
    pub fn health(&self) -> Result<(), String> {
        let st = self.state.lock().unwrap();
        if let Some(e) = &st.error {
            return Err(e.clone());
        }
        if !st.ready {
            return Err(format!("{} is still starting", self.server_name));
        }
        Ok(())
    }

    /// Whether startup has already failed (as opposed to "still handshaking"), for
    /// `wait_ready` to check.
    pub fn failed_error(&self) -> Option<String> {
        self.state.lock().unwrap().error.clone()
    }

    /// Request diagnostics for one file (fire-and-forget, consumed by the driver thread).
    pub fn sync(&self, path: &Path, content: &str, language_id: &str) {
        // The staleness mark lands here, at the call site, so the tool's
        // converge poll can never see "nothing awaiting" for a sync the
        // driver has not processed yet.
        self.tracker.observe_sync(path, content);
        let _ = self.tx.send(LspCommand::Sync {
            path: path.to_path_buf(),
            content: content.to_string(),
            language_id: language_id.to_string(),
        });
    }

    /// Documents synced with new content that no server answer has cleared
    /// yet — the tool layer's false-clean signal (see [`PublishTracker`]).
    pub fn awaiting_publish(&self) -> Vec<PathBuf> {
        self.tracker.unpublished()
    }

    /// Snapshot the current diagnostics cache (cloned, sorted by path).
    pub fn snapshot(&self) -> Vec<(PathBuf, Vec<DiagnosticEntry>)> {
        let mut out: Vec<_> = self
            .diagnostics
            .lock()
            .unwrap()
            .iter()
            .map(|(p, d)| (p.clone(), d.clone()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        // Kill the process first: the reader hits EOF and exits → channel closes → the
        // driver's recv sees Disconnected and exits. Then join both threads to finish up.
        if let Some(mut child) = self.child.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(r) = self.reader.lock().unwrap().take() {
            let _ = r.join();
        }
        if let Some(d) = self.driver.lock().unwrap().take() {
            let _ = d.join();
        }
    }
}

/// Handle one message from the server: pull responses and `publishDiagnostics`
/// go into the cache, server→client requests always get a result
/// (`workspace/configuration` gets an empty array), other notifications are
/// ignored.
fn handle_server_message(
    msg: &Value,
    diagnostics: &Arc<Mutex<HashMap<PathBuf, Vec<DiagnosticEntry>>>>,
    on_publish: &Mutex<Option<PublishHook>>,
    tracker: &PublishTracker,
    pull_ids: &mut HashMap<u64, PathBuf>,
    stdin: &mut ChildStdin,
) {
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        // Response message: only `textDocument/diagnostic` pulls are ever
        // outstanding (the handshake response is consumed by the driver).
        if let Some(id) = msg.get("id").and_then(Value::as_u64)
            && let Some(entries) = pull_response_entries(msg)
            && let Some(path) = pull_ids.remove(&id)
        {
            store_diagnostics(diagnostics, on_publish, tracker, path, entries);
        }
        return;
    };

    if method == PublishDiagnostics::METHOD {
        if let Some(params) = msg.get("params")
            && let Some((path, entries)) = parse_publish_diagnostics(params)
        {
            store_diagnostics(diagnostics, on_publish, tracker, path, entries);
        }
    } else if let Some(id) = msg.get("id") {
        // Server→client requests (workspace/configuration, client/registerCapability, etc.).
        let result = if method == "workspace/configuration" {
            json!([])
        } else {
            Value::Null
        };
        let resp = json!({ "jsonrpc": "2.0", "id": id.clone(), "result": result });
        let _ = stdin_write(stdin, &resp);
    }
    // Remaining pure notifications (window/logMessage, $/progress, etc.) are ignored.
}

/// Record one server answer (push or pull) and tell the observer — empty
/// answers included, so a consumer can retract a stale notice.
fn store_diagnostics(
    diagnostics: &Arc<Mutex<HashMap<PathBuf, Vec<DiagnosticEntry>>>>,
    on_publish: &Mutex<Option<PublishHook>>,
    tracker: &PublishTracker,
    path: PathBuf,
    entries: Vec<DiagnosticEntry>,
) {
    let snapshot = entries.clone();
    diagnostics.lock().unwrap().insert(path.clone(), entries);
    tracker.mark_answered(&path);
    if let Some(hook) = on_publish.lock().unwrap().as_ref() {
        hook(&path, &snapshot);
    }
}

/// Write one message to the server's stdin (written exclusively by the driver thread).
fn stdin_write(stdin: &mut ChildStdin, msg: &Value) -> std::io::Result<()> {
    let framed = frame_message(msg);
    stdin.write_all(framed.as_bytes())?;
    stdin.flush()
}

// ---------------- Multi-server routing ----------------

/// A lazily-started set of LSP servers, routed by file language.
///
/// Routing rules (which path uses which server) and the client identity (`ClientInfo`) are
/// both injected at construction; code-intel binds to no concrete language registry. All
/// files that resolve to the same argv first element share one server process (TS and JS
/// share typescript-language-server). Languages for which the resolver returns `None` have
/// no server, and the tool layer degrades accordingly.
pub struct LspManager {
    workspace_root: PathBuf,
    client_info: ClientInfo,
    resolve: Box<SpecResolver>,
    /// key = server binary name (first element): one server process shared by several
    /// languages.
    clients: Mutex<HashMap<String, Arc<LspClient>>>,
    /// Publish observer, forwarded to every client (existing and late-born) —
    /// the product's push leg hangs here (tool-adjustment-design §3.7).
    on_publish: Arc<Mutex<Option<PublishHook>>>,
}

impl LspManager {
    /// Construct: inject the workspace root, handshake client identity, and a
    /// path→server-spec resolver.
    pub fn new(
        workspace_root: PathBuf,
        client_info: ClientInfo,
        resolve: impl Fn(&Path) -> Option<LspServerSpec> + Send + Sync + 'static,
    ) -> Self {
        Self {
            workspace_root,
            client_info,
            resolve: Box::new(resolve),
            clients: Mutex::new(HashMap::new()),
            on_publish: Arc::new(Mutex::new(None)),
        }
    }

    /// Attach the publish observer to every client, now and later.
    pub fn set_publish_hook(&self, hook: PublishHook) {
        *self.on_publish.lock().unwrap() = Some(hook.clone());
        for client in self.clients.lock().unwrap().values() {
            client.set_publish_hook(hook.clone());
        }
    }

    /// The LspClient for `path`'s language (lazily started, process-shared); returns None
    /// when the injected resolver returns None for the path.
    pub fn client_for(&self, path: &Path) -> Option<Arc<LspClient>> {
        let spec = (self.resolve)(path)?;
        let key = spec.command.first()?.clone();
        let argv: Vec<&str> = spec.command.iter().map(String::as_str).collect();
        let pull = spec.pull_diagnostics;
        let mut clients = self.clients.lock().unwrap();
        let client = clients
            .entry(key)
            .or_insert_with(|| {
                LspClient::start(&self.workspace_root, &argv, pull, self.client_info.clone())
            })
            .clone();
        if let Some(hook) = self.on_publish.lock().unwrap().as_ref() {
            client.set_publish_hook(hook.clone());
        }
        Some(client)
    }
}

/// Per-document staleness bookkeeping for the tool layer's false-clean
/// guard: a document synced with *new* content is `awaiting` a server
/// answer until one arrives — and until then, a "no problems" read of the
/// cache is a lie waiting to happen (the server may simply not have
/// published yet). The tool polls [`LspClient::awaiting_publish`] and labels
/// its report instead of trusting a cold cache.
///
/// Marks: [`observe_sync`] at the call site (first-seen or changed content
/// only — an unchanged re-sync means the cache still stands), clears on any
/// server answer ([`mark_answered`]): a `publishDiagnostics` (empty or not
/// — an empty push is also an answer) or a pull response.
#[derive(Default)]
pub struct PublishTracker {
    inner: Mutex<PublishTrackerState>,
}

#[derive(Default)]
struct PublishTrackerState {
    /// Content hash of the last observed sync per document — the driver's
    /// `open_docs` comparison, duplicated at the call site so the mark
    /// lands before the command reaches the driver.
    seen: HashMap<PathBuf, u64>,
    awaiting: std::collections::BTreeSet<PathBuf>,
}

impl PublishTracker {
    /// Record one sync: first-seen or changed content marks the document
    /// awaiting; an unchanged re-sync marks nothing.
    pub fn observe_sync(&self, path: &Path, content: &str) {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        content.hash(&mut hasher);
        let hash = hasher.finish();
        let mut st = self.inner.lock().unwrap();
        match st.seen.insert(path.to_path_buf(), hash) {
            Some(prev) if prev == hash => {} // unchanged — the cache stands.
            _ => {
                st.awaiting.insert(path.to_path_buf());
            }
        }
    }

    /// The server answered for this document — the cache is current again.
    /// A path that was never observed is a no-op.
    pub fn mark_answered(&self, path: &Path) {
        self.inner.lock().unwrap().awaiting.remove(path);
    }

    /// Documents whose sync is still unanswered, sorted (stable output for
    /// the tool's report).
    pub fn unpublished(&self) -> Vec<PathBuf> {
        self.inner
            .lock()
            .unwrap()
            .awaiting
            .iter()
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests;
