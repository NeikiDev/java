//! One editor message on its way through the proxy's own features.
//!
//! In IntelliJ mode three features look at every editor message (Spring Boot
//! properties, `pom.xml`, Java files). Each first checks the raw bytes for a
//! marker and only parses the JSON when the message may concern it. The
//! parsed message is shared, so a message that interests more than one of
//! them (a `didChange` of a Java file that mentions `pom.xml`, say) is still
//! parsed once. `didChange` arrives on every keystroke, and with full text
//! sync it carries the whole file.

use std::cell::OnceCell;

use proxy_common::{contains_subslice, parse_lsp_content};
use serde_json::Value;

pub struct Incoming<'a> {
    raw: &'a [u8],
    parsed: OnceCell<Option<Value>>,
}

impl<'a> Incoming<'a> {
    pub fn new(raw: &'a [u8]) -> Self {
        Self {
            raw,
            parsed: OnceCell::new(),
        }
    }

    /// Whether the raw message contains `needle`; checked before parsing.
    pub fn mentions(&self, needle: &[u8]) -> bool {
        contains_subslice(self.raw, needle)
    }

    /// The parsed message, parsed on first use; `None` if it is not JSON.
    pub fn message(&self) -> Option<&Value> {
        self.parsed
            .get_or_init(|| parse_lsp_content(self.raw))
            .as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_common::encode_lsp;
    use serde_json::json;

    #[test]
    fn parses_on_first_use_and_shares_the_result() {
        let raw = encode_lsp(&json!({ "method": "textDocument/didChange" }));
        let incoming = Incoming::new(raw.as_bytes());
        assert!(incoming.parsed.get().is_none());
        assert!(incoming.mentions(b"didChange"));
        assert!(incoming.parsed.get().is_none());
        let first = incoming.message().unwrap() as *const Value;
        let second = incoming.message().unwrap() as *const Value;
        assert_eq!(first, second);
    }

    #[test]
    fn malformed_messages_have_no_value() {
        let incoming = Incoming::new(b"Content-Length: 3\r\n\r\n{x}");
        assert!(incoming.message().is_none());
    }
}
