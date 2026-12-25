//! Repository map: tree-sitter symbol index across languages.
//!
//! A terse structural map of the workspace: each source file, followed by the
//! symbols extracted from it (classes, functions, methods, fields, …) with their
//! line numbers. Two extractors:
//!
//! - **Rust** keeps a hand-written `item_signature` for precision (full `fn
//!   name(params) -> ret` / `impl X for Y` signatures), descending one level
//!   into `impl`/`trait`/`mod` bodies so methods show up under their header.
//! - **Every other registered language** (Java, TypeScript/JS, C, C++, Python,
//!   Go, Ruby, PHP) runs the generic extractor: a `name → declarator → type`
//!   field chain, node-kind substring classification, and a bounded one-level
//!   descent into class-like bodies (methods/fields). Rough by design — exact
//!   details are left to reading the file.
//!
//! The companion [`build_dir_tree`] is the whole-workspace tier: a module →
//! package skeleton (with Maven layout awareness) for when the per-file symbol
//! map is too large to fit a multi-module project.

use std::path::Path;

use crate::lang::language_for_path;
use crate::walk::{is_excluded, relative_path, validate_workspace_path};

const MAX_FILES: usize = 200;
const MAX_SYMBOLS_PER_FILE: usize = 100;
const MAX_OUTPUT_CHARS: usize = 6000;
/// Files above this size are skipped with a note (vendored/minified blobs are
/// parse cost without outline value).
const MAX_FILE_BYTES: usize = 512 * 1024;
/// Budget for the whole-workspace directory skeleton (larger than the per-file
/// symbol budget: a package tree is ~30 chars/line vs ~40 chars/symbol, and it
/// must list *every* module header without the alphabetical-slice bias that
/// truncation introduces).
const MAX_DIR_TREE_CHARS: usize = 9000;
/// How many levels of class-like nesting to descend for members. The top level
/// is depth 0; class bodies are depth 1 (their members), and we stop there.
const MAX_DEPTH: u8 = 1;

/// List source files of any registered language (workspace-relative, `/`-separated
/// paths, respects `.gitignore`), filtered to known extensions in Rust.
///
/// Walks in-process with `ignore` instead of shelling out to `rg --files`: the
/// tool has to work where ripgrep is not installed, and every child process
/// costs 60 ms+ on Windows. The filter mirrors the previous invocation —
/// `target/` and `node_modules/` at the top level stay out, and so do hidden
/// entries.
fn list_code_files(root: &Path, scope: &str) -> Result<Vec<String>, String> {
    let base = root.join(scope);
    let mut files: Vec<String> = Vec::new();
    for entry in ignore::WalkBuilder::new(&base).build() {
        // One unreadable directory must not abort the whole map: skip the entry.
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let rel = relative_path(root, entry.path());
        if is_excluded(&rel) {
            continue;
        }
        if language_for_path(&rel).is_some() {
            files.push(rel);
        }
    }
    files.sort();
    Ok(files)
}

/// The tree-sitter grammar for a source file, by extension.
fn grammar_for(path: &str) -> Option<tree_sitter::Language> {
    let ext = Path::new(path).extension()?.to_str()?;
    Some(match ext {
        "rs" => tree_sitter_rust::LANGUAGE.into(),
        "java" => tree_sitter_java::LANGUAGE.into(),
        "ts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        "js" | "jsx" | "mjs" | "cjs" => tree_sitter_javascript::LANGUAGE.into(),
        "c" | "h" => tree_sitter_c::LANGUAGE.into(),
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => tree_sitter_cpp::LANGUAGE.into(),
        "py" => tree_sitter_python::LANGUAGE.into(),
        "go" => tree_sitter_go::LANGUAGE.into(),
        "rb" => tree_sitter_ruby::LANGUAGE.into(),
        "php" => tree_sitter_php::LANGUAGE_PHP.into(),
        _ => return None,
    })
}

