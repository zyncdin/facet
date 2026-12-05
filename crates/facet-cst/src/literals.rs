//! Which lines of a piece of code begin inside a literal that spans lines.
//!
//! Indenting or dedenting such a line changes what the literal says, so `get()` and
//! `putback()` leave it exactly as it is. A line taken for part of a literal by mistake only
//! keeps its indentation, while a literal that goes unnoticed is re-indented with the code
//! around it. So the scanners know comments and one-line strings well enough not to miss the
//! start of a literal, and no more of each language than that.

/// How a language writes the literals that can span lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LiteralSyntax {
    /// No literal is known to span lines.
    #[default]
    None,
    /// Rust: every string (`"…"`, `r#"…"#`).
    Rust,
    /// JavaScript and TypeScript: template literals (`` `…` ``).
    JavaScript,
    /// Python: triple-quoted strings.
    Python,
    /// Go: raw strings (`` `…` ``).
    Go,
    /// Java, Kotlin and Swift: text blocks (`"""…"""`).
    TextBlocks,
    /// C#: raw strings (`"""…"""`) and verbatim strings (`@"…"`).
    CSharp,
    /// C and C++: raw strings (`R"x(…)x"`).
    Cpp,
    /// Ruby, PHP, shells and HCL: here-documents (`<<~EOS … EOS`).
    HereDocs,
}

impl LiteralSyntax {
    /// The syntax of the file at `path`, told by its extension.
    #[must_use]
    pub fn of_path(path: &str) -> Self {
        let extension = path
            .rsplit_once('.')
            .map_or("", |(_, extension)| extension)
            .to_ascii_lowercase();
        match extension.as_str() {
            "rs" => Self::Rust,
            "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
            "py" => Self::Python,
            "go" => Self::Go,
            "java" | "kt" | "kts" | "swift" => Self::TextBlocks,
            "cs" => Self::CSharp,
            "c" | "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "h" => Self::Cpp,
            "rb" | "php" | "sh" | "bash" | "zsh" | "tf" | "tfvars" | "hcl" => Self::HereDocs,
            _ => Self::None,
        }
    }
}

/// For every line of `code` (as `split('\n')` yields them), whether it begins inside a literal
/// that spans lines. `code` itself starts outside any literal.
#[must_use]
pub fn lines_inside_literals(code: &str, syntax: LiteralSyntax) -> Vec<bool> {
    let bytes = code.as_bytes();
    let mut inside = vec![false; 1 + bytes.iter().filter(|&&byte| byte == b'\n').count()];
    match syntax {
        LiteralSyntax::None => {}
        LiteralSyntax::HereDocs => mark_here_documents(code, &mut inside),
        _ => {
            let mut line = 0;
            let mut at = 0;
            while at < bytes.len() {
                let (end, kind) = token(bytes, at, syntax);
                for &byte in &bytes[at..end] {
                    if byte == b'\n' {
                        line += 1;
                        inside[line] = kind == Kind::Literal;
                    }
                }
                at = end;
            }
        }
    }
    inside
}

/// `code` with every comment blanked and every literal filled with `_`, byte for byte and
/// with its line feeds kept: a search of what is left finds code only, at the same offsets.
#[must_use]
pub fn code_only(code: &str, syntax: LiteralSyntax) -> String {
    if matches!(syntax, LiteralSyntax::None | LiteralSyntax::HereDocs) {
        return code.to_owned();
    }
    let bytes = code.as_bytes();
    let mut masked = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let (end, kind) = token(bytes, at, syntax);
        let fill = match kind {
            Kind::Code => None,
            Kind::Comment => Some(b' '),
            Kind::Literal => Some(b'_'),
        };
        masked.extend(bytes[at..end].iter().map(|&byte| match fill {
            Some(fill) if byte != b'\n' => fill,
            _ => byte,
        }));
        at = end;
    }
    String::from_utf8(masked).unwrap_or_else(|_| code.to_owned())
}

/// What a token is, as far as indentation and searching care.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Code,
    Comment,
    Literal,
}

