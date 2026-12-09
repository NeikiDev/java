//! A rough look at Java source text, enough to tell where code is.
//!
//! The proxy's own completions look at files while they are being typed,
//! so nothing here parses Java: comments and literals are blanked out and
//! what is left is searched for braces, semicolons and words.

use std::ops::Range;

use serde_json::{json, Value};

const TEXT_BLOCK: &str = "\"\"\"";

/// The comments and the string and character literals of `text`.
pub fn hidden_regions(text: &str) -> Vec<Range<usize>> {
    let mut regions = Vec::new();
    let mut position = 0;
    while let Some(character) = text[position..].chars().next() {
        let hidden = hidden_length(&text[position..]);
        if hidden == 0 {
            position += character.len_utf8();
        } else {
            regions.push(position..position + hidden);
            position += hidden;
        }
    }
    regions
}

/// `text` with the `hidden` regions replaced by spaces. Offsets and line
/// breaks stay the same, so braces and semicolons that are left are real
/// code.
pub fn code_only(text: &str, hidden: &[Range<usize>]) -> String {
    let mut code = String::with_capacity(text.len());
    let mut position = 0;
    for region in hidden {
        code.push_str(&text[position..region.start]);
        for character in text[region.clone()].chars() {
            if character == '\n' {
                code.push('\n');
            } else {
                code.extend(std::iter::repeat_n(' ', character.len_utf8()));
            }
        }
        position = region.end;
    }
    code.push_str(&text[position..]);
    code
}

/// Whether `text` holds code: anything but white space and the comments and
/// literals [`code_only`] blanks out. Reads only up to the first code, so it
/// is cheap where [`hidden_regions`] would read the whole file.
///
/// For a `text` that starts outside a comment or literal, this is the same
/// as `!code_only(..)[start..].trim().is_empty()` on the whole file.
pub fn has_code(text: &str) -> bool {
    let mut rest = text;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return false;
        }
        match hidden_length(rest) {
            0 => return true,
            hidden => rest = &rest[hidden..],
        }
    }
}

/// The length of the comment or literal `rest` starts with, else 0.
fn hidden_length(rest: &str) -> usize {
    if rest.starts_with("//") {
        return rest.find('\n').unwrap_or(rest.len());
    }
    if let Some(comment) = rest.strip_prefix("/*") {
        return comment.find("*/").map_or(rest.len(), |end| end + 4);
    }
    if let Some(block) = text_block_length(rest) {
        return block;
    }
    match rest.chars().next() {
        Some(quote @ ('"' | '\'')) => literal_length(rest, quote),
        _ => 0,
    }
}

/// The length of the text block (`"""` to `"""`, over several lines) `rest`
/// starts with. `None` for one that is not closed: it is read like a string,
/// so the rest of the file stays code while the block is being typed.
fn text_block_length(rest: &str) -> Option<usize> {
    let content = rest.strip_prefix(TEXT_BLOCK)?;
    let mut escaped = false;
    for (index, character) in content.char_indices() {
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if content[index..].starts_with(TEXT_BLOCK) {
            return Some(index + 2 * TEXT_BLOCK.len());
        }
    }
    None
}

/// The length of the literal `rest` starts with. A literal that is still
/// being typed ends with its line.
fn literal_length(rest: &str, quote: char) -> usize {
    let mut escaped = false;
    for (index, character) in rest.char_indices().skip(1) {
        if character == '\n' {
            return index;
        }
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == quote {
            return index + 1;
        }
    }
    rest.len()
}

/// Whether `offset` is inside one of the `hidden` regions or at its end,
/// where typing still continues a line comment.
pub fn is_hidden_at(hidden: &[Range<usize>], offset: usize) -> bool {
    hidden
        .iter()
        .any(|region| region.start < offset && offset <= region.end)
}

pub fn is_identifier_character(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '_' | '$')
}

/// The end of the identifier at `offset` in `text`: `offset` itself when
/// none starts there.
pub fn identifier_end(text: &str, offset: usize) -> usize {
    text[offset..]
        .char_indices()
        .find(|&(_, character)| !is_identifier_character(character))
        .map_or(text.len(), |(index, _)| offset + index)
}

/// The identifier `text` ends with; empty when it ends with something else.
pub fn trailing_identifier(text: &str) -> &str {
    let start = text
        .rfind(|character: char| !is_identifier_character(character))
        .map_or(0, |index| {
            index + text[index..].chars().next().map_or(1, char::len_utf8)
        });
    &text[start..]
}

/// The offset after the last `;`, `{` or `}` of `code`.
pub fn after_last_boundary(code: &str) -> usize {
    code.rfind([';', '{', '}']).map_or(0, |index| index + 1)
}

