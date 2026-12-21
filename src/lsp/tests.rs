//! Unit tests for the hand-rolled LSP client.
//!
//! Split out of `lsp.rs` by the single-responsibility rule (the 1000-line
//! file cap): protocol builders and the client itself stay there, their
//! tests live here.

use super::*;
use lsp_types::{Position, Range};

fn test_client_info() -> ClientInfo {
    ClientInfo {
        name: "code-intel-test".into(),
        version: None,
    }
}

#[test]
fn frame_message_uses_byte_length() {
    // The Chinese text in the body is counted in bytes (not characters).
    let body = json!({ "msg": "中文" });
    let framed = frame_message(&body);
    let body_len = serde_json::to_string(&body).unwrap().len();
    assert!(
        framed.starts_with(&format!("Content-Length: {body_len}\r\n\r\n")),
        "{framed:?}"
    );
}

#[test]
fn decode_frames_parses_single_and_multiple() {
    let a = json!({ "method": "one" });
    let b = json!({ "method": "two" });
    let mut buf = frame_message(&a).into_bytes();
    buf.extend_from_slice(frame_message(&b).as_bytes());

    let (frames, consumed) = decode_frames(&buf);
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert_eq!(frames[0]["method"], "one");
    assert_eq!(frames[1]["method"], "two");
    assert_eq!(consumed, buf.len());
}

#[test]
fn decode_frames_handles_partial_body() {
    let full = frame_message(&json!({ "method": "hello" }));
    let bytes = full.as_bytes();
    // Cut off the tail of the body.
    let (frames, consumed) = decode_frames(&bytes[..bytes.len() - 3]);
    assert!(frames.is_empty());
    assert_eq!(consumed, 0, "incomplete body must not be consumed");
}

#[test]
fn decode_frames_handles_partial_header() {
    let (frames, consumed) = decode_frames(b"Content-Length: 2\r\n");
    assert!(frames.is_empty());
    assert_eq!(consumed, 0);
}

#[test]
fn decode_frames_skips_garbage_between_frames() {
    let good = frame_message(&json!({ "method": "ok" }));
    let mut buf = b"garbage\r\n".to_vec();
    buf.extend_from_slice(good.as_bytes());
    let (frames, _) = decode_frames(&buf);
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert_eq!(frames[0]["method"], "ok");
}

#[test]
fn roundtrip_frame_and_decode() {
    let body = json!({ "jsonrpc": "2.0", "id": 7, "result": [1, 2, 3] });
    let framed = frame_message(&body);
    let (frames, consumed) = decode_frames(framed.as_bytes());
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0], body);
    assert_eq!(consumed, framed.len());
}

#[test]
fn build_did_open_has_correct_shape() {
    let uri = Url::parse("file:///tmp/a.rs").unwrap();
    let msg = build_did_open(&uri, "fn main() {}", "rust");
    assert_eq!(msg["method"], "textDocument/didOpen");
    assert_eq!(msg["params"]["textDocument"]["uri"], "file:///tmp/a.rs");
    assert_eq!(msg["params"]["textDocument"]["languageId"], "rust");
    assert_eq!(msg["params"]["textDocument"]["version"], 1);
}

#[test]
fn build_did_open_respects_language_id() {
    let uri = Url::parse("file:///tmp/a.tsx").unwrap();
    let msg = build_did_open(&uri, "const x = 1;", "typescriptreact");
    assert_eq!(
        msg["params"]["textDocument"]["languageId"],
        "typescriptreact"
    );
}

#[test]
fn build_did_change_is_full_sync() {
    let uri = Url::parse("file:///tmp/a.rs").unwrap();
    let msg = build_did_change(&uri, 3, "let x = 1;");
    assert_eq!(msg["params"]["textDocument"]["version"], 3);
    let cc = &msg["params"]["contentChanges"][0];
    assert!(cc["range"].is_null(), "full sync omits range");
    assert_eq!(cc["text"], "let x = 1;");
}

