//! Registry contract pins (E-lsp.md §4): adding a language must cost exactly
//! two edits — the `LANGUAGES` table and the `lsp_language_id` mapping — with
//! file collection and LSP process registration following automatically.
//!
//! Each test here is the assertion that one of the "automatic" seams really is
//! automatic: break the seam (register a row without an id mapping, without
//! collection, without a mergeable server binary) and the matching test goes
//! red.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use code_intel::diagnostics::{collect_code_files, format_diagnostics};
use code_intel::lang::{self, LANGUAGES};
use code_intel::lsp::{ClientInfo, LspManager, LspServerSpec};

/// A manager routed by the real registry (mirrors phimint's
/// `register_diagnostics` wiring): `lsp_spec_for_path` decides, argv is
/// rebuilt at runtime.
fn registry_manager(root: &Path) -> LspManager {
    LspManager::new(
        root.to_path_buf(),
        ClientInfo {
            name: "code-intel-contract-test".into(),
            version: None,
        },
        |p: &Path| {
            lang::lsp_spec_for_path(&p.to_string_lossy()).map(|spec| LspServerSpec {
                command: spec.command.iter().map(|s| s.to_string()).collect(),
                pull_diagnostics: spec.pull_diagnostics,
            })
        },
    )
}

/// An empty scratch directory under the temp dir.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn every_registered_extension_has_an_lsp_language_id() {
    // The second of the two edits: a row added without its `lsp_language_id`
    // arm registers the language but silently never syncs a document to its
    // server. That half-registration is exactly what this pins out.
    for spec in LANGUAGES {
        for ext in spec.extensions {
            let probe = format!("src/probe.{ext}");
            assert!(
                lang::lsp_language_id(&probe).is_some(),
                "extension .{ext} is registered but lsp_language_id has no arm for it"
            );
            assert!(
                lang::language_for_path(&probe).is_some(),
                "extension .{ext} must resolve in language_for_path"
            );
        }
    }
}

#[test]
fn every_language_with_an_lsp_spec_routes_every_extension_to_it() {
    for spec in LANGUAGES {
        let Some(lsp) = &spec.lsp else {
            continue;
        };
        assert!(
            !lsp.command.is_empty(),
            "LSP argv must not be empty: {:?}",
            spec.extensions
        );
        let binary = lsp.command[0];
        assert!(
            !binary.contains('/') && !binary.contains('\\'),
            "argv[0] must be a bare binary name (the process-merge key): {binary}"
        );
        for ext in spec.extensions {
            let probe = format!("src/probe.{ext}");
            let routed = lang::lsp_spec_for_path(&probe)
                .unwrap_or_else(|| panic!(".{ext} must route to its language's server"));
            assert_eq!(routed.command[0], binary, ".{ext} must route to {binary}");
        }
    }
}

