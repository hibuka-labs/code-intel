//! Syntax highlighting: tree-sitter highlight queries → token-kind spans.
//!
//! The grammar crates ship `highlights.scm`; this module runs those queries
//! and normalizes capture names into one small vocabulary (`"comment"`,
//! `"string"`, `"keyword.storage"`, …). One refinement sits on top of the
//! grammars: they tag every keyword the same, but a theme wants declarations
//! (`let`/`fn`/`const` …) bucketed apart from control flow and modifiers
//! (`match`/`mut` …) — so keywords are re-bucketed by their text per
//! language (`"keyword.storage"` vs `"keyword"`).
//!
//! Spans are byte ranges into `source`; overlapping captures resolve
//! first-wins (query order = precedence). No grammar for the path → empty.

use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, Mutex};

use tree_sitter::{Parser, Query, QueryCursor, StreamingIterator};

/// Extension → (grammar, highlight query). Sibling of `repomap`'s
/// `grammar_for` (language only) — the query text is highlight's own need.
fn grammar_kit(path: &str) -> Option<(tree_sitter::Language, &'static str)> {
    let ext = Path::new(path).extension()?.to_str()?;
    Some(match ext {
        "rs" => (
            tree_sitter_rust::LANGUAGE.into(),
            tree_sitter_rust::HIGHLIGHTS_QUERY,
        ),
        "java" => (
            tree_sitter_java::LANGUAGE.into(),
            tree_sitter_java::HIGHLIGHTS_QUERY,
        ),
        "ts" => (
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            tree_sitter_typescript::HIGHLIGHTS_QUERY,
        ),
        "tsx" => (
            tree_sitter_typescript::LANGUAGE_TSX.into(),
            tree_sitter_typescript::HIGHLIGHTS_QUERY,
        ),
        "js" | "jsx" | "mjs" | "cjs" => (
            tree_sitter_javascript::LANGUAGE.into(),
            tree_sitter_javascript::HIGHLIGHT_QUERY,
        ),
        "c" | "h" => (
            tree_sitter_c::LANGUAGE.into(),
            tree_sitter_c::HIGHLIGHT_QUERY,
        ),
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => (
            tree_sitter_cpp::LANGUAGE.into(),
            tree_sitter_cpp::HIGHLIGHT_QUERY,
        ),
        "py" => (
            tree_sitter_python::LANGUAGE.into(),
            tree_sitter_python::HIGHLIGHTS_QUERY,
        ),
        "go" => (
            tree_sitter_go::LANGUAGE.into(),
            tree_sitter_go::HIGHLIGHTS_QUERY,
        ),
        "rb" => (
            tree_sitter_ruby::LANGUAGE.into(),
            tree_sitter_ruby::HIGHLIGHTS_QUERY,
        ),
        "php" => (
            tree_sitter_php::LANGUAGE_PHP.into(),
            tree_sitter_php::HIGHLIGHTS_QUERY,
        ),
        _ => return None,
    })
}

/// A compiled kit: the grammar plus its highlight query.
type Kit = (tree_sitter::Language, Arc<Query>);

/// Cached `(language, query)` for a path's extension.
fn lang_kit(path: &str) -> Option<Kit> {
    static CACHE: Mutex<Option<HashMap<String, Kit>>> = Mutex::new(None);
    let ext = Path::new(path).extension()?.to_str()?.to_lowercase();
    let mut guard = CACHE.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    if let Some(hit) = map.get(&ext) {
        return Some(hit.clone());
    }
    let (language, text) = grammar_kit(path)?;
    let query = Query::new(&language, text).ok()?;
    let kit = (language, Arc::new(query));
    map.insert(ext, kit.clone());
    Some(kit)
}

/// The normalized highlight vocabulary. Plain `"keyword"` is the control /
/// modifier bucket; `"keyword.storage"` the declaration bucket.
pub const KINDS: [&str; 13] = [
    "comment",
    "string",
    "number",
    "constant",
    "keyword.storage",
    "keyword",
    "function",
    "type",
    "operator",
    "variable",
    "property",
    "attribute",
    "punctuation",
];

