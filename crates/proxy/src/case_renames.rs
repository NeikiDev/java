//! File renames that only change the case of a name, such as
//! `PersonDTO.java` to `PersonDto.java` after renaming the class.
//!
//! Renaming a class makes the server add a `RenameFile` operation
//! (`"kind": "rename"`) to the workspace edit. Zed does not rename onto a
//! path that already exists unless the operation allows overwriting. On a
//! disk that ignores case (the default on macOS and Windows) the new name
//! already exists: it is the file itself. The class gets its new name, the
//! file keeps the old one, and the build then fails on a disk that keeps case
//! apart (`class PersonDto is public, should be declared in a file named
//! PersonDto.java`).
//!
//! On such a disk the proxy splits the operation into two renames through a
//! free name next to the file (`PersonDto.java.case-rename`). Neither target
//! exists, so Zed carries out both. A disk that keeps case apart is left
//! alone: there the single rename already works.

use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{lsp_info, lsp_warn};
use proxy_common::{contains_subslice, encode_lsp, file_uri_to_path, parse_lsp_content};
use serde_json::Value;

/// Added to the new name to get the name the file takes in between.
const TEMPORARY_SUFFIX: &str = ".case-rename";

/// How many numbered temporary names are tried before giving up.
const TEMPORARY_ATTEMPTS: usize = 100;

/// Whether a server message may hold a rename operation. Cheap enough for
/// every message.
pub fn may_contain(raw: &[u8]) -> bool {
    contains_subslice(raw, b"\"oldUri\"")
}

/// [`split`] on a framed server message, with the disk deciding which
/// renames need two steps. Returns `raw` unchanged when nothing was split.
pub fn split_in_raw(raw: Vec<u8>) -> Vec<u8> {
    if !may_contain(&raw) {
        return raw;
    }
    let Some(mut message) = parse_lsp_content(&raw) else {
        return raw;
    };
    if split(&mut message, &mut temporary_uri_on_disk) {
        encode_lsp(&message).into_bytes()
    } else {
        raw
    }
}

/// Replace every rename operation in any `documentChanges` of `value` (a
/// `textDocument/rename` result, a `workspace/applyEdit` request, a code
/// action) that only changes case, and for which `temporary_for(old_uri,
/// new_uri)` gives a temporary URI, with a rename to that URI and one from
/// it. Returns whether anything changed.
pub fn split(
    value: &mut Value,
    temporary_for: &mut impl FnMut(&str, &str) -> Option<String>,
) -> bool {
    match value {
        Value::Array(values) => values.iter_mut().fold(false, |changed, value| {
            split(value, temporary_for) | changed
        }),
        Value::Object(map) => {
            let mut changed = false;
            for (key, value) in map.iter_mut() {
                match value {
                    Value::Array(operations) if key == "documentChanges" => {
                        changed |= split_operations(operations, temporary_for);
                    }
                    Value::Array(_) | Value::Object(_) => {
                        changed |= split(value, temporary_for);
                    }
                    _ => {}
                }
            }
            changed
        }
        _ => false,
    }
}

fn split_operations(
    operations: &mut Vec<Value>,
    temporary_for: &mut impl FnMut(&str, &str) -> Option<String>,
) -> bool {
    let mut changed = false;
    let mut index = 0;
    while index < operations.len() {
        match two_steps(&operations[index], temporary_for) {
            Some((first, second)) => {
                operations.splice(index..=index, [first, second]);
                index += 2;
                changed = true;
            }
            None => index += 1,
        }
    }
    changed
}

/// The two renames that replace `operation`, if it is a rename that only
/// changes case.
fn two_steps(
    operation: &Value,
    temporary_for: &mut impl FnMut(&str, &str) -> Option<String>,
) -> Option<(Value, Value)> {
    if operation.get("kind")?.as_str()? != "rename" {
        return None;
    }
    let old_uri = operation.get("oldUri")?.as_str()?;
    let new_uri = operation.get("newUri")?.as_str()?;
    if !only_case_differs(old_uri, new_uri) {
        return None;
    }
    // Zed renames over an existing path when the server allows it.
    if operation
        .pointer("/options/overwrite")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return None;
    }
    let temporary = Value::String(temporary_for(old_uri, new_uri)?);
    let mut first = operation.clone();
    first["newUri"] = temporary.clone();
    // The temporary name is free; the server's options are for the real one.
    if let Some(first) = first.as_object_mut() {
        first.remove("options");
    }
    let mut second = operation.clone();
    second["oldUri"] = temporary;
    Some((first, second))
}

