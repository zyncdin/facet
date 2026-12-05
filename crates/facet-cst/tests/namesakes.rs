//! Symbols of one file that share a name are told apart by a number after it. However many
//! there are, each gets an anchor of its own, and numbering them takes no time worth noticing:
//! counting up from 2 for every one of thousands of namesakes took seconds, and past the
//! 1,024th it handed out an anchor that was already taken.

use facet_cst::parse_file;
use std::collections::HashSet;

#[test]
fn thousands_of_rules_with_one_selector_get_an_anchor_each() {
    let sheet: String = (0..3000)
        .map(|n| format!(".row {{\n  margin: {n}px;\n}}\n\n"))
        .collect();

    let parsed = parse_file("web/site.css", &sheet).expect("parse");

    let anchors: HashSet<String> = parsed
        .symbols
        .iter()
        .map(|symbol| symbol.anchor.to_string())
        .collect();
    assert_eq!(parsed.symbols.len(), 3000);
    assert_eq!(anchors.len(), 3000, "some rules share an anchor");
    // They are numbered in the order they stand in the file.
    assert_eq!(parsed.symbols[0].anchor.selector(), ".row");
    assert_eq!(parsed.symbols[1].anchor.selector(), ".row~2");
    assert_eq!(parsed.symbols[2999].anchor.selector(), ".row~3000");
}
