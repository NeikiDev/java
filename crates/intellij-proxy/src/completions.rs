//! IntelliJ completion lists: types from desktop toolkits and JDK internals
//! go last.

use serde_json::Value;

/// The items of a completion response (a plain array or a `CompletionList`).
pub fn completion_items(msg: &mut Value) -> Option<&mut Vec<Value>> {
    match msg.get_mut("result")? {
        Value::Array(items) => Some(items),
        result => result.get_mut("items")?.as_array_mut(),
    }
}

/// Packages whose types are rarely what is meant when a name is completed:
/// desktop toolkits and JDK internals. These are the defaults of VS Code
/// Java's `java.completion.filteredTypes`.
const UNLIKELY_PACKAGES: [&str; 6] = [
    "java.awt",
    "com.sun",
    "sun",
    "jdk",
    "org.graalvm",
    "io.micrometer.shaded",
];
/// `CompletionItemKind`s of types: class, interface, enum, struct.
const TYPE_KINDS: [u64; 4] = [7, 8, 13, 22];

/// Whether a raw server message may be a completion response.
pub fn may_be_completions(raw: &[u8]) -> bool {
    proxy_common::contains_subslice(raw, b"\"sortText\"")
}

/// Move types from [`UNLIKELY_PACKAGES`] below all other items of an
/// IntelliJ completion response, so `java.util.List` is offered before
/// `java.awt.List`. They stay in the list; only their `sortText` gets a
/// later prefix. Returns whether anything changed.
pub fn demote_unlikely_types(msg: &mut Value) -> bool {
    let Some(items) = completion_items(msg) else {
        return false;
    };
    if !items.iter().any(is_unlikely_type) {
        return false;
    }
    for item in items {
        let rank = u8::from(is_unlikely_type(item));
        let sort_text = item
            .get("sortText")
            .or_else(|| item.get("label"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        item["sortText"] = format!("{rank}{sort_text}").into();
    }
    true
}

/// The server puts a type's package at the end of `labelDetails.detail`
/// (`<E> java.util`).
fn is_unlikely_type(item: &Value) -> bool {
    let is_type = item
        .get("kind")
        .and_then(Value::as_u64)
        .is_some_and(|kind| TYPE_KINDS.contains(&kind));
    let package = item
        .pointer("/labelDetails/detail")
        .and_then(Value::as_str)
        .and_then(|detail| detail.split_whitespace().last());
    is_type
        && package.is_some_and(|package| {
            UNLIKELY_PACKAGES.iter().any(|unlikely| {
                package
                    .strip_prefix(unlikely)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item(label: &str, detail: &str, kind: u64, sort_text: &str) -> Value {
        json!({ "label": label, "kind": kind, "sortText": sort_text,
                "labelDetails": { "detail": detail } })
    }

    #[test]
    fn desktop_and_internal_types_sort_after_everything_else() {
        let mut list = json!({ "id": 1, "result": { "isIncomplete": true, "items": [
            item("List", " java.awt", 7, "0000000000"),
            item("List", "<A> com.sun.tools.javac.util", 7, "0000000001"),
            item("List", "<E> java.util", 8, "0000000002"),
            item("Date", " sun.util.calendar.BaseCalendar", 7, "0000000003"),
            item("Sunny", " sunshine.api", 7, "0000000004"),
            item("awt", "()", 2, "0000000005"),
        ] } });
        assert!(demote_unlikely_types(&mut list));
        let mut order: Vec<(String, String)> = list["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item["sortText"].as_str().unwrap().to_string(),
                    item["labelDetails"]["detail"]
                        .as_str()
                        .unwrap()
                        .trim()
                        .to_string(),
                )
            })
            .collect();
        order.sort();
        let details: Vec<_> = order.iter().map(|(_, detail)| detail.as_str()).collect();
        assert_eq!(
            details,
            [
                "<E> java.util",
                "sunshine.api",
                "()",
                "java.awt",
                "<A> com.sun.tools.javac.util",
                "sun.util.calendar.BaseCalendar"
            ]
        );
    }

    #[test]
    fn responses_without_unlikely_types_are_left_alone() {
        let mut list = json!({ "id": 1, "result": [item("List", "<E> java.util", 8, "0")] });
        let before = list.clone();
        assert!(!demote_unlikely_types(&mut list));
        assert_eq!(list, before);
        assert!(!demote_unlikely_types(
            &mut json!({ "id": 1, "result": null })
        ));
        assert!(may_be_completions(br#"{"sortText":"0"}"#));
        assert!(!may_be_completions(br#"{"result":null}"#));
    }
}
