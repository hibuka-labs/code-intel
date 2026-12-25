//! Behavioral suite for the repo map: what the outline must show (and what it
//! must say when it cannot show something). Exercised through the public
//! `build_repo_map` / `build_dir_tree` API only.

use code_intel::repomap::{build_dir_tree, build_repo_map};

fn crate_root() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Create a temp dir holding `name: content` files, run the map, clean up.
fn map_of_temp_files(tag: &str, files: &[(&str, &str)]) -> String {
    let root = std::env::temp_dir().join(format!("code_intel_repomap_{tag}_test"));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    for (name, content) in files {
        std::fs::write(root.join(name), content).unwrap();
    }
    let map = build_repo_map(&root, None).unwrap();
    let _ = std::fs::remove_dir_all(&root);
    map
}

#[test]
fn build_repo_map_extracts_known_symbols() {
    // Negative assertion on the whole src/ map: exclusions survive any
    // truncation.
    let full = build_repo_map(&crate_root(), Some("src")).unwrap();
    assert!(
        !full.contains("target/"),
        "must not map build output:\n{full}"
    );

    // Positive assertions ride a single-file scope, self-referentially on
    // the crate's own source. A whole-subdirectory map is subject to the
    // MAX_OUTPUT_CHARS truncation budget, which silently drops the
    // alphabetically later files as the crate grows — asserting on that is
    // asserting truncation order, not extraction.
    let map = build_repo_map(&crate_root(), Some("src/repomap.rs")).unwrap();
    assert!(map.contains("repomap.rs"), "should list repomap.rs:\n{map}");
    assert!(
        map.contains("fn build_repo_map"),
        "should extract fn signature:\n{map}"
    );

    let map = build_repo_map(&crate_root(), Some("src/ripgrep.rs")).unwrap();
    assert!(
        map.contains("fn search"),
        "should extract fn signature:\n{map}"
    );
}

#[test]
fn build_repo_map_scopes_to_subdir() {
    // A fixture, not the crate's own src/: scoping is the behavior under
    // test, and the self-map's truncation order is not.
    let root = std::env::temp_dir().join("code_intel_repomap_scope_test");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("core")).unwrap();
    std::fs::create_dir_all(root.join("app")).unwrap();
    std::fs::write(root.join("core/engine.rs"), "fn tick() {}\n").unwrap();
    std::fs::write(root.join("app/view.rs"), "fn render() {}\n").unwrap();

    let map = build_repo_map(&root, Some("core")).unwrap();
    assert!(
        map.contains("engine.rs"),
        "scoped map must list core/engine.rs:\n{map}"
    );
    assert!(
        !map.contains("view.rs"),
        "scoped map must not list app/view.rs:\n{map}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn build_repo_map_reports_line_counts_on_the_file_header() {
    // The size rides with the outline, so "whole file or targeted reads" is
    // decided from this call alone. A trailing newline is not a line.
    let map = map_of_temp_files(
        "sizes",
        &[(
            "Foo.java",
            "class Foo {\n  int bar(int x) { return x; }\n}\n",
        )],
    );
    assert!(
        map.contains("Foo.java (3 lines)"),
        "header must carry the size:\n{map}"
    );
}

#[test]
fn build_repo_map_counts_text_lines_not_newlines() {
    // 3 text lines, only 2 newline bytes: the count must be the lines.
    let map = map_of_temp_files("sizes_no_nl", &[("Bar.java", "class Foo {\n  int x;\n}")]);
    assert!(
        map.contains("Bar.java (3 lines)"),
        "no trailing newline must not cost a line:\n{map}"
    );
}

#[test]
fn build_repo_map_reports_shown_of_total_files() {
    let map = map_of_temp_files("shown_of_total", &[("One.java", "class One {}\n")]);
    assert!(
        map.contains("(1 of 1 files shown)"),
        "header must say shown of total:\n{map}"
    );
}

#[test]
fn build_repo_map_extracts_java_symbols() {
    let map = map_of_temp_files(
        "java",
        &[(
            "Foo.java",
            "class Foo {\n  int bar(int x) { return x; }\n  private String name;\n}\n",
        )],
    );
    assert!(map.contains("Foo.java"), "{map}");
    assert!(map.contains("class Foo"), "{map}");
    assert!(map.contains("method bar"), "{map}");
    assert!(map.contains("field name"), "{map}");
}

#[test]
fn build_repo_map_extracts_ts_symbols() {
    let map = map_of_temp_files(
        "ts",
        &[(
            "a.ts",
            "export class Widget {\n  render(): void {}\n  private id: number;\n}\n",
        )],
    );
    assert!(map.contains("a.ts"), "{map}");
    assert!(map.contains("class Widget"), "{map}");
    assert!(map.contains("method render"), "{map}");
}

