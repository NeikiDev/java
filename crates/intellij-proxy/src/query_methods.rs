//! Names of Spring Data derived query methods (`findByEmailAndActiveTrue`).
//!
//! Spring Data builds a query from the name of a repository method: a
//! subject (`findBy`, `countBy`, ...), then properties of the entity joined
//! by `And`/`Or`, each with an optional operator (`Containing`,
//! `LessThan`, ...), then an optional `OrderBy` clause. Given the name typed
//! so far and the entity's fields, this module lists the names that
//! continue it by one step. Nested properties (`findByAddressCity`) are not
//! followed.

/// A field of the entity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub type_name: String,
}

impl Field {
    /// The name as it appears in a method name (`email` is `Email`).
    fn part(&self) -> String {
        let mut characters = self.name.chars();
        characters.next().map_or_else(String::new, |first| {
            first.to_uppercase().chain(characters).collect()
        })
    }

    fn operators(&self) -> &'static [&'static str] {
        match self.type_name.as_str() {
            "boolean" | "Boolean" => BOOLEAN_OPERATORS,
            "String" => TEXT_OPERATORS,
            collection if is_collection(collection) => COLLECTION_OPERATORS,
            _ => ORDERED_OPERATORS,
        }
    }
}

fn is_collection(type_name: &str) -> bool {
    ["List<", "Set<", "Collection<"]
        .iter()
        .any(|collection| type_name.starts_with(collection))
}

/// A method name that continues the typed one.
#[derive(Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub name: String,
    /// The type of the property the step added; empty for keywords.
    pub hint: String,
}

/// Method name starts offered before the first `By`.
const STARTERS: &[&str] = &[
    "findBy",
    "findAllBy",
    "findFirstBy",
    "findDistinctBy",
    "countBy",
    "existsBy",
    "deleteBy",
    "removeBy",
];
/// Every subject Spring Data accepts in front of `By`.
const SUBJECTS: &[&str] = &[
    "find", "read", "get", "query", "search", "stream", "count", "exists", "delete", "remove",
];
const CONNECTORS: &[&str] = &["And", "Or"];
const ORDER_BY: &str = "OrderBy";
const DIRECTIONS: &[&str] = &["Asc", "Desc"];
const IGNORE_CASE: &str = "IgnoreCase";
const COMMON_OPERATORS: &[&str] = &["Is", "Not", "In", "NotIn", "IsNull", "IsNotNull"];
const BOOLEAN_OPERATORS: &[&str] = &["True", "False"];
const TEXT_OPERATORS: &[&str] = &[
    "Containing",
    "StartingWith",
    "EndingWith",
    "Like",
    "NotLike",
    "NotContaining",
    IGNORE_CASE,
];
const COLLECTION_OPERATORS: &[&str] = &["IsEmpty", "IsNotEmpty"];
const ORDERED_OPERATORS: &[&str] = &[
    "Between",
    "LessThan",
    "LessThanEqual",
    "GreaterThan",
    "GreaterThanEqual",
    "Before",
    "After",
];

/// Whether `typed` can be the start of a derived query method name. An
/// empty name only counts when a return type stands in front of it.
pub fn may_be_query_method(typed: &str, has_return_type: bool) -> bool {
    if typed.is_empty() {
        return has_return_type;
    }
    predicate_start(typed).is_some() || STARTERS.iter().any(|starter| starter.starts_with(typed))
}

/// The return type a method of this name usually has; `{}` stands for the
/// entity.
pub fn return_type(name: &str) -> &'static str {
    let subject = |subjects: &[&str]| subjects.iter().any(|subject| name.starts_with(subject));
    if subject(&["count"]) {
        "long"
    } else if subject(&["exists"]) {
        "boolean"
    } else if subject(&["delete", "remove"]) {
        "void"
    } else if subject(&["findFirst", "findTop"]) {
        "Optional<{}>"
    } else {
        "List<{}>"
    }
}

/// The method names that continue `typed` by one step.
pub fn suggestions(typed: &str, fields: &[Field]) -> Vec<Suggestion> {
    let Some(start) = predicate_start(typed) else {
        return STARTERS
            .iter()
            .filter(|starter| starter.starts_with(typed))
            .map(|starter| keyword(starter.to_string()))
            .collect();
    };
    let (subject, predicate) = typed.split_at(start);
    expect_property(subject, predicate, fields, after_property)
}

/// The offset after the `By` that ends the subject (`findDistinctBy|Name`).
fn predicate_start(name: &str) -> Option<usize> {
    let subject = SUBJECTS.iter().find(|subject| name.starts_with(*subject))?;
    let rest = &name[subject.len()..];
    let by = rest.find("By")?;
    let limit = &rest[..by];
    (limit.is_empty() || starts_uppercase(limit)).then_some(subject.len() + by + 2)
}

fn starts_uppercase(text: &str) -> bool {
    text.chars().next().is_some_and(char::is_uppercase)
}

fn keyword(name: String) -> Suggestion {
    Suggestion {
        name,
        hint: String::new(),
    }
}