fn kind_id(kind: &str) -> u8 {
    KINDS
        .iter()
        .position(|k| *k == kind)
        .map(|i| i as u8 + 1)
        .unwrap_or(0)
}

fn id_kind(id: u8) -> &'static str {
    KINDS[(id - 1) as usize]
}

/// Split the grammar's single `keyword` bucket by text: declarations ride
/// `"keyword.storage"`, everything else stays `"keyword"`.
fn keyword_kind(ext: &str, text: &str) -> &'static str {
    let storage: &[&str] = match ext {
        "rs" => &[
            "let",
            "fn",
            "const",
            "static",
            "struct",
            "enum",
            "union",
            "trait",
            "impl",
            "mod",
            "use",
            "type",
            "pub",
            "extern",
            "crate",
            "macro_rules!",
        ],
        "py" => &["def", "class", "import", "from", "global", "nonlocal"],
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" => &[
            "function",
            "class",
            "const",
            "let",
            "var",
            "import",
            "export",
            "from",
            "interface",
            "type",
            "enum",
        ],
        "java" => &[
            "class",
            "interface",
            "enum",
            "record",
            "package",
            "import",
            "extends",
            "implements",
        ],
        "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => &[
            "struct",
            "enum",
            "union",
            "typedef",
            "static",
            "extern",
            "inline",
            "class",
            "namespace",
            "template",
            "typename",
            "using",
        ],
        "go" => &[
            "func",
            "type",
            "struct",
            "interface",
            "const",
            "var",
            "import",
            "package",
        ],
        "rb" => &["def", "class", "module"],
        "php" => &[
            "function",
            "class",
            "interface",
            "trait",
            "const",
            "namespace",
            "use",
        ],
        _ => &[],
    };
    if storage.contains(&text) {
        "keyword.storage"
    } else {
        "keyword"
    }
}

/// Capture name → normalized kind. `None` drops the capture (plain text).
///
/// Two text-side corrections on top of the capture names: literal numbers land
/// on `constant` in some grammars (they are literals, sure — but a theme wants
/// them in the number bucket), and a SCREAMING_CASE name is a constant
/// whatever the grammar's predicate said (the stock rust query's `@constant`
/// regex is broken upstream and misses them).
fn normalize(name: &str, text: &str, ext: &str) -> Option<&'static str> {
    if !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'.' || b == b'_')
    {
        return Some("number");
    }
    let head = name.split('.').next().unwrap_or("");
    let screaming = text.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && text
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if screaming
        && matches!(
            head,
            "type" | "variable" | "constructor" | "constant" | "property"
        )
    {
        return Some("constant");
    }
    Some(match head {
        "comment" => "comment",
        "string" | "character" | "escape" => "string",
        "number" | "float" | "integer" => "number",
        "constant" | "boolean" => "constant",
        "constructor" => "type",
        "function" | "method" => "function",
        "type" => "type",
        "attribute" | "tag" => "attribute",
        "operator" => "operator",
        "punctuation" | "bracket" | "delimiter" => "punctuation",
        "variable" | "property" | "parameter" | "label" => "variable",
        "keyword" | "conditional" | "repeat" | "storageclass" | "include" => {
            keyword_kind(ext, text)
        }
        _ => return None,
    })
}