/// Byte-slice text of a node's span, or "" if not valid UTF-8 / absent.
fn node_text<'a>(node: tree_sitter::Node, source: &'a [u8]) -> &'a str {
    node.utf8_text(source).unwrap_or("")
}

/// Collapse a signature to one line (multi-line parameter lists would blow up
/// the one-symbol-per-line outline).
fn fold_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<&str>>().join(" ")
}

// ---------------------------------------------------------------------------
// Rust: hand-written precision extractor.
// ---------------------------------------------------------------------------

/// The identifier/type name of a Rust item (via the `name` or `type` field).
fn item_name(node: tree_sitter::Node, source: &[u8]) -> String {
    node.child_by_field_name("name")
        .or_else(|| node.child_by_field_name("type"))
        .map(|c| node_text(c, source).to_string())
        .unwrap_or_default()
}

/// Best-effort one-line signature for a top-level Rust item. Signatures are
/// intentionally rough — exact details are left to reading the file.
fn item_signature(node: tree_sitter::Node, source: &[u8]) -> Option<String> {
    let sig = match node.kind() {
        "function_item" | "function_signature_item" => {
            let params = node
                .child_by_field_name("parameters")
                .map(|c| node_text(c, source))
                .unwrap_or("");
            let ret = node
                .child_by_field_name("return_type")
                .map(|c| node_text(c, source))
                .unwrap_or("");
            // The `->` is not part of the return_type field — spell it out.
            let sig = if ret.is_empty() {
                format!("fn {}{}", item_name(node, source), params)
            } else {
                format!("fn {}{} -> {}", item_name(node, source), params, ret)
            };
            sig.trim().to_string()
        }
        "struct_item" => format!("struct {}", item_name(node, source)),
        "enum_item" => format!("enum {}", item_name(node, source)),
        "trait_item" => format!("trait {}", item_name(node, source)),
        "impl_item" => {
            let ty = node
                .child_by_field_name("type")
                .map(|c| node_text(c, source))
                .unwrap_or("");
            match node.child_by_field_name("trait") {
                Some(t) => format!("impl {} for {}", node_text(t, source), ty),
                None => format!("impl {ty}"),
            }
        }
        "mod_item" => format!("mod {}", item_name(node, source)),
        "type_item" => format!("type {}", item_name(node, source)),
        "const_item" => format!("const {}", item_name(node, source)),
        "static_item" => format!("static {}", item_name(node, source)),
        _ => return None,
    };
    Some(fold_ws(&sig))
}

fn is_item_kind(kind: &str) -> bool {
    matches!(
        kind,
        "function_item"
            | "function_signature_item"
            | "struct_item"
            | "enum_item"
            | "trait_item"
            | "impl_item"
            | "mod_item"
            | "type_item"
            | "const_item"
            | "static_item"
    )
}

/// Extract Rust symbols: top-level items plus one level of `impl`/`trait`/`mod`
/// bodies, so methods and trait members show up under their header (Rust's
/// members hide inside those blocks, unlike free items).
fn extract_rust_symbols(root_node: tree_sitter::Node, source: &[u8], symbols: &mut Vec<String>) {
    collect_rust_items(root_node, source, 0, symbols);
}

fn collect_rust_items(
    node: tree_sitter::Node,
    source: &[u8],
    depth: u8,
    symbols: &mut Vec<String>,
) {
    for i in 0..node.named_child_count() {
        if symbols.len() >= MAX_SYMBOLS_PER_FILE {
            return;
        }
        let Some(child) = node.named_child(i) else {
            continue;
        };
        if !is_item_kind(child.kind()) {
            continue;
        }
        if let Some(sig) = item_signature(child, source) {
            let line = child.start_position().row + 1;
            symbols.push(format!("  {sig}  (L{line})"));
        }
        if depth < MAX_DEPTH
            && matches!(child.kind(), "impl_item" | "trait_item" | "mod_item")
            && let Some(body) = child.child_by_field_name("body")
        {
            collect_rust_items(body, source, depth + 1, symbols);
        }
    }
}

