# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0] - 2026-12-26

### Added

- **Ten grammars join the repo map, with member descent and honest skips.**
  The map walks members as well as declarations, and a node it cannot read
  is reported as a skip rather than silently dropped.

- **Go, Ruby and PHP grammars join the repo map**, on top of the Rust,
  TypeScript, JavaScript, Python, Java and C/C++ set.

- **Tree-sitter syntax highlighting.** The grammars' shipped `highlights.scm`
  queries run and their captures normalize into a 13-kind vocabulary.
  Keywords re-bucket by text (a declaration's `keyword.storage` against a
  control or modifier's `keyword`) so a theme can color them apart; numbers
  and SCREAMING_CASE names normalize to their own kinds regardless of
  capture quirks (the stock rust query's `@constant` regex is broken
  upstream). First-capture-wins precedence, and a path with no grammar
  yields plain text.

## [0.3.0] - 2026-12-13

### Added
- `PublishHook` / `PublishTracker`: publishDiagnostics push hook, false-clean guard
- repomap consumes PublishTracker diagnostics


## [0.2.0] - 2026-12-04

### Added
- **The 8-language diagnostics matrix.** `LspServerSpec` gains
  `pull_diagnostics`: a server that speaks the pull protocol (the LSP
  `textDocument/diagnostic` request) is told so, and the client asks
  instead of waiting for the server to push. The default is `false`, so a
  server that never names it behaves exactly as before.

  The matrix's fixtures are the contract: the live fixture pins each
  language's own request and response shape, and the registry contract
  test pins what the registry promises about each server. A probe that
  builds a diagnostic request and the did-close notification are part of
  the public surface, so a caller can drive the protocol directly.

### Changed
- **The language layer carries each language's own quirks.** The per-language
  knowledge that used to live in the LSP module moved into `lang`, and the
  repository map takes the language's view rather than guessing.

## [0.1.4] - 2026-11-27

### Fixed
- **The diagnostics fixture names a path the platform actually has.** The test
  pinned a path that does not exist on every platform, so the fixture failed
  where the path was absent instead of testing the diagnostics.

## [0.1.3] - 2026-11-22

### Changed

- **Both walks now run in-process: no `rg` binary needed.** The repo map and
  the content search used to shell out to ripgrep (`rg --files`, `rg --json`).
  They now walk the tree with `ignore` and match with `regex` directly. A
  consumer that shipped the crate to a machine without ripgrep — a Windows
  box, a minimal container, a locked-down CI runner — got
  `No such file or directory (os error 2)` where the tool should have worked.
  The search also loses a 60 ms+ child process per call on Windows.
- The walk is unchanged in what it covers: `target/` and `node_modules/` stay
  out even in a bare directory with no `.gitignore`, files over 1 MB are
  skipped, and a NUL byte still marks a file binary (so UTF-16 and blobs
  produce no garbage hits).
- Results keep their `file:line: text` shape and their `/`-separated paths,
  so consumers that split on `/` are unaffected.

### Fixed

- The crate's own test suite no longer requires ripgrep on `PATH`. The
  prerequisite test asserted the opposite of the new contract and made the
  Windows and macOS CI runners fail for a binary the crate no longer calls.
- Formatting: the in-process walk landed unformatted.

## [0.1.2] - 2026-11-13

### Added

- `verify`: compiler output parsing — `error_count` / `warning_count` plus a
  truncated summary, with the parser chosen by the command (`rustc` / `tsc` /
  `javac` / `gcc`). **Advisory only**: the verdict for a verify run is the
  process exit code, never the parsed counts.
- `lang`: `LanguageSpec::verify_command` — the per-language default — and
  `verify_command_for`, the single-file lookup used for hints.
- `lang`: `resolve_verify_command` — the workspace's compile-level
  verification command, resolved with **zero configuration**: `.phimint.toml`
  → a slot the project already fills in (Cargo `[workspace]`, Gradle wrapper,
  `package.json` scripts, Makefile `check` target) → the language table. The
  answer carries the source it came from, so a reader can tell "it ran your
  build" from "it ran a guess". No human is asked to configure anything and
  no model is consulted — a command the model could pick is a green light it
  could mint. The table is anchored to a build manifest **in the workspace
  root**: a command derived from the source files present cannot be run at a
  root that offers no entry point to run it against.

## [0.1.0] - 2026-09-06

### Added

- `lang`: per-language registry (extensions, manifests, LSP server specs) with a
  bounded directory scan for language detection.
- `lsp` *(feature)*: hand-rolled multi-server LSP client for diagnostics —
  JSON-RPC framing, handshake, per-language process routing via an injected
  resolver, injected `ClientInfo`, and a `publishDiagnostics` cache. Fully
  synchronous (std threads + channels); spawns one process per server binary,
  shared across its languages.
- `diagnostics` *(feature `lsp`)*: `publishDiagnostics` cache → terse
  `file:line:col  code  message` summaries; workspace source-file collection.
- `repomap` *(feature)*: tree-sitter symbol extraction (hand-written precision
  extractor for Rust, generic extractor for Java/TS/JS/JSX/C/C++/Python) plus a
  Maven-aware module → package directory skeleton.
- `ripgrep`: `rg --json` wrapper for workspace content search.
- `walk`: shared user-path validation and `rg` glob excludes.
- `examples/diagnostics-demo`: live LSP diagnostics over an intentionally
  broken file (requires `rust-analyzer` on PATH).

[Unreleased]: https://github.com/hibuka-labs/code-intel/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/hibuka-labs/code-intel/releases/tag/v0.1.0
