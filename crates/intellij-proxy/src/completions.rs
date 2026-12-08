//! IntelliJ completion lists: types from desktop toolkits and JDK internals
//! go last, an item the server lists twice is shown once, and a class whose
//! constructors are offered without parameters is marked `(…)`.

use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::method_items::{
    default_format, is_class, is_snippet, split_empty_parentheses, TEXT_FIELDS,
};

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

/// Drop the items that repeat an earlier one in everything but their
/// `sortText`: the server lists a record's constructor twice, for one. The
/// item that stays gets the earliest `sortText` of its repeats.
/// Returns whether anything changed.
pub fn remove_repeated_items(msg: &mut Value) -> bool {
    let Some(items) = completion_items(msg) else {
        return false;
    };
    let repeats = repeated_items(items);
    if repeats.is_empty() {
        return false;
    }
    for &(repeat, first) in &repeats {
        let (kept, repeated) = items.split_at_mut(repeat);
        keep_earlier_sort_text(&mut kept[first], &repeated[0]);
    }
    let mut repeats = repeats.into_iter().map(|(repeat, _)| repeat).peekable();
    let mut index = 0;
    items.retain(|_| {
        let is_repeat = repeats.next_if_eq(&index).is_some();
        index += 1;
        !is_repeat
    });
    true
}

/// The items that repeat an earlier one, in list order: each with the first
/// item it repeats. Only items with the same label are compared, so a list
/// without repeats (nearly every list) costs one lookup per item.
fn repeated_items(items: &[Value]) -> Vec<(usize, usize)> {
    let mut by_label: HashMap<&str, Vec<usize>> = HashMap::with_capacity(items.len());
    let mut repeats = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let label = item
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let firsts = by_label.entry(label).or_default();
        match firsts
            .iter()
            .find(|&&first| same_but_sort_text(&items[first], item))
        {
            Some(&first) => repeats.push((index, first)),
            None => firsts.push(index),
        }
    }
    repeats
}

/// Whether two items are equal in everything but their `sortText`.
fn same_but_sort_text(a: &Value, b: &Value) -> bool {
    let (Some(a), Some(b)) = (a.as_object(), b.as_object()) else {
        return a == b;
    };
    fields_but_sort_text(a).eq(fields_but_sort_text(b))
}

fn fields_but_sort_text(item: &Map<String, Value>) -> impl Iterator<Item = (&String, &Value)> {
    item.iter().filter(|(key, _)| *key != "sortText")
}

fn keep_earlier_sort_text(kept: &mut Value, repeated: &Value) {
    let Some(earlier) = sort_text(repeated) else {
        return;
    };
    if sort_text(kept).is_some_and(|current| earlier < current) {
        kept["sortText"] = earlier.into();
    }
}

fn sort_text(item: &Value) -> Option<&str> {
    item.get("sortText").and_then(Value::as_str)
}

/// The server offers a class with several constructors as one class item
/// that inserts `Auto(${0})`, with the same label and detail as the plain
/// type `Auto`. Its detail gets `(…)`, so the two can be told apart, in a
/// completion list and in a resolved item.
/// Returns whether anything changed.
pub fn mark_overloaded_constructors(msg: &mut Value) -> bool {
    if msg.pointer("/result/label").is_some() {
        return mark_overloaded_constructor(&mut msg["result"], None);
    }
    let default_format = default_format(msg);
    let Some(items) = completion_items(msg) else {
        return false;
    };
    let mut changed = false;
    for item in items {
        changed |= mark_overloaded_constructor(item, default_format);
    }
    changed
}

fn mark_overloaded_constructor(item: &mut Value, default_format: Option<u64>) -> bool {
    if !is_overloaded_constructor(item, default_format) {
        return false;
    }
    let Some(detail) = item.pointer_mut("/labelDetails/detail") else {
        return false;
    };
    *detail = format!("{}(…)", detail.as_str().unwrap_or_default()).into();
    true
}

fn is_overloaded_constructor(item: &Value, default_format: Option<u64>) -> bool {
    let detail = item.pointer("/labelDetails/detail").and_then(Value::as_str);
    let is_snippet = is_snippet(item, default_format);
    let inserts_parentheses = TEXT_FIELDS.iter().any(|pointer| {
        item.pointer(pointer)
            .and_then(Value::as_str)
            .is_some_and(|text| split_empty_parentheses(text, is_snippet).is_some())
    });
    is_class(item) && detail.is_some_and(|detail| !detail.contains('(')) && inserts_parentheses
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
    fn repeated_items_are_listed_once() {
        let constructor = item("Person", " dev.example.demo(String name, int age)", 4, "1");
        let mut repeated = constructor.clone();
        repeated["sortText"] = json!("0");
        let type_item = item("Person", " dev.example.demo", 7, "2");
        let mut later = constructor.clone();
        later["sortText"] = json!("3");
        let mut list = json!({ "id": 1, "result": { "items": [
            constructor, repeated.clone(), type_item.clone(), later
        ] } });
        assert!(remove_repeated_items(&mut list));
        assert_eq!(list["result"]["items"], json!([repeated, type_item]));

        let before = list.clone();
        assert!(!remove_repeated_items(&mut list));
        assert_eq!(list, before);
    }

    #[test]
    fn classes_that_insert_parentheses_are_marked() {
        let with_text = |field: &str, new_text: &str| {
            let mut item = item("Auto", " dev.example.demo", 7, "0");
            item["insertTextFormat"] = json!(2);
            item[field] = json!(new_text);
            item
        };
        let mut plain = with_text("insertText", "Auto(${0})");
        plain["insertTextFormat"] = json!(1);
        let mut list = json!({ "id": 1, "result": [
            with_text("insertText", "Auto(${0})"),
            with_text("textEditText", "Auto()"),
            with_text("insertText", "Auto"),
            plain,
        ] });
        assert!(mark_overloaded_constructors(&mut list));
        let details: Vec<&Value> = list["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| &item["labelDetails"]["detail"])
            .collect();
        assert_eq!(
            details,
            [
                " dev.example.demo(…)",
                " dev.example.demo(…)",
                " dev.example.demo",
                " dev.example.demo"
            ]
        );

        let before = list.clone();
        assert!(!mark_overloaded_constructors(&mut list));
        assert_eq!(list, before);
    }

    #[test]
    fn the_format_of_the_list_and_resolved_classes_are_read() {
        let mut class = item("Auto", " dev.example.demo", 7, "0");
        class["textEdit"] = json!({ "newText": "Auto(${0})" });
        let mut list = json!({ "id": 1, "result": {
            "itemDefaults": { "insertTextFormat": 2 }, "items": [class.clone()]
        } });
        assert!(mark_overloaded_constructors(&mut list));

        class["insertTextFormat"] = json!(2);
        let mut resolved = json!({ "id": 2, "result": class });
        assert!(mark_overloaded_constructors(&mut resolved));
        assert_eq!(
            resolved["result"]["labelDetails"]["detail"],
            json!(" dev.example.demo(…)")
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