// ---------------------------------------------------------------------------
// Generic extractor for every other registered language.
// ---------------------------------------------------------------------------

/// Resolve a declaration's name via the `name → declarator → type` field chain,
/// drilling one level into C++ `function_declarator`/`pointer_declarator`.
fn generic_name(node: tree_sitter::Node, source: &[u8]) -> String {
    for field in ["name", "declarator", "type"] {
        let Some(c) = node.child_by_field_name(field) else {
            continue;
        };
        if let Some(inner) = c
            .child_by_field_name("declarator")
            .or_else(|| c.child_by_field_name("name"))
        {
            let t = node_text(inner, source).trim().to_string();
            if !t.is_empty() {
                return t;
            }
        }
        let t = node_text(c, source).trim().to_string();
        if !t.is_empty() {
            return t;
        }
    }
    String::new()
}

/// Classify a node kind into a short label, or `None` for noise/irrelevant
/// nodes. Substring matching covers the cross-language naming divergence
/// (`struct_item` vs `struct_specifier` vs `struct_declaration`).
fn kind_label(kind: &str) -> Option<&'static str> {
    // Noise that substring-matches a label below but is not a declaration.
    if kind.contains("expression")
        || kind.contains("statement")
        || kind.contains("arrow")
        || kind.contains("lambda")
        || kind.contains("parameter")
        || kind.contains("argument")
        || kind.contains("variable")
        || kind.contains("lexical")
    {
        return None;
    }
    // Exact matches first: Go's `type_spec` is a declaration header, while
    // C's `type_specifier` is every builtin type and must stay unlabeled.
    if kind == "type_spec" {
        return Some("type");
    }
    // Order matters: `constructor` contains `struct` and starts with `const`.
    if kind.contains("constructor") {
        return Some("constructor");
    }
    if kind.starts_with("const") {
        return Some("const");
    }
    if kind.contains("interface") {
        return Some("interface");
    }
    if kind.contains("enum") {
        return Some("enum");
    }
    if kind.contains("trait") {
        return Some("trait");
    }
    if kind.contains("record") {
        return Some("record");
    }
    if kind.contains("namespace") {
        return Some("namespace");
    }
    if kind.contains("module") {
        return Some("module");
    }
    if kind.contains("struct") {
        return Some("struct");
    }
    if kind.contains("class") {
        return Some("class");
    }
    if kind.contains("method") {
        return Some("method");
    }
    if kind.contains("function") {
        return Some("fn");
    }
    if kind.contains("property") {
        return Some("field");
    }
    if kind.contains("field") {
        return Some("field");
    }
    if kind.contains("type_alias") {
        return Some("type");
    }
    if kind.contains("concept") {
        return Some("concept");
    }
    None
}

/// Kinds we descend *into* to list members, consuming one depth level.
fn is_class_body(kind: &str) -> bool {
    // `constructor` contains `struct` but is a member, not a body.
    if kind.contains("constructor") {
        return false;
    }
    // Go's `type_spec` is the class header of `type Foo struct { … }` — its
    // struct/interface body is transparent, so members land one level down.
    kind == "type_spec"
        || kind.contains("class")
        || kind.contains("struct")
        || kind.contains("interface")
        || kind.contains("namespace")
        || kind.contains("module")
        || kind.contains("record")
        || kind.contains("trait")
}

