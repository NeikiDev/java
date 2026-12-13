//! Text from the server or a build tool, made safe to show in a message.
//!
//! Zed renders the text of `window/showMessage` and
//! `window/showMessageRequest` as Markdown. Build output and other text the
//! proxy did not write itself must not be able to add links or formatting
//! to a message, and must not make it endlessly long.

/// `text`, with `…` in place of what comes after `max` characters.
pub fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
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
    fn a_code_block_cannot_be_ended_by_its_text() {
        assert_eq!(
            code_block("a\n```\n[x](http://y) `z`"),
            "```\na\n'''\n[x](http://y) 'z'\n```"
        );
    }
}