#[test]
fn build_repo_map_extracts_cpp_symbols() {
    let map = map_of_temp_files(
        "cpp",
        &[(
            "b.cpp",
            "class Shape {\npublic:\n  int area();\n};\nint global_fn(int x) { return x; }\n",
        )],
    );
    assert!(map.contains("b.cpp"), "{map}");
    assert!(map.contains("class Shape"), "{map}");
    assert!(map.contains("fn global_fn"), "{map}");
}

#[test]
fn build_repo_map_extracts_python_symbols() {
    let map = map_of_temp_files(
        "python",
        &[(
            "test.py",
            "class MyClass:\n    def __init__(self, name):\n        self.name = name\n    \n    def greet(self):\n        return f\"Hello, {self.name}!\"\n\ndef helper_function():\n    return 42\n\nCONSTANT = \"test\"\n",
        )],
    );
    assert!(map.contains("test.py"), "{map}");
    assert!(map.contains("class MyClass"), "{map}");
    assert!(map.contains("fn helper_function"), "{map}");
}

#[test]
fn build_repo_map_lists_rust_impl_trait_and_mod_members() {
    // Rust members hide inside impl/trait/mod bodies — the outline must come
    // out one level deep, like class members in the generic extractor.
    let map = map_of_temp_files(
        "rust_members",
        &[(
            "lib.rs",
            "pub struct Widget;\n\
             impl Widget {\n    fn render(&self) {}\n}\n\
             trait Shape {\n    fn area(&self);\n}\n\
             mod tests {\n    fn helper() {}\n}\n",
        )],
    );
    assert!(map.contains("struct Widget"), "{map}");
    assert!(map.contains("impl Widget"), "{map}");
    assert!(map.contains("fn render"), "impl members must show:\n{map}");
    assert!(map.contains("fn area"), "trait members must show:\n{map}");
    assert!(map.contains("fn helper"), "mod members must show:\n{map}");
}

#[test]
fn build_repo_map_drops_use_noise() {
    // Imports are not definitions: the outline stays definitions-only.
    let map = map_of_temp_files(
        "use_noise",
        &[(
            "a.rs",
            "use std::sync::Arc;\nuse phi_agent::Tool;\nfn go() {}\n",
        )],
    );
    assert!(map.contains("fn go"), "{map}");
    assert!(
        !map.contains("use "),
        "imports must not eat the budget:\n{map}"
    );
}

#[test]
fn build_repo_map_folds_multiline_signatures_to_one_line() {
    let map = map_of_temp_files(
        "fold_sig",
        &[(
            "b.rs",
            "fn launch_with(\n    platform: u8,\n    disabled: bool,\n) -> u8 {\n    0\n}\n",
        )],
    );
    assert!(
        map.contains("fn launch_with( platform: u8, disabled: bool, ) -> u8"),
        "one symbol is one line:\n{map}"
    );
}

#[test]
fn build_repo_map_marks_the_per_file_symbol_cap() {
    let body: String = (0..105).map(|i| format!("fn f{i}() {{}}\n")).collect();
    let map = map_of_temp_files("cap", &[("big.rs", &body)]);
    assert!(map.contains("fn f0"), "{map}");
    assert!(
        map.contains("per-file symbol cap"),
        "cap must be visible:\n{map}"
    );
    assert!(
        !map.contains("fn f104"),
        "symbols past the cap must not appear:\n{map}"
    );
}

#[test]
fn build_repo_map_extracts_go_symbols() {
    let map = map_of_temp_files(
        "go",
        &[(
            "m.go",
            "package m\n\
             type Foo struct {\n  A int\n  b string\n}\n\
             type Bar interface {\n  M(x int) error\n}\n\
             type T int\n\
             const C = 1\n\
             func f() {}\n\
             func (r *Foo) Method() {}\n",
        )],
    );
    assert!(map.contains("type Foo"), "{map}");
    assert!(map.contains("field A"), "{map}");
    assert!(map.contains("type Bar"), "{map}");
    assert!(map.contains("method M"), "{map}");
    assert!(map.contains("type T"), "{map}");
    assert!(map.contains("const C"), "{map}");
    assert!(map.contains("fn f"), "{map}");
    assert!(map.contains("method Method"), "{map}");
}

#[test]
fn build_repo_map_extracts_ruby_symbols() {
    let map = map_of_temp_files(
        "ruby",
        &[(
            "m.rb",
            "class Foo\n  def bar(a)\n  end\n  def self.baz\n  end\nend\n\
             module M\n  def qux\n  end\nend\n",
        )],
    );
    assert!(map.contains("class Foo"), "{map}");
    assert!(map.contains("method bar"), "{map}");
    assert!(map.contains("method baz"), "{map}");
    assert!(map.contains("module M"), "{map}");
    assert!(map.contains("method qux"), "{map}");
}