/// What can follow a property: `rest` is the text after `base`, which ends
/// with the part of `field`.
type AfterProperty = fn(&str, &str, &Field, &[Field]) -> Vec<Suggestion>;

/// A property is expected after `base`. Offers the properties `rest` is the
/// beginning of and, when `rest` already starts with one, what `then` finds
/// after it.
fn expect_property(
    base: &str,
    rest: &str,
    fields: &[Field],
    then: AfterProperty,
) -> Vec<Suggestion> {
    let mut found: Vec<Suggestion> = fields
        .iter()
        .filter(|field| field.part().starts_with(rest) && field.part() != rest)
        .map(|field| Suggestion {
            name: format!("{base}{}", field.part()),
            hint: field.type_name.clone(),
        })
        .collect();
    let complete = fields
        .iter()
        .filter(|field| rest.starts_with(&field.part()))
        .max_by_key(|field| field.name.len());
    if let Some(field) = complete {
        let part = field.part();
        let base = format!("{base}{part}");
        found.extend(then(&base, &rest[part.len()..], field, fields));
    }
    found
}

/// After a property of the `where` part: an operator, a connector or
/// `OrderBy`.
fn after_property(base: &str, rest: &str, field: &Field, fields: &[Field]) -> Vec<Suggestion> {
    let operators = field.operators().iter().chain(COMMON_OPERATORS);
    let offered = CONNECTORS.iter().chain([&ORDER_BY]).chain(operators);
    let mut found = continuing(base, rest, offered);
    found.extend(after_keyword(base, rest, field, fields));
    found
}

/// After an operator: `IgnoreCase` for text, a connector or `OrderBy`.
fn after_operator(base: &str, rest: &str, field: &Field, fields: &[Field]) -> Vec<Suggestion> {
    let ignore_case = (field.operators() == TEXT_OPERATORS && !base.ends_with(IGNORE_CASE))
        .then_some(&IGNORE_CASE);
    let offered = CONNECTORS.iter().chain([&ORDER_BY]).chain(ignore_case);
    let mut found = continuing(base, rest, offered);
    found.extend(after_keyword(base, rest, field, fields));
    found
}

/// The keywords `rest` is the beginning of, appended to `base`.
fn continuing<'a>(
    base: &str,
    rest: &str,
    keywords: impl Iterator<Item = &'a &'static str>,
) -> Vec<Suggestion> {
    keywords
        .filter(|keyword| keyword.starts_with(rest) && **keyword != rest)
        .map(|word| keyword(format!("{base}{word}")))
        .collect()
}

/// When `rest` starts with a complete keyword, what follows that keyword.
fn after_keyword(base: &str, rest: &str, field: &Field, fields: &[Field]) -> Vec<Suggestion> {
    let Some(word) = leading_keyword(rest) else {
        return Vec::new();
    };
    let base = format!("{base}{word}");
    let rest = &rest[word.len()..];
    if word == ORDER_BY {
        expect_property(&base, rest, fields, after_order_property)
    } else if CONNECTORS.contains(&word) {
        expect_property(&base, rest, fields, after_property)
    } else {
        after_operator(&base, rest, field, fields)
    }
}

/// The longest keyword `rest` starts with. A keyword ends where the text
/// ends or the next part starts with an uppercase letter, so `Or` is not
/// found in `Orders`.
fn leading_keyword(rest: &str) -> Option<&'static str> {
    let operators = [
        COMMON_OPERATORS,
        BOOLEAN_OPERATORS,
        TEXT_OPERATORS,
        COLLECTION_OPERATORS,
        ORDERED_OPERATORS,
    ];
    CONNECTORS
        .iter()
        .chain([&ORDER_BY])
        .chain(operators.into_iter().flatten())
        .filter(|keyword| {
            rest.strip_prefix(**keyword)
                .is_some_and(|after| after.is_empty() || starts_uppercase(after))
        })
        .max_by_key(|keyword| keyword.len())
        .copied()
}

