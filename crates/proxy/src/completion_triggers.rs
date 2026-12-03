//! Characters that start completion as they are typed. The editor asks
//! only after the characters the server names, so the proxy adds its own:
//! `*`, for the Javadoc of [`crate::javadoc`] after `/**`.
//!
//! The server names them in its `initialize` result or when it registers
//! completion later. A completion request started by a character that only
//! the proxy added, and that the proxy does not complete itself, is
//! answered here with no items: the server would answer it as if completion
//! had been asked for by hand, after every `*` of a multiplication.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

use proxy_common::contains_subslice;
use serde_json::{json, Value};

use crate::{incoming::Incoming, output::Output};

const PROXY_TRIGGERS: &[&str] = &["*"];
/// LSP `CompletionTriggerKind.TriggerCharacter`.
const TRIGGER_CHARACTER: u64 = 2;

/// The characters the proxy added: those the server did not name itself.
#[derive(Clone, Default)]
pub struct AddedTriggers(Arc<Mutex<BTreeSet<String>>>);

impl AddedTriggers {
    /// Server → editor: add the proxy's characters to those that start
    /// completion, in an `initialize` result or a registration of
    /// completion. Returns whether `message` changed.
    pub fn add_to(&self, message: &mut Value) -> bool {
        let mut changed = false;
        for options in completion_options(message) {
            let Some(options) = options.as_object_mut() else {
                continue;
            };
            let triggers = options
                .entry("triggerCharacters")
                .or_insert_with(|| json!([]));
            let Some(triggers) = triggers.as_array_mut() else {
                continue;
            };
            for trigger in PROXY_TRIGGERS {
                if !triggers.iter().any(|named| named == trigger) {
                    triggers.push(json!(trigger));
                    self.0.lock().unwrap().insert(trigger.to_string());
                    changed = true;
                }
            }
        }
        changed
    }

    /// Editor → server: answer a completion request with no items when only
    /// the proxy asked for its trigger character. Returns whether it did.
    pub fn answer_unrequested(&self, incoming: &Incoming, output: &Output) -> bool {
        let mentions = |text: &str| incoming.mentions(text.as_bytes());
        if !mentions("\"textDocument/completion\"") || !mentions("\"triggerCharacter\"") {
            return false;
        }
        let Some(message) = incoming.message() else {
            return false;
        };
        let Some(id) = message.get("id").filter(|_| self.is_unrequested(message)) else {
            return false;
        };
        output.send_value(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "isIncomplete": false, "items": [] }
        }))
    }

    fn is_unrequested(&self, message: &Value) -> bool {
        let context = message.pointer("/params/context");
        let kind = context.and_then(|context| context.get("triggerKind")?.as_u64());
        let character = context.and_then(|context| context.get("triggerCharacter")?.as_str());
        message["method"] == "textDocument/completion"
            && kind == Some(TRIGGER_CHARACTER)
            && character.is_some_and(|character| self.0.lock().unwrap().contains(character))
    }
}

/// Whether a raw server message may name the characters that start
/// completion. Checked before parsing, since most messages do not.
pub fn may_declare(raw: &[u8]) -> bool {
    let mentions = |text: &str| contains_subslice(raw, text.as_bytes());
    mentions("\"completionProvider\"")
        || (mentions("\"client/registerCapability\"") && mentions("\"textDocument/completion\""))
}