#[test]
fn collect_code_files_follows_the_registry_for_every_extension() {
    // Collection auto-follows: `collect_code_files` filters through
    // `language_for_path`, so a registered extension is collected with no
    // second edit — and an unregistered one never leaks in.
    let root = scratch("code_intel_contract_collect");
    for spec in LANGUAGES {
        for ext in spec.extensions {
            std::fs::write(root.join(format!("sample.{ext}")), "// fixture\n").unwrap();
        }
    }
    std::fs::write(root.join("notes.md"), "not code\n").unwrap();

    let (files, _) = collect_code_files(&root, None).unwrap();
    for spec in LANGUAGES {
        for ext in spec.extensions {
            assert!(
                files
                    .iter()
                    .any(|f| f.extension().and_then(|e| e.to_str()) == Some(*ext)),
                ".{ext} files must be collected: {files:?}"
            );
        }
    }
    assert!(
        !files.iter().any(|f| f.ends_with("notes.md")),
        "non-code must not leak in: {files:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn client_for_merges_processes_by_server_binary() {
    // Registration auto-follows: languages whose spec shares argv[0] share one
    // server process (TS/JS → typescript-language-server, C/C++ → clangd).
    // The spawned binary may be absent on CI — the client degrades in
    // `health()` — but the *merge* is what this pins.
    let root = scratch("code_intel_contract_merge");
    let mgr = registry_manager(&root);

    let ts = mgr.client_for(Path::new("/tmp/a.ts")).unwrap();
    let js = mgr.client_for(Path::new("/tmp/b.js")).unwrap();
    assert!(
        Arc::ptr_eq(&ts, &js),
        "ts and js share typescript-language-server and must share one process"
    );

    let c = mgr.client_for(Path::new("/tmp/a.c")).unwrap();
    let cpp = mgr.client_for(Path::new("/tmp/b.cpp")).unwrap();
    assert!(
        Arc::ptr_eq(&c, &cpp),
        "c and cpp share clangd and must share one process"
    );

    let rs = mgr.client_for(Path::new("/tmp/a.rs")).unwrap();
    assert!(
        !Arc::ptr_eq(&ts, &rs),
        "different binaries must never merge into one process"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn pull_routing_is_registry_knowledge_and_shared_servers_agree() {
    // Feed style (push vs pull) is per-server knowledge and lives in the
    // table. Two rows sharing one process (ts/js → typescript-language-server,
    // c/cpp → clangd) must agree on it: `client_for` merges by argv[0] and
    // takes the first row's flag.
    for (i, a) in LANGUAGES.iter().enumerate() {
        let Some(la) = &a.lsp else { continue };
        for b in &LANGUAGES[i + 1..] {
            let Some(lb) = &b.lsp else { continue };
            if la.command[0] == lb.command[0] {
                assert_eq!(
                    la.pull_diagnostics, lb.pull_diagnostics,
                    "rows sharing server {} must agree on pull routing",
                    la.command[0]
                );
            }
        }
    }
    // ruby-lsp is the one pull-only server in the 8-language matrix. If this
    // list changes, change it deliberately — the flag decides whether asks go
    // out at all.
    let pull_only: Vec<&str> = LANGUAGES
        .iter()
        .filter_map(|l| l.lsp.as_ref())
        .filter(|s| s.pull_diagnostics)
        .map(|s| s.command[0])
        .collect();
    assert_eq!(pull_only, vec!["ruby-lsp"]);
}

#[test]
fn verify_honesty_no_lint_may_masquerade_as_a_compile_pass() {
    // Python / Ruby / PHP are interpreted or lint-only at the L2 question
    // ("does it compile"): their verify column must stay `None`, and a
    // workspace whose only manifest is theirs must resolve to no command at
    // all rather than to a lint dressed up as a green light.
    assert_eq!(lang::verify_command_for("a.py"), None);
    assert_eq!(lang::verify_command_for("a.rb"), None);
    assert_eq!(lang::verify_command_for("a.php"), None);
    // Go is the contrast case: `go build ./...` is a real compile pass.
    assert_eq!(lang::verify_command_for("a.go"), Some("go build ./..."));

    for (manifest, tag) in [
        ("Gemfile", "ruby"),
        ("composer.json", "php"),
        ("pyproject.toml", "python"),
    ] {
        let root = scratch(&format!("code_intel_contract_verify_{tag}"));
        std::fs::write(root.join(manifest), "# fixture\n").unwrap();
        assert_eq!(
            lang::table_verify_command(&root),
            None,
            "{tag}: lint must not be recorded as a compile pass"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    let root = scratch("code_intel_contract_verify_go");
    std::fs::write(root.join("go.mod"), "module example.com/x\n").unwrap();
    assert_eq!(lang::table_verify_command(&root), Some("go build ./..."));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_missing_server_binary_degrades_loudly_and_quietly() {
    // Graceful degradation pin: a registered server whose binary is not
    // installed must surface "unavailable" through `health()` and yield an
    // empty cache — never a panic and never a fake "no diagnostics".
    let root = scratch("code_intel_contract_degrade");
    let mgr = LspManager::new(
        root.to_path_buf(),
        ClientInfo {
            name: "code-intel-contract-test".into(),
            version: None,
        },
        |_: &Path| {
            Some(LspServerSpec {
                command: vec!["definitely-not-an-installed-lsp-server".to_string()],
                pull_diagnostics: false,
            })
        },
    );
    let client = mgr.client_for(Path::new("/tmp/a.rs")).unwrap();
    let err = client.health().expect_err("spawn failure must surface");
    assert!(err.contains("failed to spawn"), "{err}");
    assert!(client.snapshot().is_empty());
    // The formatter over an empty cache says "no diagnostics" — the tool layer
    // above it is what reports the outage, so nothing here may claim a pass.
    assert!(format_diagnostics(&[], &root).contains("no diagnostics"));

    let _ = std::fs::remove_dir_all(&root);
}