#[test]
fn build_did_close_has_correct_shape() {
    let uri = Url::parse("file:///tmp/a.rs").unwrap();
    let msg = build_did_close(&uri);
    assert_eq!(msg["method"], "textDocument/didClose");
    assert_eq!(msg["params"]["textDocument"]["uri"], "file:///tmp/a.rs");
}

#[test]
fn build_diagnostic_request_shape() {
    let uri = Url::parse("file:///tmp/a.rb").unwrap();
    let msg = build_diagnostic_request(2, &uri);
    assert_eq!(msg["method"], "textDocument/diagnostic");
    assert_eq!(msg["id"], 2);
    assert_eq!(msg["params"]["textDocument"]["uri"], "file:///tmp/a.rb");
}

#[test]
fn pull_response_items_flatten_and_non_reports_pass_through() {
    // ruby-lsp answers pulls and never pushes — this parser is its only
    // path into the cache. "unchanged" continuations and errors must leave
    // the cache exactly as it was.
    let item = json!({
        "range": {"start": {"line": 4, "character": 2}, "end": {"line": 4, "character": 8}},
        "severity": 1,
        "message": "unexpected token"
    });
    let full = json!({ "jsonrpc": "2.0", "id": 2, "result": { "kind": "full", "items": [item] } });
    let entries = pull_response_entries(&full).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].line, 5); // 0-based 4 → 1-based 5
    assert_eq!(entries[0].column, 3);
    assert_eq!(entries[0].message, "unexpected token");

    let unchanged =
        json!({ "jsonrpc": "2.0", "id": 2, "result": { "kind": "unchanged", "resultId": "1" } });
    assert!(pull_response_entries(&unchanged).is_none());
    let error = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "error": { "code": -32601, "message": "Method not found" }
    });
    assert!(pull_response_entries(&error).is_none());
}

#[test]
fn build_initialize_request_shape() {
    let msg = build_initialize_request(1, Path::new("/tmp/ws"), test_client_info());
    assert_eq!(msg["method"], "initialize");
    assert_eq!(msg["id"], 1);
    let folders = msg["params"]["workspaceFolders"].as_array().unwrap();
    assert_eq!(folders.len(), 1);
    assert!(msg["params"]["capabilities"].is_object());
}

#[test]
fn build_initialize_request_advertises_publish_diagnostics() {
    // Servers (typescript-language-server among them) gate their
    // diagnostics stream on the client declaring this capability: without
    // it the client gets silence, not errors. The declaration is a true
    // statement — consuming publishDiagnostics is this client's whole job.
    let msg = build_initialize_request(1, Path::new("/tmp/ws"), test_client_info());
    assert!(
        msg["params"]["capabilities"]["textDocument"]["publishDiagnostics"].is_object(),
        "{msg}"
    );
}

#[test]
fn client_info_flows_into_initialize_request() {
    // Injection equivalence: the client identity comes from the constructor args,
    // not hard-coded.
    let msg = build_initialize_request(
        1,
        Path::new("/tmp/ws"),
        ClientInfo {
            name: "my-agent".into(),
            version: Some("9.9".into()),
        },
    );
    assert_eq!(msg["params"]["clientInfo"]["name"], "my-agent");
    assert_eq!(msg["params"]["clientInfo"]["version"], "9.9");
}

#[test]
fn manager_routes_through_injected_resolver() {
    // Injection equivalence: routing is decided by the resolver. A language returning
    // None gets no client (and no spawn); a language returning a fake binary name gets a
    // spawn failure recorded in health (graceful degradation). No panics anywhere, and no
    // dependency on a real LSP server.
    let mgr = LspManager::new(PathBuf::from("/tmp/ws"), test_client_info(), |p: &Path| {
        if p.extension().and_then(|e| e.to_str()) == Some("rs") {
            Some(LspServerSpec {
                command: vec!["definitely-not-a-real-lsp-binary".to_string()],
                pull_diagnostics: false,
            })
        } else {
            None
        }
    });
    assert!(mgr.client_for(Path::new("/tmp/x/py.py")).is_none());
    let client = mgr.client_for(Path::new("/tmp/x/a.rs")).unwrap();
    assert!(
        client.health().is_err(),
        "spawn failure must surface in health()"
    );
    assert!(client.failed_error().is_some());
    assert!(client.snapshot().is_empty());
}