/// The token of `bytes` at `at`: where it ends and what it is. What is neither a comment nor
/// a literal is taken a byte (in Rust, a word) at a time.
fn token(bytes: &[u8], at: usize, syntax: LiteralSyntax) -> (usize, Kind) {
    let byte = bytes[at];
    let next = bytes.get(at + 1).copied();
    let plain = (at + 1, Kind::Code);
    let literal = |end: usize| (end, Kind::Literal);
    if syntax != LiteralSyntax::Python && byte == b'/' {
        match next {
            Some(b'/') => return (line_end(bytes, at), Kind::Comment),
            Some(b'*') => {
                let nests = syntax == LiteralSyntax::Rust;
                return (block_comment_end(bytes, at, nests), Kind::Comment);
            }
            _ => {}
        }
    }
    let long_quotes = |least: usize| Some(run_of(bytes, at, byte)).filter(|run| *run >= least);
    match (syntax, byte) {
        (LiteralSyntax::Rust, _) => rust_token(bytes, at),
        (LiteralSyntax::JavaScript, b'`') => literal(template_end(bytes, at)),
        (LiteralSyntax::Go, b'`') => literal(after(bytes, at + 1, b"`")),
        (LiteralSyntax::Python, b'#') => (line_end(bytes, at), Kind::Comment),
        (LiteralSyntax::Python, b'"' | b'\'') if long_quotes(3).is_some() => {
            literal(long_string_end(bytes, at, 3, true))
        }
        (LiteralSyntax::TextBlocks, b'"') if long_quotes(3).is_some() => {
            literal(long_string_end(bytes, at, 3, true))
        }
        (LiteralSyntax::CSharp, b'"') if long_quotes(3).is_some() => {
            let quotes = long_quotes(3).unwrap_or(3);
            literal(long_string_end(bytes, at, quotes, false))
        }
        (LiteralSyntax::CSharp, b'@' | b'$') => {
            verbatim_string_end(bytes, at).map_or(plain, literal)
        }
        (LiteralSyntax::Cpp, b'"') if at > 0 && bytes[at - 1] == b'R' => {
            let end = cpp_raw_string_end(bytes, at);
            literal(end.unwrap_or_else(|| quoted_end(bytes, at, true)))
        }
        (LiteralSyntax::None | LiteralSyntax::HereDocs, _) => plain,
        // A quoted string of one line still spans lines where a backslash ends a line.
        (_, b'"' | b'\'') => literal(quoted_end(bytes, at, true)),
        _ => plain,
    }
}

fn rust_token(bytes: &[u8], at: usize) -> (usize, Kind) {
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80;
    match bytes[at] {
        b'"' => (quoted_end(bytes, at, false), Kind::Literal),
        // A quote that closes no character is a lifetime or a label.
        b'\'' => match char_literal_end(bytes, at) {
            Some(end) => (end, Kind::Literal),
            None => (at + 1, Kind::Code),
        },
        byte if is_word(byte) => {
            let end = at + bytes[at..].iter().take_while(|&&b| is_word(b)).count();
            let raw_prefix = matches!(&bytes[at..end], b"r" | b"br" | b"cr");
            match raw_prefix.then(|| raw_string_end(bytes, end)).flatten() {
                Some(close) => (close, Kind::Literal),
                None => (end, Kind::Code),
            }
        }
        _ => (at + 1, Kind::Code),
    }
}

/// Past the Rust raw string whose hashes and opening quote start at `from`; `None` where no
/// quote follows the hashes (`r#type`).
fn raw_string_end(bytes: &[u8], from: usize) -> Option<usize> {
    let hashes = run_of(bytes, from, b'#');
    let open = from + hashes;
    if bytes.get(open) != Some(&b'"') {
        return None;
    }
    let close =
        (open + 1..bytes.len()).find(|&i| bytes[i] == b'"' && run_of(bytes, i + 1, b'#') >= hashes);
    Some(close.map_or(bytes.len(), |i| i + 1 + hashes))
}

