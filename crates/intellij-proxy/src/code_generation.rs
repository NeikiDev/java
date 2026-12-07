//! Code actions that generate members of a class: getters and setters,
//! constructors (over all fields, over the final ones, without parameters),
//! `equals()` with `hashCode()`, and a builder.
//!
//! intellij-server offers `Generate toString()` as a code action but none of
//! these. It does describe the class (`textDocument/documentSymbol`: fields
//! with their types, methods, constructors), so the proxy writes the members
//! itself and offers them as code actions with a ready edit. They are added
//! at the end of the class the cursor is in; what already exists is not
//! generated again, and neither is what Lombok generates from an annotation
//! (`@Data`, `@Getter`, `@AllArgsConstructor`, `@Builder`, ...).

use serde_json::{json, Value};

use crate::{
    document_symbols::{self as symbols, Position},
    documents::{offset_at, position_at},
    java_source::{after_last_boundary, code_only, hidden_regions, imports_edit},
};

/// The code action kinds JDT LS uses for the same actions.
const ACCESSORS: &str = "source.generate.accessors";
const CONSTRUCTORS: &str = "source.generate.constructors";
const EQUALS_AND_HASH_CODE: &str = "source.generate.hashCodeEquals";
/// JDT LS has no builder action; named like the others.
const BUILDER: &str = "source.generate.builder";
const KINDS: [&str; 4] = [ACCESSORS, CONSTRUCTORS, EQUALS_AND_HASH_CODE, BUILDER];

const OBJECTS: &str = "java.util.Objects";
const ARRAYS: &str = "java.util.Arrays";
/// Annotations of classes whose objects a JPA provider manages. Comparing
/// all their fields is wrong: the id changes when an object is saved,
/// reading a lazy collection loads it, and the provider may hand out a
/// proxy of another class. `equals()` is not generated for them.
const ENTITY_ANNOTATIONS: [&str; 2] = ["Entity", "MappedSuperclass"];
/// The package of Lombok's annotations.
const LOMBOK: &str = "lombok";
/// The indent of a file that shows none.
const DEFAULT_INDENT: &str = "    ";
/// Names a parameter cannot have.
const KEYWORDS: &[&str] = &[
    "abstract",
    "assert",
    "boolean",
    "break",
    "byte",
    "case",
    "catch",
    "char",
    "class",
    "const",
    "continue",
    "default",
    "do",
    "double",
    "else",
    "enum",
    "extends",
    "false",
    "final",
    "finally",
    "float",
    "for",
    "goto",
    "if",
    "implements",
    "import",
    "instanceof",
    "int",
    "interface",
    "long",
    "native",
    "new",
    "null",
    "package",
    "private",
    "protected",
    "public",
    "return",
    "short",
    "static",
    "strictfp",
    "super",
    "switch",
    "synchronized",
    "this",
    "throw",
    "throws",
    "transient",
    "true",
    "try",
    "void",
    "volatile",
    "while",
];

/// Whether a `textDocument/codeAction` request asks for any kind of action
/// this module offers (`context.only` leaves them out when the editor wants,
/// for example, only `source.organizeImports` on save).
pub fn may_offer(params: &Value) -> bool {
    KINDS.iter().any(|kind| is_requested(kind, params))
}

/// The code actions for a `textDocument/codeAction` request with `params`
/// in the file `uri`, whose text is `text` and whose symbols are `symbols`.
pub fn actions(text: &str, uri: &str, symbols: &Value, params: &Value) -> Vec<Value> {
    let cursor = params.pointer("/range/start").and_then(symbols::position);
    let class = cursor.and_then(|cursor| Class::at(text, uri, symbols, cursor));
    let actions = class.map(|class| class.actions()).unwrap_or_default();
    let is_wanted = |action: &Value| {
        let kind = action["kind"].as_str();
        kind.is_some_and(|kind| is_requested(kind, params))
    };
    actions.into_iter().filter(is_wanted).collect()
}

/// `context.only` lists kinds by prefix: `source` asks for
/// `source.generate.accessors` too. Without it every kind is wanted.
pub fn is_requested(kind: &str, params: &Value) -> bool {
    let Some(only) = params.pointer("/context/only").and_then(Value::as_array) else {
        return true;
    };
    let includes = |requested: &str| {
        let rest = kind.strip_prefix(requested);
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    };
    only.iter().filter_map(Value::as_str).any(includes)
}

// --- The class the cursor is in ---

/// A generated member: its lines, each with its depth inside the member.
pub type Member = Vec<(usize, String)>;

struct Field<'a> {
    name: &'a str,
    type_name: &'a str,
    is_static: bool,
    is_final: bool,
    has_initializer: bool,
    under_cursor: bool,
    /// What Lombok generates for this field alone (`@Getter` on it).
    lombok: Lombok,
}

/// What Lombok generates from the annotations of a class or a field.
/// Accessors are left to Lombok also where it is told not to write them
/// (`@Getter(AccessLevel.NONE)`): the field is meant to have none.
#[derive(Clone, Copy, Default)]
struct Lombok {
    getters: bool,
    setters: bool,
    constructor: bool,
    required_args_constructor: bool,
    no_args_constructor: bool,
    /// A constructor annotation is on the class. Without one, `@Data` and
    /// `@Value` write their constructor only for a class that has none.
    explicit_constructor: bool,
    builder: bool,
    equals_and_hash_code: bool,
    /// `@Value` makes every field final.
    final_fields: bool,
}

struct Class<'a> {
    text: &'a str,
    uri: &'a str,
    name: &'a str,
    /// How many type parameters the class declares.
    type_parameters: usize,
    is_enum: bool,
    is_entity: bool,
    is_abstract: bool,
    /// What Lombok generates for the whole class.
    lombok: Lombok,
    fields: Vec<Field<'a>>,
    methods: Vec<&'a str>,
    /// The names of the types declared in the class.
    types: Vec<&'a str>,
    /// The parameter lists of the constructors, as the server shows them
    /// (`(String, long)`).
    constructors: Vec<&'a str>,
    layout: Layout,
}

/// Where generated members go and how they are indented.
pub struct Layout {
    /// Where the members are inserted.
    pub offset: usize,
    /// Text put before and after the members.
    before: &'static str,
    after: String,
    member_indent: String,
    /// One level of indentation.
    unit: String,
}

impl<'a> Class<'a> {
    /// The innermost class or enum at `cursor`. Interfaces and records have
    /// nothing to generate.
    fn at(text: &'a str, uri: &'a str, symbols: &'a Value, cursor: Position) -> Option<Self> {
        let class = innermost_type(symbols.as_array()?, cursor)?;
        let kind = symbols::kind(class)?;
        if !matches!(kind, symbols::CLASS | symbols::ENUM) {
            return None;
        }
        let name = symbols::name(class)?;
        let start = offset_at(text, class.pointer("/range/start")?)?;
        let name_offset = offset_at(text, class.pointer("/selectionRange/start")?)?;
        let code = code_only(text, &hidden_regions(text));
        let members = symbols::children(class);
        let of_kind = |wanted: u64| {
            members
                .iter()
                .filter(move |member| symbols::kind(member) == Some(wanted))
        };
        let class_declaration = declaration(code.get(..name_offset)?, start);
        Some(Self {
            text,
            uri,
            name,
            type_parameters: type_parameter_count(code.get(name_offset + name.len()..)?),
            is_enum: kind == symbols::ENUM,
            is_entity: is_entity(class_declaration),
            is_abstract: class_declaration
                .split_whitespace()
                .any(|word| word == "abstract"),
            lombok: Lombok::of_class(class_declaration, &code),
            fields: of_kind(symbols::FIELD)
                .filter_map(|field| Field::read(field, text, &code, cursor))
                .collect(),
            methods: of_kind(symbols::METHOD).filter_map(symbols::name).collect(),
            types: members
                .iter()
                .filter(|member| symbols::kind(member).is_some_and(symbols::is_type_kind))
                .filter_map(symbols::name)
                .collect(),
            constructors: of_kind(symbols::CONSTRUCTOR).map(symbols::detail).collect(),
            layout: Layout::of(text, class)?,
        })
    }
}

/// The annotations, modifiers and type in front of a declared name, which
/// `before_name` ends at. The name's symbol starts at `symbol_start`, with
/// its annotations. Where the symbol starts later (the second name of
/// `int a, b;` is a symbol of its own), the declaration reaches back to the
/// end of the previous one.
fn declaration(before_name: &str, symbol_start: usize) -> &str {
    let start = symbol_start.min(after_last_boundary(before_name));
    before_name.get(start..).unwrap_or("")
}

/// Whether one of [`ENTITY_ANNOTATIONS`] is among the annotations of a
/// class `declaration`.
fn is_entity(declaration: &str) -> bool {
    annotations(declaration)
        .iter()
        .filter_map(|name| name.rsplit('.').next())
        .any(|name| ENTITY_ANNOTATIONS.contains(&name))
}

