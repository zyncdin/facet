//! A bundle or a minified build is code a tool wrote for a machine to run. Nobody reads it in
//! slices or edits it by symbol, and taking its thousands of one-letter names for references
//! to the repository's code costs minutes. Such a file is kept whole and holds no anchors.

use facet_cst::{looks_machine_written, parse_file};

/// Two thousand small functions, each ended by `end`.
fn functions(end: &str) -> String {
    (0..2000)
        .map(|n| format!("function f{n}(a,b){{return a+b+{n}}}{end}"))
        .collect()
}

#[test]
fn a_minified_script_is_kept_whole_and_holds_no_anchors() {
    let minified = functions(";");
    assert_eq!(minified.lines().count(), 1);
    assert!(minified.len() > 50_000);

    assert!(looks_machine_written(&minified));
    let parsed = parse_file("public/app.js", &minified).expect("parse");
    assert!(
        parsed.symbols.is_empty(),
        "{} symbols",
        parsed.symbols.len()
    );
    assert!(parsed.imports.is_empty());

    // The same code on lines of its own is code like any other.
    let written = functions("\n");
    assert!(!looks_machine_written(&written));
    let parsed = parse_file("src/app.js", &written).expect("parse");
    assert_eq!(parsed.symbols.len(), 2000);
}

#[test]
fn a_long_line_of_data_does_not_make_a_file_machine_written() {
    // An image in base64 on one line, in a file a person wrote.
    let image = "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo".repeat(2000);
    let source = format!(
        "export const IMAGE = \"{image}\";\n\nexport function draw(): string {{\n  return IMAGE;\n}}\n"
    );
    assert!(source.len() > 60_000);

    assert!(!looks_machine_written(&source));
    let parsed = parse_file("src/image.ts", &source).expect("parse");
    let names: Vec<&str> = parsed
        .symbols
        .iter()
        .map(|symbol| symbol.name.as_str())
        .collect();
    assert!(names.contains(&"draw"), "{names:?}");
}

#[test]
fn a_small_file_is_indexed_however_it_is_written() {
    // A few kilobytes on one long line, packed like a bundle: too small for indexing it to
    // cost anything, so it is indexed.
    let small = "function a(x){return x+1};function b(x){return a(x)*2};".repeat(60);
    assert_eq!(small.lines().count(), 1);
    assert!(small.len() > 3000 && small.len() < 16 * 1024);

    assert!(!looks_machine_written(&small));
    let parsed = parse_file("src/small.js", &small).expect("parse");
    assert!(!parsed.symbols.is_empty());
}

#[test]
fn a_minified_stylesheet_is_kept_whole_too() {
    // What a build wrote for a browser, as a bundle is: nobody edits it by rule.
    let minified: String = (0..4000)
        .map(|n| format!(".c{n}{{color:#fff;margin:{n}px;padding:0 {n}px}}"))
        .collect();
    assert_eq!(minified.lines().count(), 1);

    let parsed = parse_file("public/site.min.css", &minified).expect("parse");
    assert!(
        parsed.symbols.is_empty(),
        "{} symbols",
        parsed.symbols.len()
    );

    // The same rules as somebody would write them are a stylesheet like any other.
    let written: String = (0..4000)
        .map(|n| format!(".c{n} {{\n  color: #fff;\n  margin: {n}px;\n}}\n"))
        .collect();
    let parsed = parse_file("web/site.css", &written).expect("parse");
    assert_eq!(parsed.symbols.len(), 4000);
}

#[test]
fn only_what_a_browser_runs_is_looked_at() {
    // Rust that a macro or a tool wrote on one line is still Rust the compiler checks.
    let line = "pub fn f(a: u32) -> u32 { a + 1 } ".repeat(1500);
    assert!(looks_machine_written(&line));
    let parsed = parse_file("src/generated.rs", &line).expect("parse");
    assert!(!parsed.symbols.is_empty());
}