/// The completion options in `message`: the server's capabilities in an
/// `initialize` result, or the options of each registration of completion.
fn completion_options(message: &mut Value) -> Vec<&mut Value> {
    if message.get("method").is_none() {
        return message
            .pointer_mut("/result/capabilities/completionProvider")
            .filter(|provider| provider.is_object())
            .into_iter()
            .collect();
    }
    if message["method"] != "client/registerCapability" {
        return Vec::new();
    }
    let Some(registrations) = message
        .pointer_mut("/params/registrations")
        .and_then(Value::as_array_mut)
    else {
        return Vec::new();
    };
    registrations
        .iter_mut()
        .filter(|registration| registration["method"] == "textDocument/completion")
        .filter_map(|registration| {
            let registration = registration.as_object_mut()?;
            let options = registration
                .entry("registerOptions")
                .or_insert_with(|| json!({}));
            Some(options)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tcp::connected_streams;
    use proxy_common::{encode_lsp, parse_lsp_content, LspReader};

    fn completion_request(context: Value) -> Vec<u8> {
        encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "textDocument/completion",
            "params": {
                "textDocument": { "uri": "file:///p/A.java" },
                "position": { "line": 0, "character": 3 },
                "context": context
            }
        }))
        .into_bytes()
    }

    #[test]
    fn the_initialize_result_gets_the_proxys_triggers() {
        let added = AddedTriggers::default();
        let mut result = json!({ "id": 1, "result": { "capabilities": {
            "completionProvider": { "triggerCharacters": [".", "@"], "resolveProvider": true }
        } } });
        assert!(may_declare(encode_lsp(&result).as_bytes()));
        assert!(added.add_to(&mut result));
        assert_eq!(
            result["result"]["capabilities"]["completionProvider"]["triggerCharacters"],
            json!([".", "@", "*"])
        );
        // Without trigger characters, and without completion.
        let mut bare =
            json!({ "id": 1, "result": { "capabilities": { "completionProvider": {} } } });
        assert!(added.add_to(&mut bare));
        assert_eq!(
            bare["result"]["capabilities"]["completionProvider"]["triggerCharacters"],
            json!(["*"])
        );
        let mut none = json!({ "id": 1, "result": { "capabilities": {} } });
        assert!(!added.add_to(&mut none));
        assert_eq!(none, json!({ "id": 1, "result": { "capabilities": {} } }));
    }

    #[test]
    fn a_registration_of_completion_gets_them_too() {
        let added = AddedTriggers::default();
        let mut registration = json!({
            "id": 2,
            "method": "client/registerCapability",
            "params": { "registrations": [
                { "id": "a", "method": "textDocument/hover" },
                { "id": "b", "method": "textDocument/completion",
                  "registerOptions": { "triggerCharacters": ["."] } }
            ] }
        });
        assert!(may_declare(encode_lsp(&registration).as_bytes()));
        assert!(added.add_to(&mut registration));
        let registrations = &registration["params"]["registrations"];
        assert_eq!(
            registrations[0],
            json!({ "id": "a", "method": "textDocument/hover" })
        );
        assert_eq!(
            registrations[1]["registerOptions"]["triggerCharacters"],
            json!([".", "*"])
        );
    }

    #[test]
    fn only_requests_for_the_proxys_triggers_are_answered() {
        let (to_editor, editor) = connected_streams();
        let output = Output::start_with_writer(to_editor);
        let mut editor = LspReader::new(editor);
        let added = AddedTriggers::default();
        let star = completion_request(json!({ "triggerKind": 2, "triggerCharacter": "*" }));
        // Before the server named its characters, nothing was added.
        assert!(!added.answer_unrequested(&Incoming::new(&star), &output));

        let mut result = json!({ "id": 1, "result": { "capabilities": {
            "completionProvider": { "triggerCharacters": ["."] }
        } } });
        added.add_to(&mut result);
        assert!(added.answer_unrequested(&Incoming::new(&star), &output));
        let response = parse_lsp_content(&editor.read_message().unwrap().unwrap()).unwrap();
        assert_eq!(
            response,
            json!({ "jsonrpc": "2.0", "id": 4, "result": { "isIncomplete": false, "items": [] } })
        );
        let dot = completion_request(json!({ "triggerKind": 2, "triggerCharacter": "." }));
        assert!(!added.answer_unrequested(&Incoming::new(&dot), &output));
        let invoked = completion_request(json!({ "triggerKind": 1 }));
        assert!(!added.answer_unrequested(&Incoming::new(&invoked), &output));
        output.shutdown();
    }

    #[test]
    fn a_server_that_names_the_character_keeps_its_requests() {
        let added = AddedTriggers::default();
        let mut result = json!({ "id": 1, "result": { "capabilities": {
            "completionProvider": { "triggerCharacters": ["*"] }
        } } });
        assert!(!added.add_to(&mut result));
        let message = parse_lsp_content(&completion_request(
            json!({ "triggerKind": 2, "triggerCharacter": "*" }),
        ))
        .unwrap();
        assert!(!added.is_unrequested(&message));
    }
}
