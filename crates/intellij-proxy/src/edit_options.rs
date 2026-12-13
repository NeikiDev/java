//! The answer to `intellij/editOptions`: the form of a refactoring such as
//! Extract method or Change signature.
//!
//! The server sends the form as controls (`components`: checkboxes,
//! dropdowns, text and number fields, lists, tables and selections, nested
//! in groups, tabs and under a checkbox) and their values by `bindId`.
//! JetBrains' extension shows it as a web page. Zed has nothing like it, so
//! the proxy asks with notifications (see [`crate::refactoring_dialogs`]):
//!
//! 1. One lists the options with their values and has three buttons: the
//!    server's OK, "Change options" and the server's Cancel.
//! 2. "Change options" asks for each checkbox (Yes or No) and each dropdown
//!    (one button per choice) in turn, then lists the options again. What
//!    is under a checkbox that is off is skipped, as the form disables it.
//! 3. Text, numbers, lists, tables and selections keep the server's
//!    values: a notification has no text field. A name the server chose (of
//!    the new method, say) is renamed afterwards.
//!
//! OK answers with all values, those not asked for as the server sent them.
//! Cancel, or closing a notification, answers `{}`, which cancels the
//! refactoring. When the server finds a value invalid, it sends the form
//! again with `errors`, which the first notification lists.
//!
//! Labels and values are the server's text: they are escaped and cut, and
//! a long form lists its first options only.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::{
    message_text::inline,
    refactoring_dialogs::{bold, text_or, Prompt, INFO, MAX_TEXT_CHARS},
};

const CHANGE: &str = "Change options";
const YES: &str = "Yes";
const NO: &str = "No";
/// The most options listed in one notification.
const MAX_LISTED: usize = 30;

/// How the value of a control is asked for.
#[derive(Debug, PartialEq)]
enum Control<'a> {
    Checkbox,
    /// The choices, each with its `key` (the value) and `label`.
    Dropdown(&'a [Value]),
    /// The elements; the value is the indexes of the selected ones.
    Selector(&'a [Value]),
    /// Not asked for: kept as the server sent it.
    Kept,
}

#[derive(Debug, PartialEq)]
struct Field<'a> {
    bind_id: &'a str,
    label: String,
    control: Control<'a>,
    /// The checkbox that enables it.
    parent: Option<&'a str>,
}

/// Ask for the options of the form in `params`; the server's answer.
pub fn edit(params: &Value, mut ask: impl FnMut(&Prompt) -> Option<String>) -> Value {
    let mut fields = Vec::new();
    collect(&params["components"], None, &mut fields);
    let mut values = params["values"].as_object().cloned().unwrap_or_default();
    let can_change = fields.iter().any(Field::is_asked);
    // OK comes first and, when something can be changed, "Change options"
    // second; the answer is matched by that order.
    let mut buttons = vec![text_or(params, "okLabel", "OK")];
    if can_change {
        buttons.push(CHANGE);
    }
    buttons.push(text_or(params, "cancelLabel", "Cancel"));
    loop {
        let summary = Prompt::new(
            INFO,
            summary(params, &fields, &values),
            buttons.iter().copied(),
        );
        match ask(&summary).and_then(|title| summary.index_of(&title)) {
            Some(0) => return json!({ "values": values }),
            Some(1) if can_change => {
                if !change(params, &fields, &mut values, &mut ask) {
                    return json!({});
                }
            }
            _ => return json!({}),
        }
    }
}

/// Ask for each checkbox and dropdown that is enabled, in the form's order.
/// Returns `false` when the user closed a question.
fn change(
    params: &Value,
    fields: &[Field],
    values: &mut Map<String, Value>,
    ask: &mut impl FnMut(&Prompt) -> Option<String>,
) -> bool {
    let title = text_or(params, "title", "Options");
    let mut disabled = HashSet::new();
    for field in fields {
        if !is_enabled(field, values, &disabled) {
            disabled.insert(field.bind_id);
            continue;
        }
        let Some(prompt) = field.prompt(title, values) else {
            continue;
        };
        let Some(answer) = ask(&prompt) else {
            return false;
        };
        let value = prompt
            .index_of(&answer)
            .and_then(|choice| field.value_at(choice));
        if let Some(value) = value {
            values.insert(field.bind_id.to_string(), value);
        }
    }
    true
}

