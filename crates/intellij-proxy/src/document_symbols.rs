//! Reading the server's answers to `textDocument/documentSymbol`: a tree of
//! `DocumentSymbol`s, one per type with its members as children.

use serde_json::Value;

/// LSP `SymbolKind`s as the server uses them for Java. A record is a
/// `Struct`.
pub const CLASS: u64 = 5;
pub const METHOD: u64 = 6;
pub const PROPERTY: u64 = 7;
pub const FIELD: u64 = 8;
pub const CONSTRUCTOR: u64 = 9;
pub const ENUM: u64 = 10;
pub const INTERFACE: u64 = 11;
pub const RECORD: u64 = 23;

/// A line and a UTF-16 column, ordered like positions in a text.
pub type Position = (u64, u64);

pub fn position(value: &Value) -> Option<Position> {
    Some((
        value.get("line")?.as_u64()?,
        value.get("character")?.as_u64()?,
    ))
}

pub fn kind(symbol: &Value) -> Option<u64> {
    symbol.get("kind")?.as_u64()
}

/// Whether a symbol kind declares a type: a class, enum, interface or
/// record.
pub fn is_type_kind(kind: u64) -> bool {
    matches!(kind, CLASS | ENUM | INTERFACE | RECORD)
}

pub fn name(symbol: &Value) -> Option<&str> {
    symbol.get("name")?.as_str()
}

/// What the server shows after the name: `: Type = initializer` for a
/// field, `(Type, Type): Type` for a method.
pub fn detail(symbol: &Value) -> &str {
    symbol.get("detail").and_then(Value::as_str).unwrap_or("")
}

pub fn children(symbol: &Value) -> &[Value] {
    symbol
        .get("children")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// Whether the symbol's range holds `position`, its ends included.
pub fn contains(symbol: &Value, at: Position) -> bool {
    let edge = |name: &str| symbol.pointer(&format!("/range/{name}")).and_then(position);
    matches!((edge("start"), edge("end")), (Some(start), Some(end)) if start <= at && at <= end)
}

/// The declared type of a field symbol.
pub fn declared_type(field: &Value) -> &str {
    let declaration = detail(field).trim_start_matches(':');
    declaration.split(" = ").next().unwrap_or("").trim()
}

pub fn has_initializer(field: &Value) -> bool {
    detail(field).contains(" = ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn field_details_hold_type_and_initializer() {
        let plain = json!({ "name": "tags", "kind": FIELD, "detail": ": List<String>" });
        assert_eq!(declared_type(&plain), "List<String>");
        assert!(!has_initializer(&plain));
        let initialized = json!({ "name": "active", "kind": FIELD, "detail": ": boolean = true" });
        assert_eq!(declared_type(&initialized), "boolean");
        assert!(has_initializer(&initialized));
        assert_eq!(declared_type(&json!({ "name": "x" })), "");
        assert!(children(&plain).is_empty());
    }

    #[test]
    fn ranges_include_both_ends() {
        let symbol = json!({ "range": {
            "start": { "line": 2, "character": 4 },
            "end": { "line": 4, "character": 1 }
        } });
        assert!(contains(&symbol, (2, 4)));
        assert!(contains(&symbol, (3, 0)));
        assert!(contains(&symbol, (4, 1)));
        assert!(!contains(&symbol, (2, 3)));
        assert!(!contains(&symbol, (4, 2)));
        assert!(!contains(&json!({}), (0, 0)));
    }
}