/// Highlight `source` as the language `path` names. Returns sorted,
/// non-overlapping `(byte range, kind)` runs — `kind` is one of [`KINDS`].
/// Empty when the path has no grammar or the parse fails.
pub fn highlight(source: &str, path: &str) -> Vec<(Range<usize>, &'static str)> {
    let Some((language, query)) = lang_kit(path) else {
        return Vec::new();
    };
    let mut parser = Parser::new();
    if parser.set_language(&language).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let bytes = source.as_bytes();
    // Paint kind ids per byte; first capture wins (query order = precedence,
    // tree-sitter-highlight's rule — specific patterns come before catch-alls).
    let mut painted = vec![0u8; bytes.len()];
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(&query, tree.root_node(), bytes);
    while let Some(m) = matches.next() {
        for cap in m.captures {
            let name = query
                .capture_names()
                .get(cap.index as usize)
                .map(|s| s.as_ref())
                .unwrap_or("");
            let text = cap.node.utf8_text(bytes).unwrap_or("");
            if let Some(kind) = normalize(name, text, &ext) {
                let range = cap.node.byte_range();
                if range.end <= painted.len() {
                    for slot in &mut painted[range] {
                        if *slot == 0 {
                            *slot = kind_id(kind);
                        }
                    }
                }
            }
        }
    }
    // Painted bytes → merged runs.
    let mut out: Vec<(Range<usize>, &'static str)> = Vec::new();
    let mut start = 0usize;
    while start < painted.len() {
        let id = painted[start];
        let mut end = start + 1;
        while end < painted.len() && painted[end] == id {
            end += 1;
        }
        if id != 0 {
            out.push((start..end, id_kind(id)));
        }
        start = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_keywords_split_into_storage_and_keyword() {
        let spans = highlight("let mut x = 1;", "a.rs");
        let at = |t: &str| {
            let pos = "let mut x = 1;".find(t).unwrap();
            spans
                .iter()
                .find(|(r, _)| r.contains(&pos))
                .map(|(_, k)| *k)
        };
        assert_eq!(at("let"), Some("keyword.storage"), "declaration bucket");
        assert_eq!(at("mut"), Some("keyword"), "modifier bucket");
        assert_eq!(at("1"), Some("number"));
    }

    #[test]
    fn rust_comment_string_and_function_color() {
        let src = "// hi\nfn foo() { let s = \"x\"; }\n";
        let spans = highlight(src, "a.rs");
        let kind_of = |needle: &str| {
            let pos = src.find(needle).unwrap();
            spans
                .iter()
                .find(|(r, _)| r.contains(&pos))
                .map(|(_, k)| *k)
        };
        assert_eq!(kind_of("// hi"), Some("comment"));
        assert_eq!(kind_of("fn"), Some("keyword.storage"));
        assert_eq!(kind_of("foo"), Some("function"));
        assert_eq!(kind_of("\"x\""), Some("string"));
    }

    #[test]
    fn python_def_is_storage_and_return_is_keyword() {
        let src = "def f():\n    return 's'\n";
        let spans = highlight(src, "a.py");
        let kind_of = |needle: &str| {
            let pos = src.find(needle).unwrap();
            spans
                .iter()
                .find(|(r, _)| r.contains(&pos))
                .map(|(_, k)| *k)
        };
        assert_eq!(kind_of("def"), Some("keyword.storage"));
        assert_eq!(kind_of("return"), Some("keyword"));
        assert_eq!(kind_of("f("), Some("function"), "the call/name run");
    }

    #[test]
    fn screaming_const_names_read_as_constants() {
        let src = "const MAX_SIZE: usize = 8;";
        let spans = highlight(src, "a.rs");
        let pos = src.find("MAX_SIZE").unwrap();
        let kind = spans
            .iter()
            .find(|(r, _)| r.contains(&pos))
            .map(|(_, k)| *k);
        assert_eq!(kind, Some("constant"));
    }

    #[test]
    fn unknown_extension_is_plain() {
        assert!(highlight("hello", "a.unknownext").is_empty());
    }

    #[test]
    fn runs_are_sorted_and_disjoint() {
        let src = "fn a() { /* c */ let s = \"x\"; }\n";
        let spans = highlight(src, "a.rs");
        let mut end = 0;
        for (r, _) in &spans {
            assert!(r.start >= end, "runs must not overlap: {spans:?}");
            end = r.end;
        }
    }
}