/// Whether the form enables `field`: it is not under a checkbox that is
/// off or `disabled` itself.
fn is_enabled(field: &Field, values: &Map<String, Value>, disabled: &HashSet<&str>) -> bool {
    let Some(parent) = field.parent else {
        return true;
    };
    !disabled.contains(parent) && values.get(parent) == Some(&Value::Bool(true))
}

/// The title, the enabled options with their values, and the server's
/// complaints about them.
fn summary(params: &Value, fields: &[Field], values: &Map<String, Value>) -> String {
    let mut lines = vec![bold(text_or(params, "title", "Options")), String::new()];
    let mut disabled = HashSet::new();
    let mut keeps_text = false;
    let mut listed = 0;
    for field in fields {
        if !is_enabled(field, values, &disabled) {
            disabled.insert(field.bind_id);
            continue;
        }
        keeps_text |= !field.is_asked();
        listed += 1;
        if listed <= MAX_LISTED {
            lines.push(format!(
                "- {}: {}",
                field.shown_label(),
                field.describe(values.get(field.bind_id))
            ));
        }
    }
    if listed > MAX_LISTED {
        lines.push(format!("- and {} more", listed - MAX_LISTED));
    }
    lines.extend(problems(params, fields));
    if keeps_text {
        lines.push(String::new());
        lines.push(
            "Text fields and lists keep the values shown. Rename afterwards to change a name."
                .into(),
        );
    }
    lines.join("\n")
}

/// The lines that list the server's `errors`, by the label of their field.
fn problems(params: &Value, fields: &[Field]) -> Vec<String> {
    let Some(errors) = params["errors"]
        .as_object()
        .filter(|errors| !errors.is_empty())
    else {
        return Vec::new();
    };
    let mut lines = vec![String::new(), "Problems:".to_string()];
    for (bind_id, message) in errors {
        let label = fields
            .iter()
            .find(|field| field.bind_id == bind_id)
            .map_or_else(|| shown(bind_id), Field::shown_label);
        lines.push(format!(
            "- {label}: {}",
            shown(message.as_str().unwrap_or_default())
        ));
    }
    lines
}

impl Field<'_> {
    fn is_asked(&self) -> bool {
        matches!(self.control, Control::Checkbox | Control::Dropdown(_))
    }

    /// The label as the notification shows it.
    fn shown_label(&self) -> String {
        shown(&self.label)
    }

    /// The question for this field, with its value now in `values`.
    fn prompt(&self, title: &str, values: &Map<String, Value>) -> Option<Prompt> {
        let choices = self.choices();
        // Zed closes a notification without buttons on its own.
        if choices.is_empty() {
            return None;
        }
        let now = self.describe(values.get(self.bind_id));
        let message = format!("{}\n\n{}\n\nNow: {now}", bold(title), self.shown_label());
        Some(Prompt::new(INFO, message, choices))
    }

    /// The titles of the buttons that set this field, in the order
    /// [`Field::value_at`] counts them.
    fn choices(&self) -> Vec<&str> {
        match self.control {
            Control::Checkbox => vec![YES, NO],
            Control::Dropdown(choices) => labelled(choices).map(|(label, _)| label).collect(),
            Control::Selector(_) | Control::Kept => Vec::new(),
        }
    }

    /// The value the button at `choice` stands for.
    fn value_at(&self, choice: usize) -> Option<Value> {
        match self.control {
            Control::Checkbox => Some(Value::Bool(choice == 0)),
            Control::Dropdown(choices) => labelled(choices).nth(choice).map(|(_, key)| key.clone()),
            Control::Selector(_) | Control::Kept => None,
        }
    }

    /// `value` as the user reads it, for a notification.
    fn describe(&self, value: Option<&Value>) -> String {
        let value = value.unwrap_or(&Value::Null);
        let text = match self.control {
            Control::Checkbox => if value == &Value::Bool(true) { YES } else { NO }.to_string(),
            Control::Dropdown(choices) => labelled(choices)
                .find(|(_, key)| *key == value)
                .map_or_else(|| plain(value), |(label, _)| label.to_string()),
            Control::Selector(elements) => selected(elements, value),
            Control::Kept => plain(value),
        };
        shown(&text)
    }
}

/// The choices of a dropdown that have a label, each with its value.
fn labelled(choices: &[Value]) -> impl Iterator<Item = (&str, &Value)> {
    choices
        .iter()
        .filter_map(|choice| Some((choice["label"].as_str()?, &choice["key"])))
}

