//! `validate_and_parse` accepts and rejects exactly what `validate_syntax` does, and reads
//! what it accepts the way `parse_file` does.

use facet_core::AnchorScheme;
use facet_cst::{parse_file, validate_and_parse, validate_syntax};

fn selectors(path: &str, source: &str) -> Vec<String> {
    parse_file(path, source)
        .expect("parse")
        .symbols
        .iter()
        .map(|s| s.anchor.selector().to_owned())
        .collect()
}

fn checked_selectors(path: &str, source: &str) -> Vec<String> {
    validate_and_parse(path, AnchorScheme::from_path(path), source)
        .expect("valid")
        .expect("parsed")
        .symbols
        .iter()
        .map(|s| s.anchor.selector().to_owned())
        .collect()
}

#[test]
fn valid_sources_parse_as_parse_file_reads_them() {
    let cases = [
        (
            "src/lib.rs",
            "pub struct A;\nimpl A {\n    pub fn go(&self) {}\n}\n",
        ),
        (
            "app/models.py",
            "class Invoice:\n    def total(self):\n        return 1\n",
        ),
        (
            "pkg/svc.go",
            "package svc\n\nfunc Total() int { return 1 }\n",
        ),
        (
            "src/cart.ts",
            "export function total(): number { return 1; }\n",
        ),
    ];
    for (path, source) in cases {
        assert_eq!(
            checked_selectors(path, source),
            selectors(path, source),
            "{path}"
        );
    }
}

#[test]
fn invalid_sources_are_rejected_like_validate_syntax_rejects_them() {
    let cases = [
        ("src/lib.rs", "pub fn broken( {\n"),
        ("app/models.py", "def broken(:\n    return\n"),
        ("pkg/svc.go", "package svc\n\nfunc Broken( {\n"),
        ("src/cart.ts", "export function broken( {\n"),
    ];
    for (path, source) in cases {
        let scheme = AnchorScheme::from_path(path);
        assert!(validate_syntax(path, scheme, source).is_err(), "{path}");
        assert!(validate_and_parse(path, scheme, source).is_err(), "{path}");
    }
}