/// After a property of the `OrderBy` clause: a direction, then the next
/// property.
fn after_order_property(
    base: &str,
    rest: &str,
    _field: &Field,
    fields: &[Field],
) -> Vec<Suggestion> {
    let mut found = continuing(base, rest, DIRECTIONS.iter());
    let direction = DIRECTIONS
        .iter()
        .find(|direction| rest.starts_with(**direction));
    if let Some(direction) = direction {
        let base = format!("{base}{direction}");
        let rest = &rest[direction.len()..];
        found.extend(expect_property(&base, rest, fields, after_order_property));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields() -> Vec<Field> {
        [
            ("id", "Long"),
            ("name", "String"),
            ("nameSuffix", "String"),
            ("email", "String"),
            ("active", "boolean"),
            ("orders", "List<PurchaseOrder>"),
        ]
        .into_iter()
        .map(|(name, type_name)| Field {
            name: name.into(),
            type_name: type_name.into(),
        })
        .collect()
    }

    fn names(typed: &str) -> Vec<String> {
        suggestions(typed, &fields())
            .into_iter()
            .map(|suggestion| suggestion.name)
            .collect()
    }

    #[test]
    fn subjects_are_offered_before_the_first_by() {
        assert_eq!(names("exi"), ["existsBy"]);
        assert_eq!(
            names("find"),
            ["findBy", "findAllBy", "findFirstBy", "findDistinctBy"]
        );
        assert_eq!(names("").len(), STARTERS.len());
        assert!(names("save").is_empty());

        assert!(may_be_query_method("exi", false));
        assert!(may_be_query_method("findTop3ByNa", false));
        assert!(may_be_query_method("", true));
        assert!(!may_be_query_method("", false));
        assert!(!may_be_query_method("Cus", true));
        assert!(!may_be_query_method("getName", true));
    }

    #[test]
    fn properties_follow_the_subject() {
        assert_eq!(
            names("findBy"),
            [
                "findById",
                "findByName",
                "findByNameSuffix",
                "findByEmail",
                "findByActive",
                "findByOrders"
            ]
        );
        assert_eq!(names("findDistinctByEm"), ["findDistinctByEmail"]);
        let email = &suggestions("countByEm", &fields())[0];
        assert_eq!(email.hint, "String");
    }

    #[test]
    fn keywords_follow_a_property_and_fit_its_type() {
        let text = names("findByEmail");
        assert_eq!(
            text[..4],
            [
                "findByEmailAnd",
                "findByEmailOr",
                "findByEmailOrderBy",
                "findByEmailContaining"
            ]
        );
        assert!(text.contains(&"findByEmailIgnoreCase".to_string()));
        assert!(!text.contains(&"findByEmailTrue".to_string()));
        assert!(!text.contains(&"findByEmailLessThan".to_string()));

        let flag = names("findByActive");
        assert!(flag.contains(&"findByActiveTrue".to_string()));
        assert!(!flag.contains(&"findByActiveContaining".to_string()));

        let collection = names("findByOrders");
        assert!(collection.contains(&"findByOrdersIsEmpty".to_string()));
        assert!(!collection.contains(&"findByOrdersLessThan".to_string()));

        let number = names("findById");
        assert!(number.contains(&"findByIdLessThan".to_string()));
        assert!(number.contains(&"findByIdIn".to_string()));
    }

    #[test]
    fn a_property_that_starts_another_offers_both() {
        let found = names("findByName");
        assert_eq!(found[0], "findByNameSuffix");
        assert!(found.contains(&"findByNameAnd".to_string()));
        assert_eq!(names("findByNameSuf"), ["findByNameSuffix"]);
    }

    #[test]
    fn partial_keywords_are_completed() {
        assert_eq!(
            names("findByIdLess"),
            ["findByIdLessThan", "findByIdLessThanEqual"]
        );
        assert_eq!(
            names("findByEmailIsN"),
            ["findByEmailIsNull", "findByEmailIsNotNull"]
        );
        // A complete keyword offers the longer one and what follows it.
        assert_eq!(
            names("findByIdLessThan"),
            [
                "findByIdLessThanEqual",
                "findByIdLessThanAnd",
                "findByIdLessThanOr",
                "findByIdLessThanOrderBy"
            ]
        );
        assert_eq!(
            names("findByEmailContaining"),
            [
                "findByEmailContainingAnd",
                "findByEmailContainingOr",
                "findByEmailContainingOrderBy",
                "findByEmailContainingIgnoreCase"
            ]
        );
        assert!(!names("findByEmailIgnoreCase").contains(&"findByEmailIgnoreCaseIgnoreCase".into()));
    }

    #[test]
    fn connectors_start_the_next_property() {
        assert_eq!(names("findByEmailAndAc"), ["findByEmailAndActive"]);
        // `Or` is a connector here, but also how `OrderBy` begins.
        let found = names("findByEmailOr");
        assert_eq!(found[0], "findByEmailOrderBy");
        assert!(found.contains(&"findByEmailOrActive".to_string()));
        // In `Orders` it is neither.
        assert!(names("findByOrders").contains(&"findByOrdersIsNull".to_string()));
        assert_eq!(names("findByOr"), ["findByOrders"]);
    }

    #[test]
    fn order_by_takes_properties_and_directions() {
        assert_eq!(
            names("findByActiveTrueOrderByEm"),
            ["findByActiveTrueOrderByEmail"]
        );
        assert_eq!(
            names("findByActiveTrueOrderByEmail"),
            [
                "findByActiveTrueOrderByEmailAsc",
                "findByActiveTrueOrderByEmailDesc"
            ]
        );
        assert_eq!(
            names("findByActiveTrueOrderByEmailD"),
            ["findByActiveTrueOrderByEmailDesc"]
        );
        assert_eq!(
            names("findByActiveTrueOrderByEmailDescI"),
            ["findByActiveTrueOrderByEmailDescId"]
        );
    }

    #[test]
    fn return_types_follow_the_subject() {
        assert_eq!(return_type("findByEmail"), "List<{}>");
        assert_eq!(return_type("findFirstByEmail"), "Optional<{}>");
        assert_eq!(return_type("countByActiveTrue"), "long");
        assert_eq!(return_type("existsByEmail"), "boolean");
        assert_eq!(return_type("deleteByEmail"), "void");
    }
}
