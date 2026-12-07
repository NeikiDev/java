//! Templates for a new Java file: type `class`, `interface`, `record` or
//! `enum` in an empty file and get the declaration with the package of the
//! folder and the name of the file.
//!
//! intellij-server completes only the keyword there, but it can fill in a
//! file template (`interpolateFileTemplate`, which the VS Code extension
//! runs when a file is created). The proxy offers the templates as snippet
//! completions wherever a file holds nothing but the typed word, apart from
//! comments, a `package` statement and imports.

use std::{io::Write, time::Duration};

use serde_json::{json, Value};

use crate::{
    documents::{offset_at, TypedRange},
    java_files::{own_item, SNIPPET},
    java_source::{code_only, has_code, hidden_regions, is_hidden_at, trailing_identifier},
    lsp_warn,
};
use proxy_common::side_channel::LspChannel;

const TEMPLATE_COMMAND: &str = "interpolateFileTemplate";
const TEMPLATE_TIMEOUT: Duration = Duration::from_secs(2);
/// LSP `CompletionItemKind.Snippet`.
const KIND_SNIPPET: u8 = 15;
/// In a template, the place where the cursor goes.
const CURSOR: char = '|';
const INDENT: &str = "    ";
/// What the server writes for a file in no package (the default package, or
/// a folder outside the project's sources): the variable's name, unfilled.
const UNKNOWN_PACKAGE: &str = "package PACKAGE_NAME;";

/// What starts every template: the package statement, if the file is in a
/// package.
macro_rules! in_package {
    ($declaration:literal) => {
        concat!(
            "#if (${PACKAGE_NAME} && ${PACKAGE_NAME} != \"\")package ${PACKAGE_NAME};\n\n#end\n",
            $declaration
        )
    };
}

struct Template {
    /// What the user types.
    label: &'static str,
    description: &'static str,
    /// The template in the server's format, as the VS Code extension ships
    /// it (`jetbrains.templates.java.*`).
    text: &'static str,
}

const TEMPLATES: &[Template] = &[
    Template {
        label: "class",
        description: "New class",
        text: in_package!("public class ${NAME} {\n\t|\n}"),
    },
    Template {
        label: "interface",
        description: "New interface",
        text: in_package!("public interface ${NAME} {\n\t|\n}"),
    },
    Template {
        label: "record",
        description: "New record",
        text: in_package!("public record ${NAME}(|) {\n}"),
    },
    Template {
        label: "enum",
        description: "New enum",
        text: in_package!("public enum ${NAME} {\n\t|\n}"),
    },
    Template {
        label: "@interface",
        description: "New annotation",
        text: in_package!("public @interface ${NAME} {\n\t|\n}"),
    },
    Template {
        label: "exception",
        description: "New exception",
        text: in_package!(
            "public class ${NAME} extends RuntimeException {\n    public ${NAME}(String message) {\n        super(message);|\n    }\n}"
        ),
    },
];

impl Template {
    /// Whether the template is offered for the `typed` word. `int` finds
    /// both `interface` and `@interface`, `@int` only the annotation.
    fn is_offered_for(&self, typed: &str) -> bool {
        match typed.strip_prefix('@') {
            Some(typed) => self
                .label
                .strip_prefix('@')
                .is_some_and(|label| label.starts_with(typed)),
            None => self.label.trim_start_matches('@').starts_with(typed),
        }
    }
}

/// A file that has no type yet, and the word typed in it.
#[derive(Debug, PartialEq)]
pub struct NewFile {
    typed: String,
    range: TypedRange,
    /// The file already has a `package` statement, so the template's is
    /// left out.
    has_package: bool,
}