fn only_case_differs(old_uri: &str, new_uri: &str) -> bool {
    old_uri != new_uri && old_uri.to_lowercase() == new_uri.to_lowercase()
}

/// The temporary URI for a rename from `old_uri` to `new_uri`, if the disk
/// ignores case there and a free name exists.
fn temporary_uri_on_disk(old_uri: &str, new_uri: &str) -> Option<String> {
    let old = file_uri_to_path(old_uri)?;
    let new = file_uri_to_path(new_uri)?;
    if !ignores_case(&old, &new) {
        return None;
    }
    let Some(suffix) = free_suffix(&new) else {
        lsp_warn!(
            "Could not rename {} to {}: no free temporary name next to it",
            old.display(),
            new.display()
        );
        return None;
    };
    lsp_info!(
        "Renaming {} to {} in two steps, since the disk ignores case",
        old.display(),
        new.display()
    );
    Some(format!("{}{suffix}", new_uri.trim_end_matches('/')))
}

/// Whether `new` names the existing `old` only because the disk ignores
/// case: the path resolves, but its folder lists no entry with exactly that
/// name.
fn ignores_case(old: &Path, new: &Path) -> bool {
    let (Some(name), Some(folder)) = (new.file_name(), new.parent()) else {
        return false;
    };
    if fs::symlink_metadata(old).is_err() || fs::symlink_metadata(new).is_err() {
        return false;
    }
    let Ok(entries) = fs::read_dir(folder) else {
        return false;
    };
    !entries.flatten().any(|entry| entry.file_name() == name)
}