/// A text of the server as a notification shows it.
fn shown(text: &str) -> String {
    inline(text, MAX_TEXT_CHARS)
}

/// The texts of the selected `elements`, whose indexes `value` lists.
fn selected(elements: &[Value], value: &Value) -> String {
    let texts: Vec<&str> = value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
        .filter_map(|index| elements.get(usize::try_from(index).ok()?)?["text"].as_str())
        .collect();
    if texts.is_empty() {
        return "(none)".into();
    }
    texts.join(", ")
}

/// A text, number, flag or list as plain text.
fn plain(value: &Value) -> String {
    match value {
        Value::String(text) if text.is_empty() => "(empty)".into(),
        Value::String(text) => text.clone(),
        Value::Array(items) if items.is_empty() => "(empty)".into(),
        Value::Array(items) => items.iter().map(plain).collect::<Vec<_>>().join(", "),
        Value::Null => "(none)".into(),
        other => other.to_string(),
    }
}

/// The fields of `components` and what they contain, in the form's order.
fn collect<'a>(components: &'a Value, parent: Option<&'a str>, fields: &mut Vec<Field<'a>>) {
    for component in components.as_array().into_iter().flatten() {
        collect_component(component, parent, fields);
    }
}

fn collect_component<'a>(
    component: &'a Value,
    parent: Option<&'a str>,
    fields: &mut Vec<Field<'a>>,
) {
    match component["kind"].as_str() {
        Some("checkbox") => collect_checkbox(component, parent, fields),
        // The server sends these checkboxes without their `kind`.
        Some("checkboxPanel") => {
            for checkbox in component["checkboxes"].as_array().into_iter().flatten() {
                collect_checkbox(checkbox, parent, fields);
            }
        }
        Some("group" | "horizontalStack") => collect(&component["children"], parent, fields),
        Some("tabSet") => {
            for tab in component["tabs"].as_array().into_iter().flatten() {
                collect(&tab["children"], parent, fields);
            }
        }
        Some("table") => collect_columns(component, parent, fields),
        _ => fields.extend(field(component, parent)),
    }
}

/// A checkbox, then the controls it enables.
fn collect_checkbox<'a>(
    component: &'a Value,
    parent: Option<&'a str>,
    fields: &mut Vec<Field<'a>>,
) {
    let Some(bind_id) = component["bindId"].as_str() else {
        return;
    };
    fields.push(Field {
        bind_id,
        label: label_of(component, bind_id),
        control: Control::Checkbox,
        parent,
    });
    collect(&component["children"], Some(bind_id), fields);
}

/// Each column of a table is a list of its own.
fn collect_columns<'a>(table: &'a Value, parent: Option<&'a str>, fields: &mut Vec<Field<'a>>) {
    let table_label = table["label"].as_str().unwrap_or_default();
    for column in table["columns"].as_array().into_iter().flatten() {
        let Some(bind_id) = column["bindId"].as_str() else {
            continue;
        };
        let name = column["name"].as_str().unwrap_or_default();
        let label = [name, table_label]
            .into_iter()
            .find(|text| !text.trim().is_empty())
            .map_or_else(|| bind_id.to_string(), clean_label);
        fields.push(Field {
            bind_id,
            label,
            control: Control::Kept,
            parent,
        });
    }
}

/// A control with a value of its own; `None` for a separator or a link.
fn field<'a>(component: &'a Value, parent: Option<&'a str>) -> Option<Field<'a>> {
    let bind_id = component["bindId"].as_str()?;
    let control = match component["kind"].as_str() {
        Some("dropdown") => Control::Dropdown(list(component, "options")),
        Some("multiSelector") => Control::Selector(list(component, "elements")),
        _ => Control::Kept,
    };
    Some(Field {
        bind_id,
        label: label_of(component, bind_id),
        control,
        parent,
    })
}

fn list<'a>(component: &'a Value, key: &str) -> &'a [Value] {
    component[key].as_array().map_or(&[], Vec::as_slice)
}

/// The control's label, or the text in front of it, or else its `bindId`.
fn label_of(component: &Value, bind_id: &str) -> String {
    ["label", "prefix"]
        .into_iter()
        .filter_map(|key| component[key].as_str())
        .find(|text| !text.trim().is_empty())
        .map_or_else(|| bind_id.to_string(), clean_label)
}