/// Transparent nodes we descend through *without* consuming a depth level:
/// - wrappers around a single declaration (TS `export_statement`, C++
///   `template_declaration`, Go `type_declaration`, PHP `property_declaration`
///   / `const_declaration`);
/// - body-list nodes that merely group a class/interface/enum's members
///   (`class_body`, C++ `field_declaration_list`, Ruby `body_statement`, Go
///   `struct_type`/`interface_type`, …). Members live one node deeper than the
///   declaration, so treating the body list as transparent keeps "one level of
///   class nesting" == one depth step.
fn is_transparent_wrapper(kind: &str) -> bool {
    matches!(
        kind,
        "export_statement"
            | "template_declaration"
            | "type_declaration"
            | "struct_type"
            | "interface_type"
            | "body_statement"
            | "property_declaration"
            | "const_declaration"
    ) || kind.ends_with("_body")
        || matches!(
            kind,
            "field_declaration_list" | "declaration_list" | "enumerator_list"
        )
}

/// Recursively collect symbols from a node's children.
fn extract_generic_symbols(
    node: tree_sitter::Node,
    source: &[u8],
    depth: u8,
    symbols: &mut Vec<String>,
) {
    for i in 0..node.named_child_count() {
        if symbols.len() >= MAX_SYMBOLS_PER_FILE {
            return;
        }
        let Some(child) = node.named_child(i) else {
            continue;
        };
        let kind = child.kind();

        // Body-list / wrapper nodes group members or wrap a declaration — and
        // some (`class_body`) also substring-match a label below, so check them
        // first and descend without consuming depth or classifying them.
        if is_transparent_wrapper(kind) {
            extract_generic_symbols(child, source, depth, symbols);
            continue;
        }

        if let Some(label) = kind_label(kind) {
            let name = fold_ws(&generic_name(child, source));
            if !name.is_empty() {
                let line = child.start_position().row + 1;
                symbols.push(format!("  {label} {name}  (L{line})"));
            }
            if is_class_body(kind) && depth < MAX_DEPTH {
                extract_generic_symbols(child, source, depth + 1, symbols);
            }
        }
    }
}

/// File extension (with dot), or `(none)`, for the skip ledger.
fn extension_of(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_else(|| "(none)".to_string())
}

/// One honest line for files the map could not show: which extensions had no
/// symbol grammar, and how many blew the size cap. `None` when nothing was
/// skipped — so an empty map never silently reads as "no code here". Kept
/// composable in isolation so the wording stays tested.
fn skip_note(
    skipped: &std::collections::BTreeMap<String, usize>,
    oversize: usize,
) -> Option<String> {
    if skipped.is_empty() && oversize == 0 {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    if !skipped.is_empty() {
        let list = skipped
            .iter()
            .map(|(ext, n)| format!("{ext} ({n})"))
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!("no symbol grammar for {list}"));
    }
    if oversize > 0 {
        parts.push(format!("{oversize} file(s) over the size cap"));
    }
    Some(format!("skipped: {}", parts.join("; ")))
}