/// A suffix that makes a name next to `new` that nothing uses yet.
fn free_suffix(new: &Path) -> Option<String> {
    (0..TEMPORARY_ATTEMPTS)
        .map(|attempt| match attempt {
            0 => TEMPORARY_SUFFIX.to_string(),
            n => format!("{TEMPORARY_SUFFIX}-{n}"),
        })
        .find(|suffix| fs::symlink_metadata(with_suffix(new, suffix)).is_err())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_common::{path_to_file_uri, test_util::unique_temp_dir};
    use serde_json::json;

    fn rename(old_uri: &str, new_uri: &str) -> Value {
        json!({ "kind": "rename", "oldUri": old_uri, "newUri": new_uri })
    }

    fn edit(uri: &str) -> Value {
        json!({
            "textDocument": { "uri": uri, "version": null },
            "edits": [{
                "range": {
                    "start": { "line": 2, "character": 13 },
                    "end": { "line": 2, "character": 22 }
                },
                "newText": "PersonDto"
            }]
        })
    }

    const OLD: &str = "file:///project/src/PersonDTO.java";
    const NEW: &str = "file:///project/src/PersonDto.java";
    const TEMPORARY: &str = "file:///project/src/PersonDto.java.case-rename";

    fn always(_: &str, new_uri: &str) -> Option<String> {
        Some(format!("{new_uri}{TEMPORARY_SUFFIX}"))
    }

    #[test]
    fn splits_a_case_only_rename_of_a_rename_result() {
        let mut message = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "result": { "documentChanges": [edit(OLD), rename(OLD, NEW), edit("file:///project/src/App.java")] }
        });

        assert!(split(&mut message, &mut always));

        assert_eq!(
            message["result"]["documentChanges"],
            json!([
                edit(OLD),
                rename(OLD, TEMPORARY),
                rename(TEMPORARY, NEW),
                edit("file:///project/src/App.java")
            ])
        );
    }

    #[test]
    fn splits_renames_in_apply_edit_requests_and_code_actions() {
        let mut apply_edit = json!({
            "jsonrpc": "2.0",
            "id": "server-1",
            "method": "workspace/applyEdit",
            "params": { "edit": { "documentChanges": [rename(OLD, NEW)] } }
        });
        let mut code_actions = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "result": [{ "title": "Rename", "edit": { "documentChanges": [rename(OLD, NEW)] } }]
        });

        assert!(split(&mut apply_edit, &mut always));
        assert!(split(&mut code_actions, &mut always));

        let expected = json!([rename(OLD, TEMPORARY), rename(TEMPORARY, NEW)]);
        assert_eq!(apply_edit["params"]["edit"]["documentChanges"], expected);
        assert_eq!(
            code_actions["result"][0]["edit"]["documentChanges"],
            expected
        );
    }

    #[test]
    fn keeps_the_options_and_annotation_for_the_real_name() {
        let mut operation = rename(OLD, NEW);
        operation["options"] = json!({ "ignoreIfExists": true });
        operation["annotationId"] = json!("rename");
        let mut message = json!({ "documentChanges": [operation] });

        assert!(split(&mut message, &mut always));

        assert_eq!(
            message["documentChanges"],
            json!([
                { "kind": "rename", "oldUri": OLD, "newUri": TEMPORARY, "annotationId": "rename" },
                {
                    "kind": "rename",
                    "oldUri": TEMPORARY,
                    "newUri": NEW,
                    "options": { "ignoreIfExists": true },
                    "annotationId": "rename"
                }
            ])
        );
    }

    #[test]
    fn leaves_other_operations_alone() {
        let mut overwrite = rename(OLD, NEW);
        overwrite["options"] = json!({ "overwrite": true });
        let mut message = json!({ "documentChanges": [
            rename(OLD, "file:///project/src/PersonData.java"),
            rename(OLD, OLD),
            overwrite,
            { "kind": "create", "uri": NEW },
            { "kind": "delete", "uri": OLD },
            edit(OLD)
        ] });
        let before = message.clone();

        assert!(!split(&mut message, &mut always));
        assert_eq!(message, before);
    }

    #[test]
    fn leaves_a_rename_alone_when_no_temporary_name_is_given() {
        let mut message = json!({ "documentChanges": [rename(OLD, NEW)] });
        let before = message.clone();

        assert!(!split(&mut message, &mut |_: &str, _: &str| None));
        assert_eq!(message, before);
    }

    #[test]
    fn passes_unrelated_messages_through_unparsed() {
        let raw = proxy_common::test_util::frame(r#"{"jsonrpc":"2.0","id":1,"result":null}"#);
        assert!(!may_contain(&raw));
        assert_eq!(split_in_raw(raw.clone()), raw);
    }

    #[test]
    fn a_disk_that_keeps_case_apart_needs_no_temporary_name() {
        let folder = unique_temp_dir("case-renames");
        let old = folder.join("PersonDTO.java");
        fs::write(&old, "class PersonDTO {}").unwrap();
        let new = folder.join("PersonDto.java");
        let case_sensitive = fs::symlink_metadata(&new).is_err();

        let temporary = temporary_uri_on_disk(&path_to_file_uri(&old), &path_to_file_uri(&new));

        if case_sensitive {
            assert_eq!(temporary, None);
            // Two different files that only differ in case are no case-only
            // rename either.
            fs::write(&new, "class PersonDto {}").unwrap();
            assert!(!ignores_case(&old, &new));
        } else {
            assert_eq!(
                temporary,
                Some(format!("{}{TEMPORARY_SUFFIX}", path_to_file_uri(&new)))
            );
        }
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_missing_file_needs_no_temporary_name() {
        let folder = unique_temp_dir("case-renames-missing");
        let old = folder.join("PersonDTO.java");
        let new = folder.join("PersonDto.java");

        assert!(!ignores_case(&old, &new));
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn picks_the_first_free_temporary_name() {
        let folder = unique_temp_dir("case-renames-free");
        let new = folder.join("PersonDto.java");
        assert_eq!(free_suffix(&new).as_deref(), Some(TEMPORARY_SUFFIX));

        fs::write(with_suffix(&new, TEMPORARY_SUFFIX), "").unwrap();
        fs::write(with_suffix(&new, &format!("{TEMPORARY_SUFFIX}-1")), "").unwrap();
        assert_eq!(free_suffix(&new), Some(format!("{TEMPORARY_SUFFIX}-2")));
        fs::remove_dir_all(folder).unwrap();
    }
}