/// Past the Rust character literal that starts at `at`; `None` for a lifetime or a label.
fn char_literal_end(bytes: &[u8], at: usize) -> Option<usize> {
    match *bytes.get(at + 1)? {
        b'\\' => {
            // The escaped character, then what is left of the escape, up to the quote.
            let rest = bytes.get(at + 3..)?;
            let close = rest.iter().take(10).position(|&byte| byte == b'\'')?;
            Some(at + 3 + close + 1)
        }
        b'\'' | b'\n' => None,
        lead => {
            let width = match lead {
                0..=0x7f => 1,
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                _ => 4,
            };
            let close = at + 1 + width;
            (bytes.get(close) == Some(&b'\'')).then_some(close + 1)
        }
    }
}

/// Past the JavaScript template literal that starts at `at`, its `${…}` expressions included.
fn template_end(bytes: &[u8], at: usize) -> usize {
    let mut i = at + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'`' => return i + 1,
            b'$' if bytes.get(i + 1) == Some(&b'{') => i = template_expression_end(bytes, i + 2),
            _ => i += 1,
        }
    }
    bytes.len()
}

/// Past the `}` that closes the template expression whose code starts at `from`.
fn template_expression_end(bytes: &[u8], from: usize) -> usize {
    let mut depth = 0usize;
    let mut i = from;
    while i < bytes.len() {
        match bytes[i] {
            b'}' if depth == 0 => return i + 1,
            b'}' => {
                depth -= 1;
                i += 1;
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            _ => i = token(bytes, i, LiteralSyntax::JavaScript).0,
        }
    }
    bytes.len()
}

/// Past the C# verbatim string whose prefix (`@"`, `$@"` or `@$"`) starts at `at`.
fn verbatim_string_end(bytes: &[u8], at: usize) -> Option<usize> {
    let open = match (bytes[at], bytes.get(at + 1)?, bytes.get(at + 2)) {
        (b'@', b'"', _) => at + 1,
        (b'@', b'$', Some(b'"')) | (b'$', b'@', Some(b'"')) => at + 2,
        _ => return None,
    };
    let mut i = open + 1;
    while i < bytes.len() {
        match (bytes[i], bytes.get(i + 1)) {
            // A doubled quote is a quote inside the string.
            (b'"', Some(b'"')) => i += 2,
            (b'"', _) => return Some(i + 1),
            _ => i += 1,
        }
    }
    Some(bytes.len())
}

/// Past the C++ raw string whose quote is at `at`: `R"x(` runs to `)x"`.
fn cpp_raw_string_end(bytes: &[u8], at: usize) -> Option<usize> {
    let delimiter_len = bytes[at + 1..]
        .iter()
        .take(17)
        .position(|&byte| byte == b'(')?;
    let delimiter = &bytes[at + 1..at + 1 + delimiter_len];
    let closing: Vec<u8> = [b")", delimiter, b"\""].concat();
    Some(after(bytes, at + 2 + delimiter_len, &closing))
}

/// Past the quoted string that starts at `at`. One that must close on its line ends at the
/// line's end when it does not.
fn quoted_end(bytes: &[u8], at: usize, one_line: bool) -> usize {
    let quote = bytes[at];
    let mut i = at + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'\n' if one_line => return i,
            byte if byte == quote => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// Past the string that `quotes` quotes open at `at` and as many close.
fn long_string_end(bytes: &[u8], at: usize, quotes: usize, escapes: bool) -> usize {
    let quote = bytes[at];
    let mut i = at + quotes;
    while i < bytes.len() {
        if escapes && bytes[i] == b'\\' {
            i += 2;
        } else if bytes[i] == quote && run_of(bytes, i, quote) >= quotes {
            return i + quotes;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

/// Past the block comment that starts at `at`.
fn block_comment_end(bytes: &[u8], at: usize, nests: bool) -> usize {
    let mut depth = 0usize;
    let mut i = at;
    while i + 1 < bytes.len() {
        match (bytes[i], bytes[i + 1]) {
            (b'/', b'*') if nests || depth == 0 => {
                depth += 1;
                i += 2;
            }
            (b'*', b'/') => {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    bytes.len()
}

/// How many times `byte` repeats from `from` on.
fn run_of(bytes: &[u8], from: usize, byte: u8) -> usize {
    bytes
        .get(from..)
        .map_or(0, |rest| rest.iter().take_while(|&&b| b == byte).count())
}

/// The end of the line `from` is on: its line feed, or the end of the text.
fn line_end(bytes: &[u8], from: usize) -> usize {
    bytes[from..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(bytes.len(), |found| from + found)
}

/// Past the next `needle` at or after `from`, or the end of the text where there is none.
fn after(bytes: &[u8], from: usize, needle: &[u8]) -> usize {
    bytes
        .get(from..)
        .and_then(|rest| rest.windows(needle.len()).position(|w| w == needle))
        .map_or(bytes.len(), |found| from + found + needle.len())
}

/// Marks the lines of here-documents, the line of the closing word included: where that word
/// stands is part of the syntax.
fn mark_here_documents(code: &str, inside: &mut [bool]) {
    let mut closing: Option<&str> = None;
    for (index, line) in code.split('\n').enumerate() {
        match closing {
            Some(word) => {
                inside[index] = true;
                if line.trim().trim_end_matches([';', ',', ')']) == word {
                    closing = None;
                }
            }
            None => closing = here_document_word(line),
        }
    }
}

/// The word that closes the here-document `line` opens, if it opens one.
fn here_document_word(line: &str) -> Option<&str> {
    let (_, rest) = line.split_once("<<")?;
    let rest = rest.strip_prefix('<').unwrap_or(rest);
    let rest = rest.trim_start_matches(['~', '-']);
    let spaced = rest.starts_with(' ');
    let rest = rest.trim_start().trim_start_matches(['\'', '"']);
    let word_len = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        .count();
    let word = &rest[..word_len];
    let named = word
        .bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_');
    // `a << b` shifts: after a space, only a word in capitals is taken to open a document.
    let capitals = !word.bytes().any(|byte| byte.is_ascii_lowercase());
    (named && (!spaced || capitals)).then_some(word)
}

#[cfg(test)]
mod tests {
    use super::{lines_inside_literals, LiteralSyntax};

    /// The lines of `code` that begin inside a literal, numbered from 1.
    fn inside(code: &str, syntax: LiteralSyntax) -> Vec<usize> {
        lines_inside_literals(code, syntax)
            .iter()
            .enumerate()
            .filter(|(_, inside)| **inside)
            .map(|(index, _)| index + 1)
            .collect()
    }

    #[test]
    fn the_syntax_is_told_by_the_file_extension() {
        assert_eq!(LiteralSyntax::of_path("src/lib.rs"), LiteralSyntax::Rust);
        assert_eq!(
            LiteralSyntax::of_path("web/App.TSX"),
            LiteralSyntax::JavaScript
        );
        assert_eq!(
            LiteralSyntax::of_path("tools/build.py"),
            LiteralSyntax::Python
        );
        assert_eq!(
            LiteralSyntax::of_path("infra/main.tf"),
            LiteralSyntax::HereDocs
        );
        assert_eq!(LiteralSyntax::of_path("docs/notes.md"), LiteralSyntax::None);
        assert_eq!(LiteralSyntax::of_path("Makefile"), LiteralSyntax::None);
    }

    #[test]
    fn rust_strings_of_every_kind_hold_the_lines_they_span() {
        let code = "let a = \"one\ntwo\";\nlet b = br#\"three \" quoted\nfour\"#;\nlet c = 5;";

        assert_eq!(inside(code, LiteralSyntax::Rust), [2, 4]);
    }

    #[test]
    fn rust_quotes_that_open_no_string_are_passed_over() {
        // A quote in a character, a comment, a lifetime or a raw identifier starts nothing.
        let code = "let q = '\"';\nlet e = '\\'';\n// don't \"\nfn f<'a>(x: &'a str) {}\n/* \" /* nested */ \" */\nlet r#type = 1;\nlet done = 1;";

        assert_eq!(inside(code, LiteralSyntax::Rust), Vec::<usize>::new());
    }

    #[test]
    fn javascript_templates_hold_their_lines_and_those_of_their_expressions() {
        let code =
            "const a = `one\ntwo ${f({ b: `x\ny` })}\nthree`\nconst c = \"it's\"\nconst d = 1";

        assert_eq!(inside(code, LiteralSyntax::JavaScript), [2, 3, 4]);
    }

    #[test]
    fn javascript_backticks_in_comments_and_one_line_strings_open_nothing() {
        // The string on line 4 is never closed: it ends with its line.
        let code = "// a ` in a comment\nconst a = 'a ` in a string'\n/* ` */\nconst b = \"don't\nconst c = 1";

        assert_eq!(inside(code, LiteralSyntax::JavaScript), Vec::<usize>::new());
    }

    #[test]
    fn a_backslash_at_the_end_of_a_line_carries_a_string_onto_the_next() {
        let code = "const a = 'one \\\ntwo'\nconst b = 1";

        assert_eq!(inside(code, LiteralSyntax::JavaScript), [2]);
    }

    #[test]
    fn python_triple_quoted_strings_hold_their_lines() {
        let code = "def f():\n    a = \"\"\"one\ntwo\n\"\"\"\n    b = 'it\\'s'  # \x27\x27\x27 opens nothing\n    return a";

        assert_eq!(inside(code, LiteralSyntax::Python), [3, 4]);
    }

    #[test]
    fn go_raw_strings_hold_their_lines() {
        let code = "q := `select\n1`\nx := \"a ` b\"\ny := 1";

        assert_eq!(inside(code, LiteralSyntax::Go), [2]);
    }

    #[test]
    fn text_blocks_hold_their_lines() {
        let code = "var q = \"\"\"\n    select\n    \"\"\";\nint x = 1;";

        assert_eq!(inside(code, LiteralSyntax::TextBlocks), [2, 3]);
    }

    #[test]
    fn c_sharp_verbatim_and_raw_strings_hold_their_lines() {
        let code = "var q = @\"a \"\"quoted\"\"\nb\";\nvar r = \"\"\"\"\nraw \"\"\" still\n\"\"\"\";\nvar x = 1;";

        assert_eq!(inside(code, LiteralSyntax::CSharp), [2, 4, 5]);
    }

    #[test]
    fn cpp_raw_strings_hold_their_lines() {
        let code = "auto q = R\"sql(select\n\")\" 1)sql\";\nint x = 1;";

        assert_eq!(inside(code, LiteralSyntax::Cpp), [2]);
    }

    #[test]
    fn here_documents_hold_their_lines_up_to_the_closing_word() {
        let ruby = "def q\n  sql = <<~SQL\n    select 1\n  SQL\n  x = 1 << n\n  x\nend";
        let shell = "cat << EOF\nhello\nEOF\necho done";
        let php = "$a = <<<'EOT'\ntext\nEOT;\n$b = 1;";

        assert_eq!(inside(ruby, LiteralSyntax::HereDocs), [3, 4]);
        assert_eq!(inside(shell, LiteralSyntax::HereDocs), [2, 3]);
        assert_eq!(inside(php, LiteralSyntax::HereDocs), [2, 3]);
    }

    #[test]
    fn a_syntax_without_such_literals_marks_no_line() {
        let code = "a = \"\"\"\nb\n\"\"\"";

        assert_eq!(inside(code, LiteralSyntax::None), Vec::<usize>::new());
    }

    #[test]
    fn code_only_blanks_comments_and_fills_literals_in_place() {
        let code = "run(\"a, b\"); // then execute()\nlet s = r#\"x.execute()\"#;\nlet c = '(';";

        let masked = super::code_only(code, LiteralSyntax::Rust);

        assert_eq!(
            masked,
            format!(
                "run(______); {}\nlet s = {};\nlet c = ___;",
                " ".repeat(17),
                "_".repeat(16)
            )
        );
        assert_eq!(super::code_only(code, LiteralSyntax::None), code);
    }
}