#[test]
fn build_repo_map_extracts_php_symbols() {
    let map = map_of_temp_files(
        "php",
        &[(
            "m.php",
            "<?php\n\
             class Foo {\n  const C = 1;\n  private $x;\n  public function bar() {}\n}\n\
             interface I { public function m(); }\n\
             function global_fn() {}\n",
        )],
    );
    assert!(map.contains("class Foo"), "{map}");
    assert!(map.contains("method bar"), "{map}");
    assert!(map.contains("field"), "properties must show:\n{map}");
    assert!(map.contains("interface I"), "{map}");
    assert!(map.contains("method m"), "{map}");
    assert!(map.contains("fn global_fn"), "{map}");
}

#[test]
fn build_repo_map_notes_skips_instead_of_reading_as_empty() {
    // An oversized file is skipped with a reason; a workspace of nothing but
    // skips must say so rather than "(no symbols found)" alone.
    let root = std::env::temp_dir().join("code_intel_repomap_oversize_test");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("big.rs"), "z".repeat(600 * 1024)).unwrap();
    std::fs::write(root.join("small.rs"), "fn ok() {}\n").unwrap();

    let map = build_repo_map(&root, None).unwrap();
    assert!(map.contains("fn ok"), "{map}");
    assert!(
        map.contains("over the size cap"),
        "skip must be visible:\n{map}"
    );
    assert!(
        !map.contains("big.rs"),
        "skipped file must not be listed:\n{map}"
    );

    std::fs::remove_file(root.join("small.rs")).unwrap();
    let map = build_repo_map(&root, None).unwrap();
    assert!(map.contains("(no symbols found)"), "{map}");
    assert!(
        map.contains("over the size cap"),
        "empty must explain itself:\n{map}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn build_repo_map_truncates_on_char_boundaries() {
    // CJK identifiers across the budget: the cut must land on a char boundary
    // (a byte truncate panics mid-character) and mark itself.
    let body: String = (0..100)
        .map(|i| format!("def 中文函数{i}(): pass\n"))
        .collect();
    let files: Vec<(String, &String)> = (0..4).map(|i| (format!("f{i}.py"), &body)).collect();
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(n, c)| (n.as_str(), c.as_str()))
        .collect();
    let map = map_of_temp_files("cjk_truncate", &refs);
    assert!(
        map.contains("...(truncated)"),
        "overflow must mark itself:\n{map}"
    );
    assert!(map.ends_with("...(truncated)\n"), "{map}");
}

#[test]
fn build_dir_tree_lists_modules_packages_and_strips_prefix() {
    let root = std::env::temp_dir().join("code_intel_dirtree_test");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("app/src/main/java/com/x/controller")).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/java/com/x/repo")).unwrap();
    std::fs::create_dir_all(root.join("client/src/main/java/com/x/io")).unwrap();
    std::fs::write(
        root.join("app/src/main/java/com/x/controller/Foo.java"),
        "class Foo {}",
    )
    .unwrap();
    std::fs::write(
        root.join("app/src/main/java/com/x/controller/Bar.java"),
        "class Bar {}",
    )
    .unwrap();
    std::fs::write(
        root.join("app/src/main/java/com/x/repo/Baz.java"),
        "class Baz {}",
    )
    .unwrap();
    std::fs::write(
        root.join("client/src/main/java/com/x/io/Qux.java"),
        "class Qux {}",
    )
    .unwrap();

    let tree = build_dir_tree(&root, None).unwrap();
    assert!(tree.contains("app/  (3 files)"), "{tree}");
    assert!(tree.contains("client/  (1 file)"), "{tree}");
    assert!(tree.contains("controller/ (2)"), "{tree}");
    assert!(tree.contains("repo/ (1)"), "{tree}");
    assert!(tree.contains("io/ (1)"), "{tree}");
    assert!(
        !tree.contains("com/x"),
        "common package prefix should be stripped:\n{tree}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn build_dir_tree_survives_root_level_source_files() {
    // A workspace-root file has no directory components: its package slice
    // is empty, never `1..0` (which panics the whole map). Live incident: a
    // bare `RepoMap` on a Vite project died on its vite.config.ts.
    let root = std::env::temp_dir().join("code_intel_dirtree_root_file_test");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src/services")).unwrap();
    std::fs::write(root.join("vite.config.ts"), "export default {};\n").unwrap();
    std::fs::write(
        root.join("src/services/request.ts"),
        "export const x = 1;\n",
    )
    .unwrap();

    let tree = build_dir_tree(&root, None).unwrap();
    assert!(tree.contains("src/  (1 file)"), "{tree}");
    assert!(tree.contains("vite.config.ts"), "{tree}");

    let _ = std::fs::remove_dir_all(&root);
}