/// The names of the annotations in a `declaration` without comments and
/// literals, as written (`Data`, `lombok.Data`). Annotations inside the
/// arguments of another one are not listed.
fn annotations(declaration: &str) -> Vec<&str> {
    let is_name = |character: char| character.is_alphanumeric() || "_$.".contains(character);
    let mut found = Vec::new();
    let mut rest = declaration;
    while let Some(at) = rest.find('@') {
        let after = &rest[at + 1..];
        let name_end = after
            .find(|character| !is_name(character))
            .unwrap_or(after.len());
        let name = after[..name_end].trim_end_matches('.');
        rest = &after[name_end..];
        if let Some(arguments) = rest.trim_start().strip_prefix('(') {
            let close = closing_parenthesis(arguments).unwrap_or(arguments.len());
            rest = arguments.get(close + 1..).unwrap_or("");
        }
        if !name.is_empty() && name != "interface" {
            found.push(name);
        }
    }
    found
}

/// Where the parenthesis that `text` is inside of closes.
fn closing_parenthesis(text: &str) -> Option<usize> {
    let mut depth = 0;
    for (index, character) in text.char_indices() {
        match character {
            '(' => depth += 1,
            ')' if depth == 0 => return Some(index),
            ')' => depth -= 1,
            _ => {}
        }
    }
    None
}

impl Lombok {
    /// What the Lombok annotations of a class `declaration` make Lombok
    /// generate. `code` is the whole file, whose imports tell whether
    /// `@Data` is Lombok's or another one.
    fn of_class(declaration: &str, code: &str) -> Self {
        Self::of(declaration, code, false)
    }

    /// The same for a field, where only `@Getter` and `@Setter` count
    /// (`@Value` on a field is Spring's).
    fn of_field(declaration: &str, code: &str) -> Self {
        Self::of(declaration, code, true)
    }

    fn of(declaration: &str, code: &str, is_field: bool) -> Self {
        let mut lombok = Self::default();
        for name in annotations(declaration) {
            let Some(name) = lombok_annotation(name, code) else {
                continue;
            };
            if is_field && !matches!(name, "Getter" | "Setter") {
                continue;
            }
            match name {
                "Data" => {
                    lombok.getters = true;
                    lombok.setters = true;
                    lombok.required_args_constructor = true;
                    lombok.equals_and_hash_code = true;
                }
                "Value" => {
                    lombok.getters = true;
                    lombok.constructor = true;
                    lombok.equals_and_hash_code = true;
                    lombok.final_fields = true;
                }
                "Getter" => lombok.getters = true,
                "Setter" => lombok.setters = true,
                "AllArgsConstructor" => {
                    lombok.constructor = true;
                    lombok.explicit_constructor = true;
                }
                "RequiredArgsConstructor" => {
                    lombok.required_args_constructor = true;
                    lombok.explicit_constructor = true;
                }
                "NoArgsConstructor" => {
                    lombok.no_args_constructor = true;
                    lombok.explicit_constructor = true;
                }
                "Builder" | "SuperBuilder" => lombok.builder = true,
                "EqualsAndHashCode" => lombok.equals_and_hash_code = true,
                _ => {}
            }
        }
        lombok
    }
}

/// The simple name of an annotation `name` if it is one of Lombok's:
/// written as `lombok.Data`, or as `Data` in a file that imports
/// `lombok.Data`, or `lombok.*` and no other `Data`.
fn lombok_annotation<'a>(name: &'a str, code: &str) -> Option<&'a str> {
    if let Some(simple) = name
        .strip_prefix(LOMBOK)
        .and_then(|rest| rest.strip_prefix('.'))
    {
        return Some(simple);
    }
    if name.contains('.') {
        return None;
    }
    let mut on_demand = false;
    for import in imports(code) {
        let (package, member) = import.rsplit_once('.').unwrap_or(("", &import));
        if member == name {
            // A single-type import decides, Lombok's or not.
            return (package == LOMBOK).then_some(name);
        }
        on_demand |= package == LOMBOK && member == "*";
    }
    on_demand.then_some(name)
}

/// The names the `import` statements of `code` import (`lombok.Data`,
/// `lombok.*`), without static imports.
fn imports(code: &str) -> impl Iterator<Item = String> + '_ {
    code.split(';').filter_map(|statement| {
        let statement = statement.trim_start().strip_prefix("import")?;
        if !statement.starts_with(char::is_whitespace) {
            return None;
        }
        let name: String = statement.split_whitespace().collect();
        (!name.starts_with("static")).then_some(name)
    })
}

fn innermost_type(symbols: &[Value], cursor: Position) -> Option<&Value> {
    let is_type = |symbol: &&Value| {
        let is_type = symbols::kind(symbol).is_some_and(symbols::is_type_kind);
        is_type && symbols::contains(symbol, cursor)
    };
    let outer = symbols.iter().find(is_type)?;
    innermost_type(symbols::children(outer), cursor).or(Some(outer))
}

/// How many type parameters the code after a class name declares
/// (`<K, V extends List<K>>` declares two).
fn type_parameter_count(after_name: &str) -> usize {
    let Some(parameters) = after_name.trim_start().strip_prefix('<') else {
        return 0;
    };
    let mut depth = 1;
    let mut count = 1;
    for character in parameters.chars() {
        match character {
            '<' => depth += 1,
            '>' if depth == 1 => return count,
            '>' => depth -= 1,
            ',' if depth == 1 => count += 1,
            _ => {}
        }
    }
    0
}

impl<'a> Field<'a> {
    /// A field from its symbol. The symbol does not say whether the field
    /// is static or final, so that is read from the declaration in front of
    /// the name; `code` is the text without comments and literals.
    fn read(symbol: &'a Value, text: &str, code: &str, cursor: Position) -> Option<Self> {
        let name = symbols::name(symbol)?;
        let type_name = symbols::declared_type(symbol);
        let start = offset_at(text, symbol.pointer("/range/start")?)?;
        let name_offset = offset_at(text, symbol.pointer("/selectionRange/start")?)?;
        let declaration = declaration(code.get(..name_offset)?, start);
        let has_modifier =
            |modifier: &str| declaration.split_whitespace().any(|word| word == modifier);
        (!type_name.is_empty()).then(|| Self {
            name,
            type_name,
            is_static: has_modifier("static"),
            is_final: has_modifier("final"),
            has_initializer: symbols::has_initializer(symbol),
            under_cursor: symbols::contains(symbol, cursor),
            lombok: Lombok::of_field(declaration, code),
        })
    }

    /// The property the field stands for: `isDone` of a boolean is `Done`.
    fn property(&self) -> &str {
        let is_boolean = matches!(self.type_name, "boolean" | "Boolean");
        let without_is = self.name.strip_prefix("is");
        match without_is.filter(|rest| rest.starts_with(char::is_uppercase)) {
            Some(rest) if is_boolean => rest,
            _ => self.name,
        }
    }

    fn getter_name(&self) -> String {
        let prefix = if self.type_name == "boolean" {
            "is"
        } else {
            "get"
        };
        format!("{prefix}{}", capitalized(self.property()))
    }

    fn setter_name(&self) -> String {
        format!("set{}", capitalized(self.property()))
    }

    /// The setter's parameter: the property, or the field's own name where
    /// the property is a keyword (`isNew`).
    fn parameter(&self) -> String {
        let parameter = decapitalized(self.property());
        if KEYWORDS.contains(&parameter.as_str()) {
            self.name.to_string()
        } else {
            parameter
        }
    }

    fn is_array(&self) -> bool {
        self.type_name.ends_with("[]")
    }

    /// The builder's field that says whether it was given this field. Only
    /// a field with an initializer has one: its value stays unless given.
    fn builder_flag(&self) -> Option<String> {
        self.has_initializer.then(|| format!("{}Set", self.name))
    }

    /// The expression comparing the field with that of `other`.
    fn comparison(&self, other: &str) -> String {
        let name = self.name;
        match self.type_name {
            "boolean" | "byte" | "short" | "int" | "long" | "char" => {
                format!("{name} == {other}.{name}")
            }
            "float" => format!("Float.compare({name}, {other}.{name}) == 0"),
            "double" => format!("Double.compare({name}, {other}.{name}) == 0"),
            nested if nested.ends_with("[][]") => {
                format!("Arrays.deepEquals({name}, {other}.{name})")
            }
            _ if self.is_array() => format!("Arrays.equals({name}, {other}.{name})"),
            _ => format!("Objects.equals({name}, {other}.{name})"),
        }
    }

    /// The field as an argument of `Objects.hash`.
    fn hash_argument(&self) -> String {
        if self.type_name.ends_with("[][]") {
            format!("Arrays.deepHashCode({})", self.name)
        } else if self.is_array() {
            format!("Arrays.hashCode({})", self.name)
        } else {
            self.name.to_string()
        }
    }
}

/// Bean names keep a leading run of capitals: `name` is `Name`, but `URL`
/// and `aName` stay as they are.
fn capitalized(name: &str) -> String {
    with_first(name, |first| first.to_uppercase().collect())
}

fn decapitalized(name: &str) -> String {
    with_first(name, |first| first.to_lowercase().collect())
}

fn with_first(name: &str, change: impl Fn(char) -> String) -> String {
    let mut characters = name.chars();
    let (Some(first), second) = (characters.next(), characters.next()) else {
        return String::new();
    };
    if second.is_some_and(char::is_uppercase) {
        return name.to_string();
    }
    format!("{}{}", change(first), &name[first.len_utf8()..])
}