/// Build the repo map as a compact string (sync, testable without a tool layer).
pub fn build_repo_map(root: &Path, scope: Option<&str>) -> Result<String, String> {
    let scope = match scope {
        Some(s) if !s.trim().is_empty() => validate_workspace_path(root, s)?,
        _ => ".".to_string(),
    };

    let files = list_code_files(root, &scope)?;
    if files.is_empty() {
        return Ok("(no source files found in workspace)".to_string());
    }

    let mut parser = tree_sitter::Parser::new();
    let mut out = String::new();
    let mut file_count = 0usize;
    // Honesty ledger: files the map could not show and why.
    let mut skipped: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut oversize = 0usize;

    for file in files.iter().take(MAX_FILES) {
        let Some(lang) = grammar_for(file) else {
            *skipped.entry(extension_of(file)).or_default() += 1;
            continue;
        };
        if let Err(e) = parser.set_language(&lang) {
            tracing::warn!(file = %file, error = %e, "repo_map: unsupported grammar");
            *skipped.entry(extension_of(file)).or_default() += 1;
            continue;
        }
        let source = match std::fs::read(root.join(file)) {
            Ok(s) => s,
            Err(_) => continue,
        };
        if source.len() > MAX_FILE_BYTES {
            oversize += 1;
            continue;
        }
        let tree = match parser.parse(&source, None) {
            Some(t) => t,
            None => continue,
        };

        let mut symbols: Vec<String> = Vec::new();
        if file.ends_with(".rs") {
            extract_rust_symbols(tree.root_node(), &source, &mut symbols);
        } else {
            extract_generic_symbols(tree.root_node(), &source, 0, &mut symbols);
        }
        if symbols.len() >= MAX_SYMBOLS_PER_FILE {
            symbols.push("  … (per-file symbol cap reached)".to_string());
        }

        if !symbols.is_empty() {
            if file_count > 0 {
                out.push('\n');
            }
            // The size rides with the outline: whole-file vs targeted reads is
            // decided from this call alone, no separate size pass. Text lines
            // (a trailing newline is not an extra line).
            let line_count = source.iter().filter(|&&b| b == b'\n').count()
                + usize::from(!source.ends_with(b"\n") && !source.is_empty());
            let unit = if line_count == 1 { "line" } else { "lines" };
            out.push_str(&format!("{file} ({line_count} {unit})\n"));
            out.push_str(&symbols.join("\n"));
            out.push('\n');
            file_count += 1;
        }

        // Char budget, same unit as the final cut below — a byte count would
        // stop early on multi-byte identifiers and skip the truncation marker.
        if out.chars().count() >= MAX_OUTPUT_CHARS {
            break;
        }
    }

    let note = skip_note(&skipped, oversize);
    if out.is_empty() {
        return Ok(match note {
            Some(n) => format!("(no symbols found)\n({n})\n"),
            None => "(no symbols found)".to_string(),
        });
    }

    let total = files.len();
    let result = format!("Repository map ({file_count} of {total} files shown):\n\n{out}");
    let mut result = if result.chars().count() > MAX_OUTPUT_CHARS {
        // Char-safe cut: a byte truncate can split a multi-byte character,
        // and the map carries identifiers verbatim.
        let mut cut: String = result.chars().take(MAX_OUTPUT_CHARS).collect();
        cut.push_str("\n...(truncated)\n");
        cut
    } else {
        result
    };
    if let Some(n) = note {
        result.push_str(&format!("({n})\n"));
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// Directory skeleton: the whole-workspace layout.
// ---------------------------------------------------------------------------

/// A node in the package tree: files directly in this dir plus subdirectories.
struct DirNode {
    count: usize,
    children: std::collections::BTreeMap<String, DirNode>,
}

impl DirNode {
    fn new() -> Self {
        DirNode {
            count: 0,
            children: std::collections::BTreeMap::new(),
        }
    }

    fn insert(&mut self, comps: &[String], count: usize) {
        let mut cur = self;
        for c in comps {
            cur = cur.children.entry(c.clone()).or_insert_with(DirNode::new);
        }
        cur.count += count;
    }

    fn render(&self, out: &mut String, name: &str, indent: usize) {
        let pad = "  ".repeat(indent);
        let count = if self.count > 0 {
            format!(" ({})", self.count)
        } else {
            String::new()
        };
        out.push_str(&format!("{pad}{name}/{count}\n"));
        for (cn, child) in &self.children {
            child.render(out, cn, indent + 1);
        }
    }
}

/// Split a workspace-relative source path into `(module, package-components)` by
/// locating the Maven `src/{main,test}/java` marker. `module` is the path up to
/// (but excluding) `src`; the package is the directory components after `java`,
/// minus the filename. `None` when the marker is absent (non-Maven layout).
fn split_module_package(path: &str) -> Option<(String, Vec<String>)> {
    let comps: Vec<&str> = path.split('/').collect();
    let si = comps.iter().position(|c| *c == "src")?;
    let ji = (si + 1..comps.len()).find(|&i| comps[i] == "java")?;
    if ji + 1 >= comps.len() {
        return None; // no filename component after `java`.
    }
    let module = comps[..si].join("/");
    let pkg = comps[ji + 1..comps.len() - 1]
        .iter()
        .map(|s| s.to_string())
        .collect();
    Some((module, pkg))
}

/// Number of leading components shared by every package path (the `com/x/y`
/// package root), so the tree isn't padded with it on every line.
fn common_prefix(dirs: &[&[String]]) -> usize {
    let Some(first) = dirs.first() else {
        return 0;
    };
    let mut n = 0;
    'outer: for i in 0..first.len() {
        for d in dirs.iter().skip(1) {
            if d.get(i) != Some(&first[i]) {
                break 'outer;
            }
        }
        n = i + 1;
    }
    n
}

/// Build a compact directory skeleton: module → package tree with per-package
/// file counts. This is the whole-workspace tier — the per-file symbol map is
/// too large to fit a multi-module project (see [`build_repo_map`]), so a bare
/// "orient" call gets the layout, and per-file symbols are fetched on demand via
/// a scoped `path`.
pub fn build_dir_tree(root: &Path, scope: Option<&str>) -> Result<String, String> {
    let scope = match scope {
        Some(s) if !s.trim().is_empty() => validate_workspace_path(root, s)?,
        _ => ".".to_string(),
    };

    let files = list_code_files(root, &scope)?;
    if files.is_empty() {
        return Ok("(no source files found in workspace)".to_string());
    }

    // Collect (module, package) per file, with a non-Maven fallback.
    let mut entries: Vec<(String, Vec<String>)> = Vec::new();
    let mut totals: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for f in &files {
        let (module, pkg) = split_module_package(f).unwrap_or_else(|| {
            let comps: Vec<&str> = f.split('/').collect();
            let module = comps
                .first()
                .map(|s| s.to_string())
                .unwrap_or_else(|| ".".to_string());
            // Package = directory components between the module and the
            // filename. A root-level file has none; `get` keeps that `1..0`
            // range from panicking the whole map.
            let pkg = comps
                .get(1..comps.len().saturating_sub(1))
                .unwrap_or(&[])
                .iter()
                .map(|s| s.to_string())
                .collect();
            (module, pkg)
        });
        *totals.entry(module.clone()).or_insert(0) += 1;
        entries.push((module, pkg));
    }

    // Strip the shared package root (e.g. `com/dooya/cloud`) for scannability.
    let pkgs: Vec<&[String]> = entries.iter().map(|(_, p)| p.as_slice()).collect();
    let strip = common_prefix(&pkgs);

    // Build one package tree per module.
    let mut modules: std::collections::BTreeMap<String, DirNode> =
        std::collections::BTreeMap::new();
    for (module, pkg) in entries {
        let node = modules.entry(module).or_insert_with(DirNode::new);
        node.insert(&pkg[strip.min(pkg.len())..], 1);
    }

    let mut out = String::new();
    for (module, node) in &modules {
        let total = totals.get(module).copied().unwrap_or(0);
        let unit = if total == 1 { "file" } else { "files" };
        out.push_str(&format!("{module}/  ({total} {unit})\n"));
        for (name, child) in &node.children {
            let mut subtree = String::new();
            child.render(&mut subtree, name, 1);
            out.push_str(&subtree);
        }
        out.push('\n');
    }

    let module_label = if modules.len() == 1 {
        "module"
    } else {
        "modules"
    };
    let file_label = if files.len() == 1 { "file" } else { "files" };
    let result = format!(
        "Repository layout ({} {module_label}, {} {file_label}):\n\n{out}",
        modules.len(),
        files.len()
    );
    if result.chars().count() > MAX_DIR_TREE_CHARS {
        let mut truncated: String = result.chars().take(MAX_DIR_TREE_CHARS).collect();
        truncated.push_str("\n...(truncated)\n");
        return Ok(truncated);
    }
    Ok(result)
}

#[cfg(test)]
#[path = "repomap_pure_tests.rs"]
mod pure_tests;