/// The new file a completion at `position` is in: the cursor is at the end
/// of a word (or of nothing) that is all the code of the file, apart from a
/// `package` statement and imports.
pub fn new_file_at(text: &str, position: &Value) -> Option<NewFile> {
    let cursor = offset_at(text, position)?;
    // Runs for every completion in a Java file, on the thread that passes
    // all editor messages on. A template is only offered where nothing but
    // comments follows, which this checks without reading the whole file:
    // in a file that already has a type, it stops at the next token.
    if has_code(text.get(cursor..)?) {
        return None;
    }
    let hidden = hidden_regions(text);
    if is_hidden_at(&hidden, cursor) {
        return None;
    }
    let code = code_only(text, &hidden);
    let (before, after) = code.split_at(cursor);
    if !after.trim().is_empty() {
        return None;
    }
    let word = trailing_identifier(before);
    let annotation = before[..before.len() - word.len()].ends_with('@');
    let typed = &before[before.len() - word.len() - usize::from(annotation)..];
    let header = &before[..before.len() - typed.len()];
    let starts_a_line = header.is_empty() || header.ends_with(char::is_whitespace);
    let is_offered = TEMPLATES
        .iter()
        .any(|template| template.is_offered_for(typed));
    if !starts_a_line || !is_offered || !is_file_header(header) {
        return None;
    }
    let has_package = statements(header).any(|statement| statement.starts_with("package "));
    let line_start = text[..cursor].rfind('\n').map_or(0, |index| index + 1);
    Some(NewFile {
        typed: typed.to_string(),
        range: TypedRange::ending_at(position, &text[line_start..cursor], typed)?,
        has_package,
    })
}

fn statements(code: &str) -> impl Iterator<Item = &str> {
    code.split(';')
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
}

/// Whether `code` holds only `package` and `import` statements.
fn is_file_header(code: &str) -> bool {
    statements(code)
        .all(|statement| statement.starts_with("package ") || statement.starts_with("import "))
}

impl NewFile {
    /// The completion items for the file at `uri`: one per template that
    /// fits the typed word, filled in by the server.
    pub fn items<W: Write>(&self, channel: &LspChannel<W>, uri: &str) -> Vec<Value> {
        TEMPLATES
            .iter()
            .filter(|template| template.is_offered_for(&self.typed))
            // The first template the server cannot fill in ends the list:
            // the others would wait for the same timeout.
            .map_while(|template| Some((template, filled_in(channel, uri, template)?)))
            .enumerate()
            .map(|(index, (template, text))| self.completion_item(index, template, &text))
            .collect()
    }

    fn completion_item(&self, index: usize, template: &Template, filled_in: &str) -> Value {
        let declaration = if self.has_package || filled_in.starts_with(UNKNOWN_PACKAGE) {
            without_package(filled_in)
        } else {
            filled_in
        };
        let mut item = own_item(index, template.label, KIND_SNIPPET, SNIPPET);
        item["labelDetails"] = json!({ "description": template.description });
        item["textEdit"] = json!({ "range": self.range.to_lsp(), "newText": snippet(declaration) });
        item
    }
}

/// `template` with package and file name filled in by the server, which
/// knows the source roots. `None` if the server does not answer with text,
/// for example for a file outside the project's sources.
fn filled_in<W: Write>(channel: &LspChannel<W>, uri: &str, template: &Template) -> Option<String> {
    let response = channel.send_request(
        "workspace/executeCommand".into(),
        json!({ "command": TEMPLATE_COMMAND, "arguments": [uri, template.text] }),
        TEMPLATE_TIMEOUT,
    );
    if let Some(error) = response.get("error") {
        lsp_warn!("[templates] the server did not fill in a file template: {error}");
    }
    response["result"].as_str().map(str::to_string)
}

/// `filled_in` without its leading `package` statement.
fn without_package(filled_in: &str) -> &str {
    if !filled_in.starts_with("package ") {
        return filled_in;
    }
    filled_in
        .split_once(';')
        .map_or(filled_in, |(_, declaration)| declaration.trim_start())
}