/// A type without its type arguments and spaces: how the parameter lists of
/// two constructors are compared.
fn erased(type_name: &str) -> String {
    let mut depth = 0;
    let mut erased = String::new();
    for character in type_name.chars() {
        match character {
            '<' => depth += 1,
            '>' => depth -= 1,
            _ if depth == 0 && !character.is_whitespace() => erased.push(character),
            _ => {}
        }
    }
    erased
}

impl Layout {
    /// Members go in front of the closing brace of `class`: on new lines
    /// above it when it stands alone on its line, otherwise right before it.
    fn of(text: &str, class: &Value) -> Option<Self> {
        let start = offset_at(text, class.pointer("/range/start")?)?;
        let end = offset_at(text, class.pointer("/range/end")?)?;
        let class_indent = indent_at(text, start);
        let unit = indent_unit(text, class, class_indent);
        Self::before_brace(text, end.checked_sub(1)?, class_indent, unit)
    }

    /// The layout of a class body from the `{` at `open_brace` to the `}` at
    /// `brace`. The class is indented like its closing brace where that
    /// stands alone on its line, since the opening one may be on a wrapped
    /// line of the header, and else like the line of the opening brace. One
    /// level of indentation is what the body's first indented line has more,
    /// or `fallback_unit` in an empty body.
    pub fn of_body(
        text: &str,
        open_brace: usize,
        brace: usize,
        fallback_unit: Option<&str>,
    ) -> Option<Self> {
        let body = text.get(open_brace + 1..brace)?;
        let class_indent = if stands_alone(text, brace) {
            indent_at(text, brace)
        } else {
            indent_at(text, open_brace)
        };
        let shown = body.lines().skip(1).find_map(|line| {
            let code = line.trim_start_matches([' ', '\t']);
            let indent = &line[..line.len() - code.len()];
            let unit = indent.strip_prefix(class_indent)?;
            (!code.is_empty() && !unit.is_empty()).then(|| unit.to_string())
        });
        let unit = shown
            .or_else(|| fallback_unit.map(str::to_string))
            .unwrap_or_else(|| DEFAULT_INDENT.to_string());
        Self::before_brace(text, brace, class_indent, unit)
    }

    fn before_brace(text: &str, brace: usize, class_indent: &str, unit: String) -> Option<Self> {
        if text.as_bytes().get(brace) != Some(&b'}') {
            return None;
        }
        let brace_line = line_start(text, brace);
        let (offset, before, after) = if stands_alone(text, brace) {
            let separator = if needs_blank_line(&text[..brace_line]) {
                "\n"
            } else {
                ""
            };
            (brace_line, separator, String::new())
        } else {
            (brace, "\n", class_indent.to_string())
        };
        Some(Self {
            offset,
            before,
            after,
            member_indent: format!("{class_indent}{unit}"),
            unit,
        })
    }

    /// The members as text, a blank line between them.
    pub fn rendered(&self, members: &[Member]) -> String {
        let line = |(depth, code): &(usize, String)| {
            if code.is_empty() {
                return "\n".to_string();
            }
            format!("{}{}{code}\n", self.member_indent, self.unit.repeat(*depth))
        };
        let members: Vec<String> = members
            .iter()
            .map(|member| member.iter().map(line).collect())
            .collect();
        format!("{}{}{}", self.before, members.join("\n"), self.after)
    }
}

/// Whether only white space precedes `offset` on its line.
fn stands_alone(text: &str, offset: usize) -> bool {
    text[line_start(text, offset)..offset].trim().is_empty()
}

fn line_start(text: &str, offset: usize) -> usize {
    text[..offset].rfind('\n').map_or(0, |index| index + 1)
}

/// The indentation of the line `offset` is on.
fn indent_at(text: &str, offset: usize) -> &str {
    let line = &text[line_start(text, offset)..];
    let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
    &line[..indent]
}

/// One level of indentation: what the first member on a line of its own
/// has more than the class.
fn indent_unit(text: &str, class: &Value, class_indent: &str) -> String {
    let class_line = class.pointer("/range/start").and_then(symbols::position);
    let unit_of = |member: &Value| {
        let start = member.pointer("/range/start")?;
        let on_own_line = symbols::position(start)?.0 > class_line?.0;
        let indent = indent_at(text, offset_at(text, start)?);
        let unit = indent.strip_prefix(class_indent)?;
        (on_own_line && !unit.is_empty()).then(|| unit.to_string())
    };
    let shown = symbols::children(class).iter().find_map(unit_of);
    shown.unwrap_or_else(|| DEFAULT_INDENT.to_string())
}

/// Whether the text above the closing brace ends with a member, which the
/// generated ones are set apart from by a blank line.
fn needs_blank_line(above: &str) -> bool {
    let last_line = above.strip_suffix('\n').unwrap_or(above);
    let last_line = last_line.rsplit('\n').next().unwrap_or("").trim();
    !last_line.is_empty() && !last_line.ends_with('{')
}

// --- The actions ---