/// A label without the colon it ends with in the form.
fn clean_label(text: &str) -> String {
    text.trim().trim_end_matches(':').trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A form like that of Extract method.
    fn extract_method() -> Value {
        json!({
            "title": "Extract Method",
            "components": [
                { "kind": "string", "bindId": "name", "prefix": "Name:", "suffix": "" },
                { "kind": "dropdown", "bindId": "visibility", "prefix": "Visibility:", "suffix": "", "options": [
                    { "key": "private", "label": "private" },
                    { "key": "public", "label": "public" }
                ] },
                { "kind": "group", "label": "Options", "children": [
                    { "kind": "checkbox", "bindId": "static", "label": "Declare static", "children": [
                        { "kind": "checkbox", "bindId": "passFields", "label": "Pass fields as parameters" }
                    ] },
                    { "kind": "checkboxPanel", "checkboxes": [
                        { "bindId": "annotate", "label": "Generate annotations" }
                    ] }
                ] },
                { "kind": "separator" },
                { "kind": "multiSelector", "bindId": "parameters", "multiple": true, "allowsEmpty": true, "elements": [
                    { "text": "int count" }, { "text": "String label" }
                ] }
            ],
            "values": {
                "name": "total",
                "visibility": "private",
                "static": false,
                "passFields": false,
                "annotate": true,
                "parameters": [0, 1]
            },
            "okLabel": "Refactor",
            "cancelLabel": "Cancel",
            "addLabel": "Add",
            "removeLabel": "Remove"
        })
    }

    /// Answers the prompts with `clicks` in turn and records them.
    fn script<'a>(
        clicks: &'a [&'a str],
        asked: &'a mut Vec<Prompt>,
    ) -> impl FnMut(&Prompt) -> Option<String> + 'a {
        let mut clicks = clicks.iter();
        move |prompt| {
            asked.push(Prompt {
                level: prompt.level,
                message: prompt.message.clone(),
                actions: prompt.actions.clone(),
            });
            clicks.next().map(|click| click.to_string())
        }
    }

    #[test]
    fn the_controls_of_groups_and_checkboxes_are_fields() {
        let form = extract_method();
        let mut fields = Vec::new();
        collect(&form["components"], None, &mut fields);
        let names: Vec<(&str, &str, Option<&str>)> = fields
            .iter()
            .map(|field| (field.bind_id, field.label.as_str(), field.parent))
            .collect();
        assert_eq!(
            names,
            [
                ("name", "Name", None),
                ("visibility", "Visibility", None),
                ("static", "Declare static", None),
                ("passFields", "Pass fields as parameters", Some("static")),
                ("annotate", "Generate annotations", None),
                ("parameters", "parameters", None),
            ]
        );
        assert_eq!(fields[0].control, Control::Kept);
        assert_eq!(fields[2].control, Control::Checkbox);
    }

    #[test]
    fn ok_accepts_the_servers_values() {
        let form = extract_method();
        let mut asked = Vec::new();
        let answer = edit(&form, script(&["Refactor"], &mut asked));
        assert_eq!(answer, json!({ "values": form["values"] }));
        assert_eq!(asked[0].actions, ["Refactor", CHANGE, "Cancel"]);
        assert_eq!(
            asked[0].message,
            "**Extract Method**\n\n\
             - Name: total\n\
             - Visibility: private\n\
             - Declare static: No\n\
             - Generate annotations: Yes\n\
             - parameters: int count, String label\n\n\
             Text fields and lists keep the values shown. Rename afterwards to change a name."
        );
    }

    #[test]
    fn checkboxes_and_dropdowns_are_asked_in_turn() {
        let form = extract_method();
        let mut asked = Vec::new();
        let clicks = [CHANGE, "public", YES, YES, NO, "Refactor"];
        let answer = edit(&form, script(&clicks, &mut asked));
        assert_eq!(
            answer,
            json!({ "values": {
                "name": "total",
                "visibility": "public",
                "static": true,
                "passFields": true,
                "annotate": false,
                "parameters": [0, 1]
            } })
        );
        assert_eq!(asked[1].actions, ["private", "public"]);
        assert_eq!(
            asked[1].message,
            "**Extract Method**\n\nVisibility\n\nNow: private"
        );
        assert_eq!(asked[2].actions, [YES, NO]);
        assert!(
            asked[5]
                .message
                .contains("- Pass fields as parameters: Yes"),
            "the options are listed again: {}",
            asked[5].message
        );
    }

    #[test]
    fn choices_with_the_same_label_keep_their_own_value() {
        let form = json!({
            "components": [{ "kind": "dropdown", "bindId": "target", "label": "Target", "options": [
                { "key": "a.List", "label": "List" },
                { "key": "nameless" },
                { "key": "b.List", "label": "List" }
            ] }],
            "values": { "target": "a.List" },
            "okLabel": "Change options"
        });
        let mut asked = Vec::new();
        let clicks = ["Change options (2)", "List (2)", "Change options"];
        let answer = edit(&form, script(&clicks, &mut asked));
        assert_eq!(answer, json!({ "values": { "target": "b.List" } }));
        assert_eq!(
            asked[0].actions,
            ["Change options", "Change options (2)", "Cancel"]
        );
        assert_eq!(asked[1].actions, ["List", "List (2)"]);
    }

    #[test]
    fn the_servers_text_is_escaped_and_a_long_form_is_shortened() {
        let components: Vec<Value> = (0..MAX_LISTED + 5)
            .map(|n| json!({ "kind": "string", "bindId": format!("f{n}"), "label": "Type <T>:" }))
            .collect();
        let form = json!({
            "title": "Change [Signature](http://x)",
            "components": components,
            "values": { "f0": "List<String> `a`" },
            "errors": { "f0": "not *valid*" }
        });
        let mut asked = Vec::new();
        edit(&form, script(&["OK"], &mut asked));
        let lines: Vec<&str> = asked[0].message.lines().collect();
        assert_eq!(lines[0], "**Change \\[Signature\\](http://x)**");
        assert_eq!(lines[2], "- Type \\<T\\>: List\\<String\\> \\`a\\`");
        assert_eq!(lines[2 + MAX_LISTED], "- and 5 more");
        assert!(
            lines.contains(&"- Type \\<T\\>: not \\*valid\\*"),
            "{lines:?}"
        );
    }

    #[test]
    fn what_a_cleared_checkbox_disables_is_skipped() {
        let form = extract_method();
        let mut asked = Vec::new();
        // Visibility, Declare static (No), Generate annotations.
        let clicks = [CHANGE, "private", NO, YES, "Refactor"];
        edit(&form, script(&clicks, &mut asked));
        assert_eq!(asked.len(), 5);
        assert!(asked[3].message.contains("Generate annotations"));
    }

    #[test]
    fn cancel_or_closing_a_question_cancels_the_refactoring() {
        let form = extract_method();
        assert_eq!(edit(&form, script(&["Cancel"], &mut Vec::new())), json!({}));
        assert_eq!(edit(&form, script(&[], &mut Vec::new())), json!({}));
        assert_eq!(
            edit(&form, script(&[CHANGE, "public"], &mut Vec::new())),
            json!({}),
            "closed while changing the options"
        );
    }

    #[test]
    fn a_form_with_text_only_cannot_be_changed_and_lists_the_problems() {
        let form = json!({
            "title": "Rename",
            "components": [{ "kind": "string", "bindId": "name", "prefix": "New name:" }],
            "values": { "name": "" },
            "errors": { "name": "The name must not be empty" },
            "okLabel": "OK",
            "cancelLabel": "Cancel"
        });
        let mut asked = Vec::new();
        edit(&form, script(&["Cancel"], &mut asked));
        assert_eq!(asked[0].actions, ["OK", "Cancel"]);
        assert_eq!(
            asked[0].message,
            "**Rename**\n\n\
             - New name: (empty)\n\n\
             Problems:\n\
             - New name: The name must not be empty\n\n\
             Text fields and lists keep the values shown. Rename afterwards to change a name."
        );
    }

    #[test]
    fn values_read_as_text() {
        assert_eq!(plain(&json!(["a", "b"])), "a, b");
        assert_eq!(plain(&json!(3)), "3");
        assert_eq!(plain(&json!([])), "(empty)");
        assert_eq!(plain(&Value::Null), "(none)");
        let elements = [json!({ "text": "a" }), json!({ "text": "b" })];
        assert_eq!(selected(&elements, &json!([1, 7])), "b");
        assert_eq!(selected(&elements, &json!([])), "(none)");
    }
}
