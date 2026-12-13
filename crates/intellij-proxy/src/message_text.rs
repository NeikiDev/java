//! Text from the server or a build tool, made safe to show in a message.
//!
//! Zed renders the text of `window/showMessage` and
//! `window/showMessageRequest` as Markdown. Build output and other text the
//! proxy did not write itself must not be able to add links or formatting
//! to a message, and must not make it endlessly long.

/// The characters that start Markdown formatting, links, HTML or entities.
const MARKDOWN_SYNTAX: &[char] = &['\\', '`', '*', '_', '[', ']', '<', '>', '#', '|', '~', '&'];

/// `text`, with `…` in place of what comes after `max` characters.
pub fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// `text` as one line of at most `max` characters that Markdown shows as it
/// is: `List<String>` stays readable, and a `[name](link)` stays text.
pub fn inline(text: &str, max: usize) -> String {
    escape(&one_line(text, max))
}

/// `text` as one line of at most `max` characters, for a button, which is
/// not Markdown.
pub fn one_line(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    cut(&line, max)
}

/// `text` with what Markdown reads as syntax escaped.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if MARKDOWN_SYNTAX.contains(&character) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// `text` as a Markdown code block, which shows it as it is. Backticks
/// become `'`, so the text cannot end the block.
pub fn code_block(text: &str) -> String {
    format!("```\n{}\n```", text.replace('`', "'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_is_cut_at_a_character() {
        assert_eq!(cut("short", 10), "short");
        assert_eq!(cut("äöüß", 2), "äö…");
    }

    #[test]
    fn inline_text_is_one_escaped_line() {
        assert_eq!(
            inline("List<String> a_b\n [x](http://y) **b** `c`", 100),
            "List\\<String\\> a\\_b \\[x\\](http://y) \\*\\*b\\*\\* \\`c\\`"
        );
        assert_eq!(inline("a  b\tc", 3), "a b…");
        assert_eq!(one_line(" Add <import>\n", 100), "Add <import>");
    }

    #[test]
    fn a_code_block_cannot_be_ended_by_its_text() {
        assert_eq!(
            code_block("a\n```\n[x](http://y) `z`"),
            "```\na\n'''\n[x](http://y) 'z'\n```"
        );
    }
}