impl Class<'_> {
    fn actions(&self) -> Vec<Value> {
        let mut actions = Vec::new();
        for field in self.fields.iter().filter(|field| field.under_cursor) {
            let name = field.name;
            let titles = [
                format!("Generate getter and setter for '{name}'"),
                format!("Generate getter for '{name}'"),
                format!("Generate setter for '{name}'"),
            ];
            actions.extend(self.accessor_actions(&[field], titles));
        }
        let fields: Vec<&Field> = self.fields.iter().collect();
        let titles = [
            "Generate getters and setters".to_string(),
            "Generate getters".to_string(),
            "Generate setters".to_string(),
        ];
        actions.extend(self.accessor_actions(&fields, titles));
        actions.extend(self.constructor_action());
        actions.extend(self.required_args_constructor_action());
        actions.extend(self.no_args_constructor_action());
        actions.extend(self.equals_and_hash_code_action());
        actions.extend(self.builder_action());
        actions
    }

    /// Up to three actions for the accessors `fields` still lack: both
    /// kinds together, the getters, the setters. `titles` names them in
    /// that order.
    fn accessor_actions(&self, fields: &[&Field], titles: [String; 3]) -> Vec<Value> {
        let getters: Vec<Member> = fields
            .iter()
            .filter_map(|field| self.getter(field))
            .collect();
        let setters: Vec<Member> = fields
            .iter()
            .filter_map(|field| self.setter(field))
            .collect();
        let both: Vec<Member> = fields
            .iter()
            .flat_map(|field| [self.getter(field), self.setter(field)])
            .flatten()
            .collect();
        let [both_title, getters_title, setters_title] = titles;
        let mut actions = Vec::new();
        if !getters.is_empty() && !setters.is_empty() {
            actions.push(self.action(both_title, ACCESSORS, &both, &[]));
        }
        if !getters.is_empty() {
            actions.push(self.action(getters_title, ACCESSORS, &getters, &[]));
        }
        if !setters.is_empty() {
            actions.push(self.action(setters_title, ACCESSORS, &setters, &[]));
        }
        actions
    }

    fn has_method(&self, name: &str) -> bool {
        self.methods.contains(&name)
    }

    /// Whether a field is final, also when `@Value` makes it so.
    fn is_final(&self, field: &Field) -> bool {
        field.is_final || self.lombok.final_fields
    }

    /// Whether the getter of `field` is up to Lombok, from an annotation on
    /// the field or on the class.
    fn lombok_getter(&self, field: &Field) -> bool {
        field.lombok.getters || self.lombok.getters
    }

    fn lombok_setter(&self, field: &Field) -> bool {
        field.lombok.setters || self.lombok.setters
    }

    fn getter(&self, field: &Field) -> Option<Member> {
        let name = field.getter_name();
        if field.is_static || self.has_method(&name) || self.lombok_getter(field) {
            return None;
        }
        Some(vec![
            (0, format!("public {} {name}() {{", field.type_name)),
            (1, format!("return {};", field.name)),
            (0, "}".to_string()),
        ])
    }

    /// A final field has no setter.
    fn setter(&self, field: &Field) -> Option<Member> {
        let name = field.setter_name();
        let is_skipped = field.is_static || self.is_final(field) || self.lombok_setter(field);
        if is_skipped || self.has_method(&name) {
            return None;
        }
        let parameter = field.parameter();
        let type_name = field.type_name;
        Some(vec![
            (0, format!("public void {name}({type_name} {parameter}) {{")),
            (1, format!("this.{} = {parameter};", field.name)),
            (0, "}".to_string()),
        ])
    }

    /// A constructor that sets every field an object can be given: static
    /// fields and final ones with an initializer are left out. Not offered
    /// when a constructor with these parameter types exists, or when Lombok
    /// writes it (`@AllArgsConstructor`, `@Value`).
    fn constructor_action(&self) -> Option<Value> {
        if self.lombok.constructor {
            return None;
        }
        let fields = self.settable_fields();
        if fields.is_empty() {
            return None;
        }
        self.constructor_over(&fields, "Generate constructor")
    }

    /// A constructor for the final fields without an initializer, which an
    /// object must be given (Spring's constructor injection). Not offered
    /// when these are all the settable fields: the constructor above covers
    /// them.
    fn required_args_constructor_action(&self) -> Option<Value> {
        if self.lombok.required_args_constructor {
            return None;
        }
        let fields = self.required_fields();
        if fields.is_empty() || fields.len() == self.settable_fields().len() {
            return None;
        }
        self.constructor_over(&fields, "Generate constructor for final fields")
    }

    /// A constructor without parameters, which JPA and many frameworks need
    /// next to the others. Only offered when the class has a constructor
    /// (otherwise Java adds this one) and no final field that needs a value.
    fn no_args_constructor_action(&self) -> Option<Value> {
        let has_constructor = !self.constructors.is_empty() || self.lombok.constructor;
        let is_needless = self.lombok.no_args_constructor || !has_constructor;
        if is_needless || self.is_enum || !self.required_fields().is_empty() {
            return None;
        }
        self.constructor_over(&[], "Generate constructor without parameters")
    }

    /// The instance fields an object can be given: static fields and final
    /// ones with an initializer are left out.
    fn settable_fields(&self) -> Vec<&Field<'_>> {
        let is_fixed = |field: &Field| field.is_static || (field.is_final && field.has_initializer);
        self.fields
            .iter()
            .filter(|field| !is_fixed(field))
            .collect()
    }

    /// The instance fields that must be set in every constructor.
    fn required_fields(&self) -> Vec<&Field<'_>> {
        self.settable_fields()
            .into_iter()
            .filter(|field| self.is_final(field))
            .collect()
    }

    /// A constructor setting `fields`, unless one with their types exists.
    fn constructor_over(&self, fields: &[&Field], title: &str) -> Option<Value> {
        let types: Vec<String> = fields.iter().map(|field| erased(field.type_name)).collect();
        let exists = |parameters: &&str| {
            let erased = erased(parameters);
            let existing = erased.trim_matches(['(', ')']).split(',');
            existing
                .filter(|parameter| !parameter.is_empty())
                .eq(types.iter().map(String::as_str))
        };
        if self.constructors.iter().any(exists) {
            return None;
        }
        let parameters: Vec<String> = fields
            .iter()
            .map(|field| format!("{} {}", field.type_name, field.name))
            .collect();
        let visibility = self.constructor_visibility(fields.is_empty());
        let mut member = vec![(
            0,
            format!("{visibility}{}({}) {{", self.name, parameters.join(", ")),
        )];
        member.extend(
            fields
                .iter()
                .map(|field| (1, format!("this.{0} = {0};", field.name))),
        );
        member.push((0, "}".to_string()));
        Some(self.action(title.into(), CONSTRUCTORS, &[member], &[]))
    }

    /// Enum constructors take no modifier; an entity's constructor without
    /// parameters is for JPA only, so it stays `protected`.
    fn constructor_visibility(&self, is_no_args: bool) -> &'static str {
        if self.is_enum {
            ""
        } else if is_no_args && self.is_entity {
            "protected "
        } else {
            "public "
        }
    }

    /// A static nested `Builder` with a method per settable field, a
    /// `builder()` method and a private constructor that takes the builder.
    /// Not offered for enums, abstract or generic classes, when a `Builder`
    /// or `builder()` exists, when Lombok writes one, or when the builder's
    /// constructor would take away one Lombok writes.
    fn builder_action(&self) -> Option<Value> {
        let exists = self.types.contains(&"Builder") || self.has_method("builder");
        let is_unfit = self.is_enum || self.is_abstract || self.type_parameters > 0;
        let fields = self.settable_fields();
        let clashes = fields.iter().any(|field| field.name == "build") || flags_clash(&fields);
        let is_lomboks = self.lombok.builder || self.loses_lombok_constructor();
        if exists || is_unfit || clashes || is_lomboks || fields.is_empty() {
            return None;
        }
        let mut members = vec![
            builder_method(),
            self.builder_constructor(&fields),
            self.builder_class(&fields),
        ];
        if let Some(default) = self.kept_default_constructor() {
            members.insert(1, default);
        }
        Some(self.action("Generate builder".into(), BUILDER, &members, &[]))
    }

    /// Whether the class has a constructor: its own, or one Lombok writes
    /// whatever else the class declares.
    fn has_constructor(&self) -> bool {
        !self.constructors.is_empty() || self.lombok.explicit_constructor
    }

    /// `@Data` and `@Value` write a constructor with parameters only for a
    /// class without constructors. One more constructor and it is gone,
    /// with the code that calls it.
    fn loses_lombok_constructor(&self) -> bool {
        let writes_one = self.lombok.constructor || self.lombok.required_args_constructor;
        writes_one && !self.has_constructor() && !self.required_fields().is_empty()
    }

    /// The builder's constructor would take away the one Java adds to a
    /// class without constructors, which `new X()` and JPA use. Written out,
    /// it stays, `public` as before also in an entity.
    fn kept_default_constructor(&self) -> Option<Member> {
        if self.has_constructor() || !self.required_fields().is_empty() {
            return None;
        }
        Some(vec![
            (0, format!("public {}() {{", self.name)),
            (0, "}".to_string()),
        ])
    }

    /// The constructor that takes the builder. A field with an initializer
    /// is only set when the builder was given a value for it; otherwise it
    /// would lose the initializer's.
    fn builder_constructor(&self, fields: &[&Field]) -> Member {
        let mut member = vec![(0, format!("private {}(Builder builder) {{", self.name))];
        for field in fields {
            let assignment = format!("this.{0} = builder.{0};", field.name);
            let Some(flag) = field.builder_flag() else {
                member.push((1, assignment));
                continue;
            };
            member.extend([
                (1, format!("if (builder.{flag}) {{")),
                (2, assignment),
                (1, "}".to_string()),
            ]);
        }
        member.push((0, "}".to_string()));
        member
    }

    fn builder_class(&self, fields: &[&Field]) -> Member {
        let mut member = vec![(0, "public static final class Builder {".to_string())];
        for field in fields {
            member.push((1, format!("private {} {};", field.type_name, field.name)));
            let flag = field.builder_flag();
            member.extend(flag.map(|flag| (1, format!("private boolean {flag};"))));
        }
        member.extend([
            (0, String::new()),
            (1, "private Builder() {".to_string()),
            (1, "}".to_string()),
        ]);
        for field in fields {
            member.push((0, String::new()));
            member.extend(builder_setter(field));
        }
        member.extend([
            (0, String::new()),
            (1, format!("public {} build() {{", self.name)),
            (2, format!("return new {}(this);", self.name)),
            (1, "}".to_string()),
            (0, "}".to_string()),
        ]);
        member
    }

    /// `equals()` and `hashCode()` over the instance fields; not offered
    /// for enums, for JPA entities, when one of the two exists or when
    /// Lombok writes them (`@Data`, `@Value`, `@EqualsAndHashCode`).
    fn equals_and_hash_code_action(&self) -> Option<Value> {
        let fields: Vec<&Field> = self
            .fields
            .iter()
            .filter(|field| !field.is_static)
            .collect();
        let exists = self.has_method("equals") || self.has_method("hashCode");
        let is_written = exists || self.lombok.equals_and_hash_code;
        if self.is_enum || self.is_entity || is_written || fields.is_empty() {
            return None;
        }
        let members = [self.equals(&fields), hash_code(&fields)];
        let uses_arrays = fields.iter().any(|field| field.is_array());
        let imports: &[&str] = if uses_arrays {
            &[OBJECTS, ARRAYS]
        } else {
            &[OBJECTS]
        };
        let title = "Generate equals() and hashCode()".to_string();
        Some(self.action(title, EQUALS_AND_HASH_CODE, &members, imports))
    }

    fn equals(&self, fields: &[&Field]) -> Member {
        let object = self.unused_name(&["o", "obj", "object"]);
        let other = self.unused_name(&["that", "other", "another"]);
        let other_type = match self.type_parameters {
            0 => self.name.to_string(),
            count => format!("{}<{}>", self.name, vec!["?"; count].join(", ")),
        };
        let mut member = vec![
            (0, "@Override".to_string()),
            (0, format!("public boolean equals(Object {object}) {{")),
            (1, format!("if (this == {object}) {{")),
            (2, "return true;".to_string()),
            (1, "}".to_string()),
            (
                1,
                format!("if ({object} == null || getClass() != {object}.getClass()) {{"),
            ),
            (2, "return false;".to_string()),
            (1, "}".to_string()),
            (
                1,
                format!("{other_type} {other} = ({other_type}) {object};"),
            ),
        ];
        let last = fields.len() - 1;
        for (index, field) in fields.iter().enumerate() {
            let (depth, start) = if index == 0 { (1, "return") } else { (3, "&&") };
            let end = if index == last { ";" } else { "" };
            member.push((depth, format!("{start} {}{end}", field.comparison(other))));
        }
        member.push((0, "}".to_string()));
        member
    }

    /// The first of `candidates` that is not a field, so a local name does
    /// not hide one.
    fn unused_name(&self, candidates: &[&'static str]) -> &'static str {
        let is_field = |name: &str| self.fields.iter().any(|field| field.name == name);
        let mut names = candidates.iter().copied();
        names.find(|name| !is_field(name)).unwrap_or("other")
    }

    /// A code action that inserts `members` and imports `imports`.
    fn action(&self, title: String, kind: &str, members: &[Member], imports: &[&str]) -> Value {
        let position = position_at(self.text, self.layout.offset);
        let insertion = json!({
            "range": { "start": position, "end": position },
            "newText": self.layout.rendered(members),
        });
        let edits: Vec<Value> = imports_edit(self.text, imports)
            .into_iter()
            .chain([insertion])
            .collect();
        let uri = self.uri;
        json!({ "title": title, "kind": kind, "edit": { "changes": { uri: edits } } })
    }
}

/// Whether a field is named like the builder's flag of another one.
fn flags_clash(fields: &[&Field]) -> bool {
    let flags: Vec<String> = fields
        .iter()
        .filter_map(|field| field.builder_flag())
        .collect();
    fields
        .iter()
        .any(|field| flags.iter().any(|flag| flag == field.name))
}

/// The builder's method that takes the value of `field`, one level inside
/// the builder.
fn builder_setter(field: &Field) -> Member {
    let (type_name, name) = (field.type_name, field.name);
    let mut member = vec![
        (1, format!("public Builder {name}({type_name} {name}) {{")),
        (2, format!("this.{name} = {name};")),
    ];
    let flag = field.builder_flag();
    member.extend(flag.map(|flag| (2, format!("this.{flag} = true;"))));
    member.extend([(2, "return this;".to_string()), (1, "}".to_string())]);
    member
}

fn builder_method() -> Member {
    vec![
        (0, "public static Builder builder() {".to_string()),
        (1, "return new Builder();".to_string()),
        (0, "}".to_string()),
    ]
}

fn hash_code(fields: &[&Field]) -> Member {
    let arguments: Vec<String> = fields.iter().map(|field| field.hash_argument()).collect();
    vec![
        (0, "@Override".to_string()),
        (0, "public int hashCode() {".to_string()),
        (1, format!("return Objects.hash({});", arguments.join(", "))),
        (0, "}".to_string()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::position_after;

    const URI: &str = "file:///p/Customer.java";

    /// A symbol whose range is `declaration` in `text` and whose name
    /// stands inside it.
    fn symbol(text: &str, kind: u64, name: &str, detail: &str, declaration: &str) -> Value {
        let start = text.find(declaration).unwrap();
        let name_at = start + declaration.find(name).unwrap();
        json!({
            "name": name,
            "kind": kind,
            "detail": detail,
            "range": {
                "start": position_at(text, start),
                "end": position_at(text, start + declaration.len())
            },
            "selectionRange": {
                "start": position_at(text, name_at),
                "end": position_at(text, name_at + name.len())
            },
        })
    }

    fn with_children(mut symbol: Value, children: Vec<Value>) -> Value {
        symbol["children"] = json!(children);
        symbol
    }

    /// A type symbol spanning from `start` to the last `}` of `text`.
    fn type_symbol(text: &str, kind: u64, name: &str, start: &str, members: Vec<Value>) -> Value {
        let from = text.find(start).unwrap();
        let declaration = &text[from..=text.rfind('}').unwrap()];
        with_children(symbol(text, kind, name, "", declaration), members)
    }

    fn field(text: &str, name: &str, detail: &str, declaration: &str) -> Value {
        symbol(text, symbols::FIELD, name, detail, declaration)
    }

    fn params_after(text: &str, marker: &str) -> Value {
        let position = position_after(text, marker);
        json!({ "range": { "start": position, "end": position }, "context": { "diagnostics": [] } })
    }

    fn titles(actions: &[Value]) -> Vec<&str> {
        actions
            .iter()
            .map(|action| action["title"].as_str().unwrap())
            .collect()
    }

    /// `text` after the edit of the action titled `title`.
    fn applied(text: &str, actions: &[Value], title: &str) -> String {
        let action = actions
            .iter()
            .find(|action| action["title"] == title)
            .unwrap();
        let mut edits: Vec<(usize, &str)> = action["edit"]["changes"][URI]
            .as_array()
            .unwrap()
            .iter()
            .map(|edit| {
                assert_eq!(edit["range"]["start"], edit["range"]["end"]);
                let offset = offset_at(text, &edit["range"]["start"]).unwrap();
                (offset, edit["newText"].as_str().unwrap())
            })
            .collect();
        edits.sort_by_key(|(offset, _)| std::cmp::Reverse(*offset));
        let mut text = text.to_string();
        for (offset, new_text) in edits {
            text.insert_str(offset, new_text);
        }
        text
    }

    const CUSTOMER: &str = "package shop;

import java.util.List;

public class Customer {
    public static final int MAX = 3;
    private final long id = 1;
    private String name;
    private boolean active, hidden;
    private List<String> tags;

    public Customer(String name) {
        this.name = name;
    }

    public String getName() {
        return name;
    }
}
";

    fn customer_symbols() -> Value {
        let text = CUSTOMER;
        let members = vec![
            field(text, "MAX", ": int = 3", "public static final int MAX = 3"),
            field(text, "id", ": long = 1", "private final long id = 1"),
            field(text, "name", ": String", "private String name"),
            field(text, "active", ": boolean", "private boolean active"),
            field(text, "hidden", ": boolean", "hidden"),
            field(text, "tags", ": List<String>", "private List<String> tags"),
            symbol(
                text,
                symbols::CONSTRUCTOR,
                "Customer",
                "(String)",
                "public Customer(String name)",
            ),
            symbol(
                text,
                symbols::METHOD,
                "getName",
                "(): String",
                "public String getName()",
            ),
        ];
        json!([type_symbol(
            text,
            symbols::CLASS,
            "Customer",
            "public class",
            members
        )])
    }

    fn customer_actions(marker: &str) -> Vec<Value> {
        actions(
            CUSTOMER,
            URI,
            &customer_symbols(),
            &params_after(CUSTOMER, marker),
        )
    }

    #[test]
    fn a_class_offers_what_it_lacks() {
        assert_eq!(
            titles(&customer_actions("return name;")),
            [
                "Generate getters and setters",
                "Generate getters",
                "Generate setters",
                "Generate constructor",
                "Generate constructor without parameters",
                "Generate equals() and hashCode()",
                "Generate builder"
            ]
        );
        // Outside the class there is nothing to add to.
        assert!(customer_actions("package shop;").is_empty());
    }

    #[test]
    fn missing_accessors_are_added_at_the_end_of_the_class() {
        let result = applied(
            CUSTOMER,
            &customer_actions("return name;"),
            "Generate getters and setters",
        );
        let generated = "    public String getName() {
        return name;
    }

    public long getId() {
        return id;
    }

    public void setName(String name) {
        this.name = name;
    }

    public boolean isActive() {
        return active;
    }

    public void setActive(boolean active) {
        this.active = active;
    }

    public boolean isHidden() {
        return hidden;
    }

    public void setHidden(boolean hidden) {
        this.hidden = hidden;
    }

    public List<String> getTags() {
        return tags;
    }

    public void setTags(List<String> tags) {
        this.tags = tags;
    }
}
";
        assert!(result.ends_with(generated), "{result}");
        // The constant, the final field's setter and the existing getter
        // are not generated.
        assert!(!result.contains("getMAX") && !result.contains("setId"));
        assert_eq!(result.matches("getName").count(), 1);
    }

    #[test]
    fn a_field_under_the_cursor_gets_its_own_actions() {
        let on_tags = customer_actions("List<String> ta");
        assert_eq!(
            titles(&on_tags)[..3],
            [
                "Generate getter and setter for 'tags'",
                "Generate getter for 'tags'",
                "Generate setter for 'tags'"
            ]
        );
        let result = applied(CUSTOMER, &on_tags, "Generate setter for 'tags'");
        assert!(result.ends_with(
            "    }\n\n    public void setTags(List<String> tags) {\n        this.tags = tags;\n    }\n}\n"
        ));
        // The second name of a declaration is a field of its own.
        assert_eq!(
            titles(&customer_actions("active, hid"))[0],
            "Generate getter and setter for 'hidden'"
        );
        // A final field has only a getter, an existing getter is not offered.
        assert_eq!(
            titles(&customer_actions("final long i"))[0],
            "Generate getter for 'id'"
        );
        assert_eq!(
            titles(&customer_actions("private String na"))[0],
            "Generate setter for 'name'"
        );
    }

    #[test]
    fn the_constructor_takes_the_fields_that_can_be_set() {
        let result = applied(
            CUSTOMER,
            &customer_actions("return name;"),
            "Generate constructor",
        );
        assert!(result.ends_with(
            "    public Customer(String name, boolean active, boolean hidden, List<String> tags) {
        this.name = name;
        this.active = active;
        this.hidden = hidden;
        this.tags = tags;
    }
}
"
        ));
    }

    #[test]
    fn equals_and_hash_code_compare_by_type_and_import_what_they_use() {
        let result = applied(
            CUSTOMER,
            &customer_actions("return name;"),
            "Generate equals() and hashCode()",
        );
        assert!(result.contains("import java.util.Objects;\nimport java.util.List;\n"));
        assert!(result.ends_with(
            "    @Override
    public boolean equals(Object o) {
        if (this == o) {
            return true;
        }
        if (o == null || getClass() != o.getClass()) {
            return false;
        }
        Customer that = (Customer) o;
        return id == that.id
                && Objects.equals(name, that.name)
                && active == that.active
                && hidden == that.hidden
                && Objects.equals(tags, that.tags);
    }

    @Override
    public int hashCode() {
        return Objects.hash(id, name, active, hidden, tags);
    }
}
"
        ));
    }

    #[test]
    fn entities_get_no_equals_over_all_their_fields() {
        let text = "package shop;\n\nimport jakarta.persistence.Entity;\n\n@Entity\n@Table(name = \"customers\", indexes = {@Index(columnList = \"email\")})\npublic class Customer {\n    @Id\n    private Long id;\n}\n";
        let offered = |text: &str, class_start: &str| {
            let members = vec![field(text, "id", ": Long", "private Long id")];
            let class = type_symbol(text, symbols::CLASS, "Customer", class_start, members);
            titles(&actions(
                text,
                URI,
                &json!([class]),
                &params_after(text, "Long i"),
            ))
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        };
        let equals = "Generate equals() and hashCode()".to_string();
        // The server's range for a class starts at its annotations.
        let for_entity = offered(text, "@Entity");
        assert!(!for_entity.contains(&equals));
        assert!(for_entity.contains(&"Generate constructor".to_string()));

        let qualified = text.replace("@Entity", "@jakarta.persistence.Entity(name = \"c\")");
        assert!(!offered(&qualified, "@jakarta").contains(&equals));
        let superclass = text.replace("@Entity", "@MappedSuperclass");
        assert!(!offered(&superclass, "@MappedSuperclass").contains(&equals));
        // A range without the annotations still finds simple ones.
        let simple =
            "import x.Entity;\n\n@Entity\npublic class Customer {\n    private Long id;\n}\n";
        assert!(!offered(simple, "public class").contains(&equals));

        // Other annotations, and the word in a comment, change nothing.
        let embeddable = text.replace("@Entity", "@Embeddable // not an @Entity");
        assert!(offered(&embeddable, "@Embeddable").contains(&equals));
        let other = text.replace("@Entity", "@EntityListeners(Audit.class)");
        assert!(offered(&other, "@EntityListeners").contains(&equals));
    }

    /// The titles offered in a class `Order` with the fields `id` (final)
    /// and `note`, written in `text`, with the cursor after `marker`. The
    /// class's range starts at its first annotation, like the server's.
    fn order_titles(text: &str, marker: &str) -> Vec<String> {
        let members = vec![
            field(text, "id", ": long", "private final long id"),
            field(text, "note", ": String", "private String note"),
        ];
        let start = if text.contains('@') {
            "@"
        } else {
            "public class"
        };
        let class = type_symbol(text, symbols::CLASS, "Order", start, members);
        let found = actions(text, URI, &json!([class]), &params_after(text, marker));
        titles(&found).into_iter().map(str::to_string).collect()
    }

    /// An `Order` with `annotations` on the class, in a file with `imports`.
    fn lombok_order(imports: &str, annotations: &str) -> String {
        format!(
            "package shop;\n\n{imports}\n{annotations}\npublic class Order {{\n    private final long id;\n    private String note;\n}}\n"
        )
    }

    #[test]
    fn what_lombok_generates_is_not_offered() {
        let all = [
            "Generate getters and setters",
            "Generate getters",
            "Generate setters",
            "Generate constructor",
            "Generate equals() and hashCode()",
        ];
        let offered = |imports: &str, annotations: &str| {
            order_titles(&lombok_order(imports, annotations), "String no")
                .into_iter()
                .filter(|title| all.contains(&title.as_str()))
                .collect::<Vec<_>>()
        };
        let lombok = "import lombok.*;";
        assert_eq!(offered("", "@Deprecated"), all);
        assert_eq!(offered(lombok, "@Data"), ["Generate constructor"]);
        assert!(offered(lombok, "@Value").is_empty());
        assert!(offered(
            lombok,
            "@Getter\n@Setter\n@EqualsAndHashCode\n@AllArgsConstructor"
        )
        .is_empty());
        assert_eq!(
            offered(lombok, "@Getter @NoArgsConstructor"),
            [
                "Generate setters",
                "Generate constructor",
                "Generate equals() and hashCode()"
            ]
        );
        assert_eq!(
            offered("import lombok.Setter;", "@Setter"),
            [
                "Generate getters",
                "Generate constructor",
                "Generate equals() and hashCode()"
            ]
        );
        // Written out, the annotation needs no import.
        assert_eq!(offered("", "@lombok.Data"), ["Generate constructor"]);
        // An annotation of the same name from elsewhere is not Lombok's.
        assert_eq!(offered("import my.Data;", "@Data"), all);
        assert_eq!(offered("import my.Data;\nimport lombok.*;", "@Data"), all);
        assert_eq!(offered("", "@Data"), all);
        assert_eq!(
            offered("import static lombok.AccessLevel.NONE;", "@Data"),
            all
        );
    }

    #[test]
    fn lombok_annotations_on_a_field_count_for_that_field() {
        let text = "import lombok.Getter;\n\nclass Order {\n    @Getter private final long id;\n    private String note;\n}\n";
        let members = vec![
            field(text, "id", ": long", "@Getter private final long id"),
            field(text, "note", ": String", "private String note"),
        ];
        let class = json!([type_symbol(
            text,
            symbols::CLASS,
            "Order",
            "class Order",
            members
        )]);
        // `id` has its getter from Lombok and, being final, no setter.
        let on_id = actions(text, URI, &class, &params_after(text, "long i"));
        assert!(!titles(&on_id).iter().any(|title| title.contains("'id'")));
        let result = applied(text, &on_id, "Generate getters");
        assert!(
            result.contains("getNote") && !result.contains("getId"),
            "{result}"
        );

        // `AccessLevel.NONE` means no accessor at all, so none is offered.
        let text = "import lombok.*;\n\n@Data\nclass Order {\n    private final long id;\n    @Getter(AccessLevel.NONE) @Setter(value = AccessLevel.NONE) private String note;\n}\n";
        let members = vec![
            field(text, "id", ": long", "private final long id"),
            field(
                text,
                "note",
                ": String",
                "@Getter(AccessLevel.NONE) @Setter(value = AccessLevel.NONE) private String note",
            ),
        ];
        let class = json!([type_symbol(text, symbols::CLASS, "Order", "@Data", members)]);
        let found = actions(text, URI, &class, &params_after(text, "String no"));
        assert_eq!(titles(&found), ["Generate constructor"]);
    }

    #[test]
    fn a_field_annotation_covers_every_name_of_its_declaration() {
        let text = "import lombok.Getter;\n\nclass Point {\n    @Getter private int x, y;\n}\n";
        let members = vec![
            field(text, "x", ": int", "@Getter private int x"),
            field(text, "y", ": int", "y"),
        ];
        let class = json!([type_symbol(
            text,
            symbols::CLASS,
            "Point",
            "class Point",
            members
        )]);
        let found = actions(text, URI, &class, &params_after(text, "x, y"));
        assert!(!titles(&found).iter().any(|title| title.contains("getter")));
        assert_eq!(titles(&found)[0], "Generate setter for 'y'");
    }

    #[test]
    fn spring_value_on_a_field_is_not_lombok() {
        let text = "import lombok.*;\nimport org.springframework.beans.factory.annotation.Value;\n\nclass Order {\n    private final long id;\n    @Value(\"${note}\") private String note;\n}\n";
        let members = vec![
            field(text, "id", ": long", "private final long id"),
            field(
                text,
                "note",
                ": String",
                "@Value(\"${note}\") private String note",
            ),
        ];
        let class = type_symbol(text, symbols::CLASS, "Order", "class Order", members);
        let found = actions(text, URI, &json!([class]), &params_after(text, "String no"));
        assert_eq!(titles(&found)[0], "Generate getter and setter for 'note'");
    }

    #[test]
    fn annotations_are_read_without_their_arguments() {
        assert_eq!(
            annotations("@Data @Table(name = (x), i = {@Index(a)}) @lombok.Value () public"),
            ["Data", "Table", "lombok.Value"]
        );
        assert!(annotations("public @interface Marker").is_empty());
    }

    #[test]
    fn only_requested_kinds_are_offered() {
        let symbols = customer_symbols();
        let with_only = |only: Value| {
            let mut params = params_after(CUSTOMER, "return name;");
            params["context"]["only"] = only;
            (
                may_offer(&params),
                actions(CUSTOMER, URI, &symbols, &params),
            )
        };
        let (offered, on_save) = with_only(json!(["source.organizeImports", "quickfix"]));
        assert!(!offered && on_save.is_empty());
        let (offered, source) = with_only(json!(["source"]));
        assert!(offered);
        assert_eq!(source.len(), 7);
        let (_, constructors) = with_only(json!(["source.generate.constructors"]));
        assert_eq!(
            titles(&constructors),
            [
                "Generate constructor",
                "Generate constructor without parameters"
            ]
        );
        // A kind is a prefix by its parts, not by its letters.
        let (offered, _) = with_only(json!(["source.gen"]));
        assert!(!offered);
    }

    #[test]
    fn a_complete_class_offers_nothing() {
        let text = "class Point {\n    private final int x = 0;\n    int getX() { return x; }\n    public boolean equals(Object o) { return true; }\n}\n";
        let members = vec![
            field(text, "x", ": int = 0", "private final int x = 0"),
            symbol(
                text,
                symbols::METHOD,
                "getX",
                "(): int",
                "int getX() { return x; }",
            ),
            symbol(
                text,
                symbols::METHOD,
                "equals",
                "(Object): boolean",
                "public boolean equals(Object o) { return true; }",
            ),
        ];
        let symbols = json!([type_symbol(
            text,
            symbols::CLASS,
            "Point",
            "class Point",
            members
        )]);
        assert!(actions(text, URI, &symbols, &params_after(text, "getX")).is_empty());
    }

    #[test]
    fn modifiers_are_found_around_annotations() {
        // The braces of an annotation do not end the declaration.
        let text = "class A {\n    private final @Size(groups = {Draft.class}) String code;\n    private static @Id int count, total;\n}\n";
        let members = vec![
            field(
                text,
                "code",
                ": String",
                "private final @Size(groups = {Draft.class}) String code",
            ),
            field(text, "count", ": int", "private static @Id int count"),
            field(text, "total", ": int", "total"),
        ];
        let symbols = json!([type_symbol(text, symbols::CLASS, "A", "class A", members)]);
        let found = actions(text, URI, &symbols, &params_after(text, "class"));
        // A final field has no setter, static ones have nothing.
        assert_eq!(
            titles(&found),
            [
                "Generate getters",
                "Generate constructor",
                "Generate equals() and hashCode()",
                "Generate builder"
            ]
        );
        assert!(applied(text, &found, "Generate getters").contains("getCode"));
        assert!(!applied(text, &found, "Generate getters").contains("getTotal"));
    }

    #[test]
    fn an_existing_constructor_is_found_by_its_parameter_types() {
        let text = "class Pair {\n    Map<String, Integer> left;\n    int right;\n    Pair(Map<String, Integer> left, int right) {}\n}\n";
        let symbols_with = |constructor: &str| {
            let members = vec![
                field(
                    text,
                    "left",
                    ": Map<String, Integer>",
                    "Map<String, Integer> left",
                ),
                field(text, "right", ": int", "int right"),
                symbol(
                    text,
                    symbols::CONSTRUCTOR,
                    "Pair",
                    constructor,
                    "Pair(Map<String, Integer> left, int right) {}",
                ),
            ];
            json!([type_symbol(
                text,
                symbols::CLASS,
                "Pair",
                "class Pair",
                members
            )])
        };
        let offers_constructor = |constructor: &str| {
            let found = actions(
                text,
                URI,
                &symbols_with(constructor),
                &params_after(text, "int ri"),
            );
            titles(&found).contains(&"Generate constructor")
        };
        assert!(!offers_constructor("(Map<String, Integer>, int)"));
        assert!(!offers_constructor("(Map, int)"));
        assert!(offers_constructor("(Map<String, Integer>)"));
        assert!(offers_constructor("()"));
    }

    #[test]
    fn names_follow_the_bean_conventions() {
        let field = |name: &'static str, type_name: &'static str| Field {
            name,
            type_name,
            is_static: false,
            is_final: false,
            has_initializer: false,
            under_cursor: false,
            lombok: Lombok::default(),
        };
        let names = |field: Field| (field.getter_name(), field.setter_name(), field.parameter());
        let expect = |field: Field, getter: &str, setter: &str, parameter: &str| {
            assert_eq!(
                names(field),
                (getter.into(), setter.into(), parameter.into())
            );
        };
        expect(field("name", "String"), "getName", "setName", "name");
        expect(
            field("active", "boolean"),
            "isActive",
            "setActive",
            "active",
        );
        expect(
            field("active", "Boolean"),
            "getActive",
            "setActive",
            "active",
        );
        expect(field("isDone", "boolean"), "isDone", "setDone", "done");
        expect(field("isDone", "Boolean"), "getDone", "setDone", "done");
        // Not a boolean, or no word after `is`: the name is the property.
        expect(field("isbn", "boolean"), "isIsbn", "setIsbn", "isbn");
        expect(
            field("isDone", "String"),
            "getIsDone",
            "setIsDone",
            "isDone",
        );
        // A leading run of capitals is kept, and a keyword is no parameter.
        expect(field("URL", "String"), "getURL", "setURL", "URL");
        expect(field("aName", "String"), "getaName", "setaName", "aName");
        expect(field("isNew", "boolean"), "isNew", "setNew", "isNew");
    }

    #[test]
    fn comparisons_fit_the_type() {
        let text = "class Box<K, V extends List<K>> {\n\tdouble ratio;\n\tint[] data;\n\tK[][] grid;\n\tObject o;\n}\n";
        let members = vec![
            field(text, "ratio", ": double", "double ratio"),
            field(text, "data", ": int[]", "int[] data"),
            field(text, "grid", ": K[][]", "K[][] grid"),
            field(text, "o", ": Object", "Object o"),
        ];
        let symbols = json!([type_symbol(
            text,
            symbols::CLASS,
            "Box",
            "class Box",
            members
        )]);
        let found = actions(text, URI, &symbols, &params_after(text, "double ra"));
        let result = applied(text, &found, "Generate equals() and hashCode()");
        // Tabs are kept, the type parameters become wildcards, and the
        // parameter does not hide the field `o`.
        assert!(
            result.starts_with("import java.util.Objects;\nimport java.util.Arrays;\n\nclass Box")
        );
        assert!(result.contains("\tpublic boolean equals(Object obj) {\n\t\tif (this == obj) {\n"));
        assert!(result.contains("\t\tBox<?, ?> that = (Box<?, ?>) obj;\n"));
        assert!(result.contains(
            "\t\treturn Double.compare(ratio, that.ratio) == 0\n\
             \t\t\t\t&& Arrays.equals(data, that.data)\n\
             \t\t\t\t&& Arrays.deepEquals(grid, that.grid)\n\
             \t\t\t\t&& Objects.equals(o, that.o);\n"
        ));
        assert!(result.contains(
            "return Objects.hash(ratio, Arrays.hashCode(data), Arrays.deepHashCode(grid), o);"
        ));
    }

    #[test]
    fn members_fit_the_layout_of_the_class() {
        // A class on one line: the members go before its brace.
        let one_line = "class A { int x; }\n";
        let symbols = json!([type_symbol(
            one_line,
            symbols::CLASS,
            "A",
            "class A",
            vec![field(one_line, "x", ": int", "int x")]
        )]);
        let found = actions(one_line, URI, &symbols, &params_after(one_line, "int"));
        assert_eq!(
            applied(one_line, &found, "Generate getter for 'x'"),
            "class A { int x; \n    public int getX() {\n        return x;\n    }\n}\n"
        );

        // A blank line above the brace is not doubled.
        let spaced = "class A {\n  int x;\n\n}\n";
        let symbols = json!([type_symbol(
            spaced,
            symbols::CLASS,
            "A",
            "class A",
            vec![field(spaced, "x", ": int", "int x")]
        )]);
        let found = actions(spaced, URI, &symbols, &params_after(spaced, "int"));
        assert_eq!(
            applied(spaced, &found, "Generate getter for 'x'"),
            "class A {\n  int x;\n\n  public int getX() {\n    return x;\n  }\n}\n"
        );
    }

    #[test]
    fn nested_types_get_their_own_members() {
        let text = "class Outer {\n    int a;\n\n    enum Color {\n        RED;\n        private final int code;\n    }\n\n    interface Shape {\n        int sides = 4;\n    }\n\n    record Point(int x) {\n    }\n}\n";
        let nested = |kind: u64, name: &str, from: &str, to: &str, members: Vec<Value>| {
            let start = text.find(from).unwrap();
            let end = start + text[start..].find(to).unwrap() + to.len();
            with_children(symbol(text, kind, name, "", &text[start..end]), members)
        };
        let color = nested(
            symbols::ENUM,
            "Color",
            "enum Color",
            "code;\n    }",
            vec![field(text, "code", ": int", "private final int code")],
        );
        let shape = nested(
            symbols::INTERFACE,
            "Shape",
            "interface Shape",
            "4;\n    }",
            vec![field(text, "sides", ": int = 4", "int sides = 4")],
        );
        let point = nested(
            symbols::RECORD,
            "Point",
            "record Point",
            "{\n    }",
            vec![field(text, "x", ": int", "int x")],
        );
        let members = vec![field(text, "a", ": int", "int a"), color, shape, point];
        let symbols = json!([type_symbol(
            text,
            symbols::CLASS,
            "Outer",
            "class Outer",
            members
        )]);
        let at = |marker: &str| actions(text, URI, &symbols, &params_after(text, marker));

        // An enum: accessors and a constructor without `public`, no equals.
        let in_enum = at("RED");
        assert_eq!(
            titles(&in_enum),
            ["Generate getters", "Generate constructor"]
        );
        let result = applied(text, &in_enum, "Generate constructor");
        assert!(result.contains(
            "        private final int code;\n\n        Color(int code) {\n            this.code = code;\n        }\n    }\n"
        ));
        // Interfaces and records have nothing to generate, and the outer
        // class is not offered in their place.
        assert!(at("int sides").is_empty());
        assert!(at("record Poi").is_empty());
        assert_eq!(
            titles(&at("int a"))[0],
            "Generate getter and setter for 'a'"
        );
    }

    #[test]
    fn symbols_that_do_not_fit_the_text_offer_nothing() {
        // The server answered for another state of the file: where the
        // class should end there is no brace.
        let stale = CUSTOMER.replace("    }\n}\n", "    }\n;\n");
        assert!(actions(
            &stale,
            URI,
            &customer_symbols(),
            &params_after(&stale, "MAX")
        )
        .is_empty());
        assert!(actions(CUSTOMER, URI, &Value::Null, &params_after(CUSTOMER, "MAX")).is_empty());
    }

    /// A class `Service` written in `text`, whose fields are `fields` as
    /// (name, type, declaration), with the cursor after `marker`.
    fn service_actions(text: &str, fields: &[(&str, &str, &str)], marker: &str) -> Vec<Value> {
        let mut members: Vec<Value> = fields
            .iter()
            .map(|(name, detail, declaration)| field(text, name, detail, declaration))
            .collect();
        if let Some(start) = text.find("Service(") {
            let end = start + text[start..].find('}').unwrap() + 1;
            members.push(symbol(
                text,
                symbols::CONSTRUCTOR,
                "Service",
                "(String)",
                &text[start..end],
            ));
        }
        let start = if text.contains('@') { "@" } else { "class" };
        let class = type_symbol(text, symbols::CLASS, "Service", start, members);
        actions(text, URI, &json!([class]), &params_after(text, marker))
    }

    #[test]
    fn final_fields_get_a_constructor_of_their_own() {
        let text = "class Service {\n    private final Repository repository;\n    private final Mailer mailer;\n    private String note;\n}\n";
        let fields = [
            (
                "repository",
                ": Repository",
                "private final Repository repository",
            ),
            ("mailer", ": Mailer", "private final Mailer mailer"),
            ("note", ": String", "private String note"),
        ];
        let found = service_actions(text, &fields, "class");
        let all = titles(&found);
        assert!(all.contains(&"Generate constructor"));
        // Final fields need a value: no constructor without parameters.
        assert!(!all.contains(&"Generate constructor without parameters"));
        assert!(
            applied(text, &found, "Generate constructor for final fields").ends_with(
                "    private String note;

    public Service(Repository repository, Mailer mailer) {
        this.repository = repository;
        this.mailer = mailer;
    }
}
"
            )
        );

        // When every field is final the constructor over all of them is it.
        let only_final = "class Service {\n    private final Repository repository;\n}\n";
        let fields = [(
            "repository",
            ": Repository",
            "private final Repository repository",
        )];
        let all = service_actions(only_final, &fields, "class");
        assert!(!titles(&all).contains(&"Generate constructor for final fields"));

        let lombok =
            format!("import lombok.RequiredArgsConstructor;\n\n@RequiredArgsConstructor\n{text}");
        let fields = [
            (
                "repository",
                ": Repository",
                "private final Repository repository",
            ),
            ("note", ": String", "private String note"),
        ];
        let found = service_actions(&lombok, &fields, "class");
        assert!(!titles(&found).contains(&"Generate constructor for final fields"));
    }

    #[test]
    fn a_constructor_without_parameters_joins_the_others() {
        let text = "@Entity\nclass Service {\n    private String note;\n\n    Service(String note) {\n    }\n}\n";
        let fields = [("note", ": String", "private String note")];
        let found = service_actions(text, &fields, "String no");
        // An entity's is for JPA only.
        assert!(
            applied(text, &found, "Generate constructor without parameters")
                .ends_with("    }\n\n    protected Service() {\n    }\n}\n")
        );
        // Without a constructor Java adds this one.
        let bare = "class Service {\n    private String note;\n}\n";
        let found = service_actions(bare, &fields, "String no");
        assert!(!titles(&found).contains(&"Generate constructor without parameters"));
        let lombok = format!("import lombok.*;\n\n@NoArgsConstructor\n{}", &text[8..]);
        let found = service_actions(&lombok, &fields, "String no");
        assert!(!titles(&found).contains(&"Generate constructor without parameters"));
    }

    #[test]
    fn a_builder_sets_every_field_and_keeps_the_default_constructor() {
        let text = "class Service {\n    private static int count;\n    private String name;\n    private int size;\n}\n";
        let fields = [
            ("count", ": int", "private static int count"),
            ("name", ": String", "private String name"),
            ("size", ": int", "private int size"),
        ];
        let found = service_actions(text, &fields, "String na");
        let result = applied(text, &found, "Generate builder");
        assert_eq!(
            result,
            "class Service {
    private static int count;
    private String name;
    private int size;

    public static Builder builder() {
        return new Builder();
    }

    public Service() {
    }

    private Service(Builder builder) {
        this.name = builder.name;
        this.size = builder.size;
    }

    public static final class Builder {
        private String name;
        private int size;

        private Builder() {
        }

        public Builder name(String name) {
            this.name = name;
            return this;
        }

        public Builder size(int size) {
            this.size = size;
            return this;
        }

        public Service build() {
            return new Service(this);
        }
    }
}
"
        );
    }

    #[test]
    fn a_builder_keeps_the_value_of_an_initializer_unless_given_one() {
        let text = "class Service {\n    private String name;\n    private List<String> tags = new ArrayList<>();\n    private final int size = 3;\n}\n";
        let fields = [
            ("name", ": String", "private String name"),
            (
                "tags",
                ": List<String> = new ArrayList<>()",
                "private List<String> tags = new ArrayList<>()",
            ),
            ("size", ": int = 3", "private final int size = 3"),
        ];
        let found = service_actions(text, &fields, "String na");
        let result = applied(text, &found, "Generate builder");
        assert!(
            result.contains(
                "    private Service(Builder builder) {
        this.name = builder.name;
        if (builder.tagsSet) {
            this.tags = builder.tags;
        }
    }
"
            ),
            "{result}"
        );
        assert!(
            result.contains(
                "        private String name;
        private List<String> tags;
        private boolean tagsSet;

        private Builder() {
        }
"
            ),
            "{result}"
        );
        assert!(
            result.contains(
                "        public Builder tags(List<String> tags) {
            this.tags = tags;
            this.tagsSet = true;
            return this;
        }
"
            ),
            "{result}"
        );
        // A final field with a value is not the builder's to set.
        assert!(!result.contains("Builder size("), "{result}");

        // No builder where its flag would be a field of the class.
        let text = "class Service {\n    private int name = 1;\n    private boolean nameSet;\n}\n";
        let fields = [
            ("name", ": int = 1", "private int name = 1"),
            ("nameSet", ": boolean", "private boolean nameSet"),
        ];
        let found = service_actions(text, &fields, "int na");
        assert!(!titles(&found).contains(&"Generate builder"));
    }

    #[test]
    fn a_builder_adds_no_constructor_that_exists_or_never_did() {
        let fields = [("name", ": String", "private String name")];
        let built = |text: &str| {
            let found = service_actions(text, &fields, "String na");
            applied(text, &found, "Generate builder")
        };
        // Java's default constructor stays public, also in an entity.
        let entity = "@Entity\nclass Service {\n    private String name;\n}\n";
        assert!(built(entity).contains("\n    public Service() {\n    }\n"));
        // Lombok writes this one itself.
        let lombok = "import lombok.RequiredArgsConstructor;\n\n@RequiredArgsConstructor\nclass Service {\n    private String name;\n}\n";
        assert!(!built(lombok).contains("Service() {"));
        // `@Data` writes none once the builder's constructor is there.
        let data = "import lombok.Data;\n\n@Data\nclass Service {\n    private String name;\n}\n";
        assert!(built(data).contains("\n    public Service() {\n    }\n"));
    }

    #[test]
    fn a_builder_is_offered_only_where_it_fits() {
        let fields = [("name", ": String", "private String name")];
        let offers = |text: &str| {
            let found = service_actions(text, &fields, "String na");
            titles(&found).contains(&"Generate builder")
        };
        assert!(offers("class Service {\n    private String name;\n}\n"));
        assert!(!offers(
            "abstract class Service {\n    private String name;\n}\n"
        ));
        assert!(!offers("class Service<T> {\n    private String name;\n}\n"));
        assert!(!offers(
            "import lombok.Builder;\n\n@Builder\nclass Service {\n    private String name;\n}\n"
        ));
        // Lombok's constructor would be gone with the builder's.
        let data =
            "import lombok.Data;\n\n@Data\nclass Service {\n    private final String name;\n}\n";
        let final_name = [("name", ": String", "private final String name")];
        let found = service_actions(data, &final_name, "String na");
        assert!(!titles(&found).contains(&"Generate builder"));
        assert!(!offers(
            "import lombok.Value;\n\n@Value\nclass Service {\n    private String name;\n}\n"
        ));
        // A class that has one already.
        let text = "class Service {\n    private String name;\n    static Builder builder() { return null; }\n}\n";
        let mut members = vec![field(text, "name", ": String", "private String name")];
        members.push(symbol(
            text,
            symbols::METHOD,
            "builder",
            "(): Builder",
            "static Builder builder() { return null; }",
        ));
        let class = type_symbol(text, symbols::CLASS, "Service", "class", members);
        let found = actions(text, URI, &json!([class]), &params_after(text, "String na"));
        assert!(!titles(&found).contains(&"Generate builder"));
    }
}