/// A filled-in template as an LSP snippet: the cursor mark becomes the
/// final tab stop, tabs become the indent, and what a snippet would read as
/// syntax is escaped.
fn snippet(filled_in: &str) -> String {
    let mut snippet = String::with_capacity(filled_in.len() + 8);
    let mut cursor_placed = false;
    for character in filled_in.chars() {
        match character {
            CURSOR if !cursor_placed => {
                snippet.push_str("$0");
                cursor_placed = true;
            }
            '\t' => snippet.push_str(INDENT),
            '\\' | '$' | '}' => {
                snippet.push('\\');
                snippet.push(character);
            }
            _ => snippet.push(character),
        }
    }
    snippet
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{position, position_after};

    fn new_file_after(text: &str, marker: &str) -> Option<NewFile> {
        new_file_at(text, &position_after(text, marker))
    }

    fn offered(typed: &str) -> Vec<&'static str> {
        TEMPLATES
            .iter()
            .filter(|template| template.is_offered_for(typed))
            .map(|template| template.label)
            .collect()
    }

    #[test]
    fn templates_are_found_by_the_start_of_their_name() {
        assert_eq!(offered("cl"), ["class"]);
        assert_eq!(offered("int"), ["interface", "@interface"]);
        assert_eq!(offered("@int"), ["@interface"]);
        assert_eq!(offered("e"), ["enum", "exception"]);
        assert_eq!(offered("").len(), TEMPLATES.len());
        assert_eq!(offered("@"), ["@interface"]);
        assert!(offered("pub").is_empty());
        assert!(offered("classes").is_empty());
    }

    #[test]
    fn an_empty_file_is_new() {
        let found = new_file_at("cl", &position(0, 2)).unwrap();
        assert_eq!(
            found,
            NewFile {
                typed: "cl".into(),
                range: TypedRange {
                    line: 0,
                    start: 0,
                    end: 2
                },
                has_package: false,
            }
        );
        assert_eq!(new_file_at("", &position(0, 0)).unwrap().typed, "");
        assert_eq!(
            new_file_at("@int\n", &position(0, 4)).unwrap().typed,
            "@int"
        );
    }

    #[test]
    fn a_header_may_stand_before_the_word() {
        let text = "/* Copyright; class X {} */\npackage shop;\n\nimport java.util.List;\n\n  rec";
        let found = new_file_after(text, "  rec").unwrap();
        assert_eq!(found.typed, "rec");
        assert!(found.has_package);
        assert_eq!(
            found.range,
            TypedRange {
                line: 5,
                start: 2,
                end: 5
            }
        );
    }

    #[test]
    fn a_file_with_code_is_not_new() {
        // A type exists, before or after the cursor.
        assert_eq!(new_file_after("class A {}\ncl", "\ncl"), None);
        assert_eq!(new_file_after("cl\nclass A {}", "cl"), None);
        // The word is not a template, or not a word of its own.
        assert_eq!(new_file_after("pub", "pub"), None);
        assert_eq!(new_file_after("package shop;cl", ";cl"), None);
        assert_eq!(new_file_after("import java.util.cl", ".cl"), None);
        // Comments and the middle of a word.
        assert_eq!(new_file_after("// cl", "// cl"), None);
        assert_eq!(new_file_at("class", &position(0, 2)), None);
    }

    #[test]
    fn templates_become_snippets() {
        assert_eq!(
            snippet("package a;\n\npublic class A {\n\t|\n}"),
            "package a;\n\npublic class A {\n    $0\n\\}"
        );
        // Only the first mark is the cursor; snippet syntax is escaped.
        assert_eq!(snippet("a|b|c $x \\"), "a$0b|c \\$x \\\\");
    }

    #[test]
    fn an_existing_package_statement_is_not_repeated() {
        let filled_in = "package shop;\n\npublic record Order(|) {\n}";
        assert_eq!(without_package(filled_in), "public record Order(|) {\n}");
        assert_eq!(without_package("public enum A {}"), "public enum A {}");

        // A file in no package gets no package statement.
        let top_level = new_file_at("cl", &position(0, 2)).unwrap();
        let unfilled = "package PACKAGE_NAME;\n\npublic class A {\n\t|\n}";
        let item = top_level.completion_item(0, &TEMPLATES[0], unfilled);
        assert_eq!(
            item["textEdit"]["newText"],
            json!("public class A {\n    $0\n\\}")
        );

        let text = "package shop;\n\nrec";
        let new_file = new_file_after(text, "rec").unwrap();
        let item = new_file.completion_item(0, &TEMPLATES[2], filled_in);
        assert_eq!(item["label"], json!("record"));
        assert_eq!(item["labelDetails"]["description"], json!("New record"));
        assert_eq!(
            item["textEdit"],
            json!({
                "range": { "start": position(2, 0), "end": position(2, 3) },
                "newText": "public record Order($0) {\n\\}"
            })
        );
    }
}