/// The edit that imports those of `classes` the file does not import yet;
/// `None` when it imports them all.
pub fn imports_edit(text: &str, classes: &[&str]) -> Option<Value> {
    let is_missing = |class: &&&str| {
        let package = class.rsplit_once('.').map_or("", |(package, _)| package);
        let imported = [format!("import {class};"), format!("import {package}.*;")];
        !imported.iter().any(|import| text.contains(import))
    };
    let imports: String = classes
        .iter()
        .filter(is_missing)
        .map(|class| format!("import {class};\n"))
        .collect();
    if imports.is_empty() {
        return None;
    }
    let line_starting_with = |start: &str| text.lines().position(|line| line.starts_with(start));
    let (line, new_text) = match (
        line_starting_with("import "),
        line_starting_with("package "),
    ) {
        (Some(line), _) => (line, imports),
        (None, Some(line)) => (line + 1, format!("\n{imports}")),
        (None, None) => (0, format!("{imports}\n")),
    };
    let position = json!({ "line": line, "character": 0 });
    Some(json!({ "range": { "start": position, "end": position }, "newText": new_text }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::position;

    #[test]
    fn code_only_blanks_comments_and_literals_in_place() {
        let text = "a /* {\u{1F600}} */ \"x\\\"}\" // {\nb 'c' \"open\nd";
        let code = code_only(text, &hidden_regions(text));
        assert_eq!(code.len(), text.len());
        assert_eq!(code.matches('\n').count(), 2);
        let words: Vec<&str> = code.split_whitespace().collect();
        assert_eq!(words, ["a", "b", "d"]);
    }

    #[test]
    fn text_blocks_are_blanked_over_their_lines() {
        let text = "a \"\"\"\n  { \\\"\"\" \"x\" }\n  \"\"\" b \"\"\"\n{ c";
        let code = code_only(text, &hidden_regions(text));
        assert_eq!(code.len(), text.len());
        assert_eq!(code.matches('\n').count(), 3);
        // The second block is not closed: it ends with its line.
        let words: Vec<&str> = code.split_whitespace().collect();
        assert_eq!(words, ["a", "b", "{", "c"]);
    }

    #[test]
    fn has_code_agrees_with_the_whole_file_view() {
        let texts = [
            "package a;\n\nclass A {}\n",
            "package a;\n\ncla",
            "package a;\n\ncla // later\n/* more */\n",
            "x \"a}\" 'b' /* c */ // d\n  \t",
            "/* open comment",
            "a \"open literal\nb",
            "a \"\"\"\n }\n\"\"\" b \"\"\"\nc",
            "\u{1F600} y /* \u{1F600} */",
            "",
        ];
        for text in texts {
            let hidden = hidden_regions(text);
            let code = code_only(text, &hidden);
            for (offset, _) in text.char_indices().chain([(text.len(), ' ')]) {
                if is_hidden_at(&hidden, offset) {
                    continue;
                }
                assert_eq!(
                    has_code(&text[offset..]),
                    !code[offset..].trim().is_empty(),
                    "{text:?} at {offset}"
                );
            }
        }
    }

    #[test]
    fn hidden_text_includes_the_end_of_a_comment() {
        let text = "a // b\nc";
        let hidden = hidden_regions(text);
        assert!(!is_hidden_at(&hidden, 2));
        assert!(is_hidden_at(&hidden, 4));
        assert!(is_hidden_at(&hidden, 6));
        assert!(!is_hidden_at(&hidden, 8));
    }

    #[test]
    fn trailing_identifiers_stop_at_other_characters() {
        assert_eq!(trailing_identifier("List<Customer> findBy"), "findBy");
        assert_eq!(trailing_identifier("@inter"), "inter");
        assert_eq!(trailing_identifier("caf\u{e9}"), "caf\u{e9}");
        assert_eq!(trailing_identifier("a "), "");
    }

    #[test]
    fn imports_go_where_the_file_has_room() {
        let list = ["java.util.List"];
        assert_eq!(imports_edit("import java.util.*;\n", &list), None);
        assert_eq!(imports_edit("import java.util.List;\n", &list), None);
        let after_package = imports_edit("package a;\n\ninterface R {}", &list).unwrap();
        assert_eq!(after_package["range"]["start"], position(1, 0));
        assert_eq!(
            after_package["newText"],
            json!("\nimport java.util.List;\n")
        );
        let at_top = imports_edit("interface R {}", &list).unwrap();
        assert_eq!(at_top["range"]["start"], position(0, 0));
        assert_eq!(at_top["newText"], json!("import java.util.List;\n\n"));
    }

    #[test]
    fn several_imports_are_one_edit_without_those_already_there() {
        let text = "package a;\n\nimport java.util.Objects;\n";
        let classes = ["java.util.Objects", "java.util.Arrays", "java.util.List"];
        let edit = imports_edit(text, &classes).unwrap();
        assert_eq!(edit["range"]["start"], position(2, 0));
        assert_eq!(
            edit["newText"],
            json!("import java.util.Arrays;\nimport java.util.List;\n")
        );
    }
}
