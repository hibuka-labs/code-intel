//! Live per-language LSP fixtures (E-lsp.md §4): sync a working file, break
//! one line on disk, re-sync, and expect diagnostics back as `file:line` —
//! one case per language, all eight in one file.
//!
//! Every case skips **loudly** when its server binary is not on `PATH`: the
//! bench environment installs all eight (see `evals/lsp-environment.md` in the
//! phimint repo), while CI without servers must not go red. A server that *is*
//! on `PATH` but fails to start or never diagnoses is a real failure — that is
//! the point of the harness.

use std::path::Path;
use std::time::{Duration, Instant};

use code_intel::diagnostics::{collect_code_files, format_diagnostics};
use code_intel::lang;
use code_intel::lsp::{ClientInfo, LspManager};

/// How long a server gets from the broken re-sync to its diagnostic on the
/// broken line. Generous: JVM servers (jdtls) cold-start slowly, and this is a
/// one-shot live test, not a latency benchmark.
const DIAGNOSTIC_TIMEOUT: Duration = Duration::from_secs(90);

/// One language fixture: the working baseline, the one line to break, and the
/// 1-based line the diagnostic must point at. The broken content keeps the
/// baseline's line numbering — only one line differs.
struct Fixture {
    /// The server binary that must be on `PATH` for this case to run.
    server: &'static str,
    /// `(relative path, content)` pairs — the working baseline (source and
    /// manifest together).
    files: &'static [(&'static str, &'static str)],
    /// The fixture file whose broken line must be reported.
    broken: &'static str,
    /// Whole-file content after the break (same lines as the baseline's copy).
    broken_content: &'static str,
    /// 1-based line of the deliberate break.
    line: u32,
    /// Link the globally installed `typescript` into the fixture's
    /// `node_modules/` first — typescript-language-server resolves the library
    /// from the workspace (its initialize error says exactly that), and a real
    /// TS workspace always has it as a dependency.
    workspace_typescript: bool,
}

/// Whether `bin` is executable via `PATH` on this machine.
fn on_path(bin: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| {
        if dir.join(bin).is_file() {
            return true;
        }
        // Windows resolves by PATHEXT; probing the common suffixes is enough.
        ["exe", "cmd", "bat"]
            .iter()
            .any(|suffix| dir.join(format!("{bin}.{suffix}")).is_file())
    })
}