#[test]
fn flatten_diagnostic_maps_severity_and_offsets() {
    let d = Diagnostic::new(
        Range::new(Position::new(2, 3), Position::new(2, 9)),
        Some(DiagnosticSeverity::ERROR),
        Some(NumberOrString::String("E0308".into())),
        None,
        "mismatched types".into(),
        None,
        None,
    );
    let e = flatten_diagnostic(&d);
    assert_eq!(e.severity, Severity::Error);
    assert_eq!(e.line, 3); // 0-based 2 → 1-based 3
    assert_eq!(e.column, 4); // 0-based 3 → 1-based 4
    assert_eq!(e.code.as_deref(), Some("E0308"));
    assert_eq!(e.message, "mismatched types");
}

#[test]
fn flatten_diagnostic_numeric_code() {
    let d = Diagnostic::new(
        Range::new(Position::new(0, 0), Position::new(0, 1)),
        Some(DiagnosticSeverity::WARNING),
        Some(NumberOrString::Number(42)),
        None,
        "warn".into(),
        None,
        None,
    );
    assert_eq!(flatten_diagnostic(&d).code.as_deref(), Some("42"));
}

#[test]
fn flatten_diagnostic_collapses_multiline_message() {
    let d = Diagnostic::new(
        Range::new(Position::new(0, 0), Position::new(0, 1)),
        Some(DiagnosticSeverity::ERROR),
        None,
        None,
        "mismatched types\nexpected `u32`, found `&str`".into(),
        None,
        None,
    );
    assert_eq!(
        flatten_diagnostic(&d).message,
        "mismatched types expected `u32`, found `&str`"
    );
}

#[test]
fn parse_publish_diagnostics_extracts_path_and_entries() {
    // The path must be absolute **on the platform running the test**:
    // `Url::from_file_path` rejects a path it cannot express as a file
    // URL, and `/tmp/...` is not a Windows path. So the fixture is built
    // from the platform's own root — and the round-trip must give the
    // same path back.
    let path = if cfg!(windows) {
        Path::new(r"C:\ws\src\main.rs")
    } else {
        Path::new("/tmp/ws/src/main.rs")
    };
    let uri = Url::from_file_path(path).unwrap();
    let params = PublishDiagnosticsParams {
        uri,
        diagnostics: vec![Diagnostic::new(
            Range::new(Position::new(4, 5), Position::new(4, 6)),
            Some(DiagnosticSeverity::ERROR),
            Some(NumberOrString::String("E0425".into())),
            None,
            "unresolved name".into(),
            None,
            None,
        )],
        version: None,
    };
    let params = serde_json::to_value(params).unwrap();
    let (got, entries) = parse_publish_diagnostics(&params).unwrap();
    assert_eq!(got, path);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].line, 5);
    assert_eq!(entries[0].column, 6);
    assert_eq!(entries[0].code.as_deref(), Some("E0425"));
}

#[test]
fn path_from_uri_rejects_non_file() {
    let uri = Url::parse("untitled:Untitled-1").unwrap();
    assert!(path_from_uri(&uri).is_none());
}

// ── PublishTracker: the tool layer's false-clean guard ──────────────────

/// protects: the staleness signal — a doc synced with new content stays
/// awaiting until the server answers it (any publishDiagnostics, empty or
/// not; a pull answer counts). fails_when: the diagnostics tool reads a
/// cold cache as "no problems" (the false-clean bug). why_new=the guard is
/// new. seam=sync -> tracker -> tool's converge poll.
#[test]
fn a_changed_doc_stays_awaiting_until_the_server_answers() {
    let t = PublishTracker::default();
    t.observe_sync(Path::new("/w/a.rs"), "fn main() {}");
    assert_eq!(t.unpublished(), vec![PathBuf::from("/w/a.rs")]);
    t.mark_answered(Path::new("/w/a.rs"));
    assert!(t.unpublished().is_empty(), "the answer clears the mark");
}

/// protects: the negative probe, both teeth — an unchanged re-sync marks
/// nothing (the cache stands, no phantom staleness), a changed re-sync
/// marks again. fails_when: every re-sync cries stale, or a real change is
/// missed.
#[test]
fn an_unchanged_resync_marks_nothing_and_a_changed_one_marks_again() {
    let t = PublishTracker::default();
    t.observe_sync(Path::new("/w/a.rs"), "x");
    t.mark_answered(Path::new("/w/a.rs"));
    t.observe_sync(Path::new("/w/a.rs"), "x");
    assert!(
        t.unpublished().is_empty(),
        "same content — the cache stands"
    );
    t.observe_sync(Path::new("/w/a.rs"), "y");
    assert_eq!(t.unpublished().len(), 1, "changed content — awaiting again");
}

/// protects: answering an unobserved doc is a no-op, and the listing is
/// sorted (the tool prints a stable note). fails_when: ghost clears erase
/// real marks or the order churns.
#[test]
fn answering_an_unknown_doc_is_a_noop_and_the_listing_is_sorted() {
    let t = PublishTracker::default();
    t.mark_answered(Path::new("/w/ghost.rs"));
    assert!(t.unpublished().is_empty());
    t.observe_sync(Path::new("/w/b.rs"), "x");
    t.observe_sync(Path::new("/w/a.rs"), "x");
    assert_eq!(
        t.unpublished(),
        vec![PathBuf::from("/w/a.rs"), PathBuf::from("/w/b.rs")]
    );
}

/// protects: every server answer reaches the observer with its entries —
/// non-empty pushes, pull responses, and empty answers alike (the empty one
/// lets a product retract a stale notice). fails_when: the hook only sees a
/// count, only sees non-empty pushes, or runs before the cache/tracker
/// updated.
#[test]
fn store_diagnostics_notifies_the_hook_with_entries_and_empty_answers() {
    type Seen = Vec<(PathBuf, Vec<DiagnosticEntry>)>;
    let diagnostics: Arc<Mutex<HashMap<PathBuf, Vec<DiagnosticEntry>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let seen: Arc<Mutex<Seen>> = Arc::new(Mutex::new(Vec::new()));
    let seen_by_hook = Arc::clone(&seen);
    let hook: PublishHook = Arc::new(move |path, entries| {
        seen_by_hook
            .lock()
            .unwrap()
            .push((path.to_path_buf(), entries.to_vec()));
    });
    let slot = Mutex::new(Some(hook));
    let tracker = PublishTracker::default();
    let path = PathBuf::from("/w/a.rs");
    tracker.observe_sync(&path, "fn main() {}");
    let entry = DiagnosticEntry {
        severity: Severity::Error,
        line: 1,
        column: 1,
        message: "bad".into(),
        code: Some("E1".into()),
    };

    store_diagnostics(
        &diagnostics,
        &slot,
        &tracker,
        path.clone(),
        vec![entry.clone()],
    );
    assert!(tracker.unpublished().is_empty(), "the answer clears stale");
    assert_eq!(
        diagnostics.lock().unwrap().get(&path),
        Some(&vec![entry.clone()])
    );

    // An empty answer updates both the cache and the observer (retraction).
    store_diagnostics(&diagnostics, &slot, &tracker, path.clone(), vec![]);
    assert_eq!(
        diagnostics.lock().unwrap().get(&path),
        Some(&vec![]),
        "the cache is cleared"
    );
    assert_eq!(
        seen.lock().unwrap().clone(),
        vec![(path.clone(), vec![entry]), (path, vec![])],
    );
}