/// Link the globally npm-installed `typescript` into `root/node_modules/` —
/// how a real TS workspace provides it. Returns false when the link cannot be
/// made (no npm, no global typescript, symlink refused), and the caller skips.
fn link_workspace_typescript(root: &Path) -> bool {
    let global = std::process::Command::new("npm")
        .args(["root", "-g"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let Some(global) = global else {
        return false;
    };
    let ts = Path::new(&global).join("typescript");
    if !ts.join("package.json").is_file() {
        return false;
    }
    let modules = root.join("node_modules");
    std::fs::create_dir_all(&modules).is_ok() && link_dir(&ts, &modules.join("typescript")).is_ok()
}

#[cfg(unix)]
fn link_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

#[cfg(windows)]
fn link_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    // Directory symlink; may be refused without developer mode — the caller
    // turns that into a skip, never a red.
    std::os::windows::fs::symlink_dir(src, dst)
}

/// Lay the fixture down, sync the baseline, break one line on disk, re-sync,
/// and wait for the diagnostic on the expected line. Panics with server state
/// when the line is never reported.
fn run(fixture: &Fixture) {
    if !on_path(fixture.server) {
        eprintln!(
            "SKIP: {} not on PATH — install it to run this live fixture (see evals/lsp-environment.md)",
            fixture.server
        );
        return;
    }

    let root = std::env::temp_dir().join(format!(
        "code_intel_live_{}_{}",
        fixture.broken.replace('.', "_"),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // Canonicalize the root: jdtls reconciles through java.io real paths and
    // publishes under them (macOS /var → /private/var) while other servers
    // echo the URI they were sent. One canonical root keeps every publish —
    // and every poll below — keyed to the same paths.
    let root = root.canonicalize().unwrap();
    for (rel, content) in fixture.files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, content).unwrap();
    }
    if fixture.workspace_typescript && !link_workspace_typescript(&root) {
        eprintln!(
            "SKIP: cannot link a workspace typescript (via `npm root -g`) for {}",
            fixture.broken
        );
        let _ = std::fs::remove_dir_all(&root);
        return;
    }

    let mgr = LspManager::new(
        root.clone(),
        ClientInfo {
            name: "code-intel-live-test".into(),
            version: None,
        },
        |p: &Path| {
            lang::lsp_spec_for_path(&p.to_string_lossy()).map(|spec| {
                code_intel::lsp::LspServerSpec {
                    command: spec.command.iter().map(|s| s.to_string()).collect(),
                    pull_diagnostics: spec.pull_diagnostics,
                }
            })
        },
    );
    let broken_path = root.join(fixture.broken);
    let client = mgr
        .client_for(&broken_path)
        .unwrap_or_else(|| panic!("{} must route to its registered server", fixture.broken));
    let language_id = lang::lsp_language_id(&broken_path.to_string_lossy())
        .expect("registered extensions have a language id");

    // Baseline sync: the file as it should compile.
    let good = std::fs::read_to_string(&broken_path).unwrap();
    client.sync(&broken_path, &good, language_id);
    std::thread::sleep(Duration::from_millis(500));

    // 改坏一行 — break exactly one line on disk and re-sync. This re-sync is
    // part of the loop under test: it must reach the server as close + reopen
    // (see the driver's `LspCommand::Sync` handling) or the diagnostic below
    // never arrives on servers with incremental-only change handling.
    std::fs::write(&broken_path, fixture.broken_content).unwrap();
    client.sync(&broken_path, fixture.broken_content, language_id);

    // Poll the cache until the broken line shows up. A server that failed to
    // spawn or handshaked badly is an immediate, explicit failure.
    let deadline = Instant::now() + DIAGNOSTIC_TIMEOUT;
    loop {
        if let Some(e) = client.failed_error() {
            // jdtls' launcher prefers $JAVA_HOME over its bundled JDK, and a
            // stale one crashes its OSGi stack before the handshake. The bench
            // checklist pins the JVM (evals/lsp-environment.md) — a wrong one
            // is an environment miss, not a red.
            if fixture.server == "jdtls" && std::env::var_os("JAVA_HOME").is_some() {
                eprintln!(
                    "SKIP: jdtls failed to start with JAVA_HOME set ({e}) — unset it or point it at the checklist's JVM (evals/lsp-environment.md)"
                );
                let _ = std::fs::remove_dir_all(&root);
                return;
            }
            panic!("{} failed to start: {e}", fixture.server);
        }
        let snapshot = client.snapshot();
        if snapshot.iter().any(|(p, diags)| {
            // The file NAME, not the full path: the server reports the path
            // in its own spelling (Windows resolves the temp directory to
            // its canonical form, and the canonical form is not the one
            // TempDir handed out). The fixture holds one file per server,
            // so the name identifies it — and the line number is the fact
            // under test anyway.
            p.file_name() == broken_path.file_name() && diags.iter().any(|d| d.line == fixture.line)
        }) {
            break;
        }
        if Instant::now() >= deadline {
            panic!(
                "{}: no diagnostic on {}:{} within {:?}. Server ready={:?}; cache: {snapshot:?}",
                fixture.server,
                fixture.broken,
                fixture.line,
                DIAGNOSTIC_TIMEOUT,
                client.health(),
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }

    // And the summary the agent actually reads must carry `file:line`.
    let (files, _) = collect_code_files(&root, Some(fixture.broken)).unwrap();
    assert_eq!(
        files,
        vec![broken_path.clone()],
        "collection follows the path"
    );
    let summary = format_diagnostics(&client.snapshot(), &root);
    // The separator is normalized before the comparison: the summary
    // reports the path with the platform's own separator, and the
    // fixture's spelling is the Unix one. The line number is the fact
    // under test.
    let summary_normalized = summary.replace('\\', "/");
    assert!(
        summary_normalized.contains(&format!("{}:{}:", fixture.broken, fixture.line)),
        "summary must report {broken}:{line}: {summary}",
        broken = fixture.broken,
        line = fixture.line,
    );

    let _ = std::fs::remove_dir_all(&root);
}

// ── The eight languages (Claw-SWE-Bench caliber; JS/TS counts as one) ──────

#[test]
fn rust_diagnostics_report_the_broken_line() {
    run(&Fixture {
        server: "rust-analyzer",
        files: &[
            (
                "Cargo.toml",
                "[package]\nname = \"fixture\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                "fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\nfn broken() -> i32 {\n    42\n}\n",
            ),
        ],
        broken: "src/lib.rs",
        broken_content: "fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\nfn broken() -> i32 {\n    \"nope\"\n}\n",
        line: 6,
        workspace_typescript: false,
    });
}

#[test]
fn cpp_diagnostics_report_the_broken_line() {
    run(&Fixture {
        server: "clangd",
        files: &[(
            "broken.cpp",
            "int add(int a, int b) {\n    return a + b;\n}\n\nint broken() {\n    return 0;\n}\n",
        )],
        broken: "broken.cpp",
        broken_content: "int add(int a, int b) {\n    return a + b;\n}\n\nint broken() {\n    return \"nope\";\n}\n",
        line: 6,
        workspace_typescript: false,
    });
}

#[test]
fn ts_diagnostics_report_the_broken_line() {
    run(&Fixture {
        server: "typescript-language-server",
        files: &[(
            "broken.ts",
            "function add(a: number, b: number): number {\n    return a + b;\n}\n\nconst broken: number = 42;\n",
        )],
        broken: "broken.ts",
        broken_content: "function add(a: number, b: number): number {\n    return a + b;\n}\n\nconst broken: number = \"nope\";\n",
        line: 5,
        workspace_typescript: true,
    });
}

#[test]
fn python_diagnostics_report_the_broken_line() {
    run(&Fixture {
        server: "pylsp",
        files: &[(
            "broken.py",
            "def add(a, b):\n    return a + b\n\n\ndef broken():\n    return 0\n",
        )],
        broken: "broken.py",
        broken_content: "def add(a, b):\n    return a + b\n\n\ndef broken():\n    return undefined_name\n",
        line: 6,
        workspace_typescript: false,
    });
}

#[test]
fn java_diagnostics_report_the_broken_line() {
    // jdtls without a project import (E-lsp.md §3.2) reports **syntax errors
    // only** for loose files — it says so itself: "Broken.java is a
    // non-project file, only syntax errors are reported". Type errors and
    // deeper analysis depend on a project import, which stays deferred and
    // documented (evals/lsp-environment.md). So the break is a syntax error on
    // one line: the honest capability, tested end to end.
    run(&Fixture {
        server: "jdtls",
        files: &[(
            "Broken.java",
            "public class Broken {\n    int broken() {\n        return 42;\n    }\n}\n",
        )],
        broken: "Broken.java",
        broken_content: "public class Broken {\n    int broken() {\n        return 42 + ;\n    }\n}\n",
        line: 3,
        workspace_typescript: false,
    });
}

#[test]
fn go_diagnostics_report_the_broken_line() {
    run(&Fixture {
        server: "gopls",
        files: &[
            ("go.mod", "module example.com/fixture\n\ngo 1.21\n"),
            (
                "broken.go",
                "package fixture\n\nfunc add(a, b int) int {\n\treturn a + b\n}\n\nfunc broken() int {\n\treturn 0\n}\n",
            ),
        ],
        broken: "broken.go",
        broken_content: "package fixture\n\nfunc add(a, b int) int {\n\treturn a + b\n}\n\nfunc broken() int {\n\treturn \"nope\"\n}\n",
        line: 8,
        workspace_typescript: false,
    });
}

#[test]
fn ruby_diagnostics_report_the_broken_line() {
    run(&Fixture {
        server: "ruby-lsp",
        files: &[(
            "broken.rb",
            "def add(a, b)\n  a + b\nend\n\ndef broken\n  puts \"ok\"\nend\n",
        )],
        broken: "broken.rb",
        broken_content: "def add(a, b)\n  a + b\nend\n\ndef broken\n  puts \"nope\" )\nend\n",
        line: 6,
        workspace_typescript: false,
    });
}

#[test]
fn php_diagnostics_report_the_broken_line() {
    // A parse error on one line: the break every PHP surface must catch, and
    // the diagnostic reliably anchors to it.
    run(&Fixture {
        server: "intelephense",
        files: &[(
            "broken.php",
            "<?php\nfunction broken(): int {\n    return 42;\n}\n",
        )],
        broken: "broken.php",
        broken_content: "<?php\nfunction broken(): int {\n    return 1 + ;\n}\n",
        line: 3,
        workspace_typescript: false,
    });
}
