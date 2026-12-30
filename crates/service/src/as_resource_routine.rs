//! The object of one function or procedure for `SHOW AS RESOURCE USER
//! FUNCTIONS` and `PROCEDURES` (`as_resource.rs`), from what snowmock keeps of
//! its statement (`snowmock_catalog::routine`). Fields in Snowflake's order.

use snowmock_catalog::{CatalogObject, information_schema, routine};
use snowmock_sql::returns_not_null;

use crate::as_resource::{Row, list, name, object, optional, string, time};
use crate::task_rows::shown;

fn fact<'a>(stored: &'a CatalogObject, key: &str) -> Option<&'a str> {
    stored.properties.get(key).map(String::as_str)
}

/// The parts of `(NUMBER, DEFAULT VECTOR(FLOAT, 3))`, without `DEFAULT`.
fn types(listed: &str) -> Vec<&str> {
    let inner = listed
        .strip_prefix('(')
        .and_then(|l| l.strip_suffix(')'))
        .unwrap_or_default();
    let (mut depth, mut from) = (0_i32, 0);
    let mut found = Vec::new();
    for (at, c) in inner.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                found.push(&inner[from..at]);
                from = at + 1;
            }
            _ => {}
        }
    }
    if !inner.is_empty() {
        found.push(&inner[from..]);
    }
    found
        .into_iter()
        .map(|t| t.trim().trim_start_matches("DEFAULT "))
        .collect()
}

/// Where the first comma outside brackets is.
fn first_comma(text: &str) -> Option<usize> {
    let mut depth = 0_i32;
    text.char_indices().find_map(|(at, c)| {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => return Some(at),
            _ => {}
        }
        None
    })
}

/// A type without its length, but `VECTOR(FLOAT, 3)` and the like as they are.
fn base_type(written: &str) -> &str {
    if written.parse::<snowmock_core::SfType>().is_ok() {
        written.split('(').next().unwrap_or_default()
    } else {
        written
    }
}

fn arguments(stored: &CatalogObject) -> String {
    let parameters = routine::parameters(fact(stored, routine::PARAMETERS).unwrap_or_default());
    let listed = fact(stored, routine::TYPES).unwrap_or(&stored.key.signature);
    list(parameters.iter().zip(types(listed)).map(|(parameter, ty)| {
        object(vec![
            ("name", string(&shown(&[&parameter.name]))),
            ("datatype", string(ty)),
            ("default_value", optional(parameter.default.as_deref())),
        ])
    }))
}

fn return_type(stored: &CatalogObject) -> String {
    let returns = fact(stored, routine::RETURNS).unwrap_or_default();
    let Some(mut rest) = returns
        .strip_prefix("TABLE (")
        .and_then(|r| r.strip_suffix(')'))
    else {
        let definition = stored.definition.as_deref().unwrap_or_default();
        return object(vec![
            ("type", string("DATATYPE")),
            ("datatype", string(base_type(returns))),
            ("nullable", (!returns_not_null(definition)).to_string()),
        ]);
    };
    // The columns are `<name> <type>`; a name can hold anything, so it is taken
    // off before the comma after its type is looked for.
    let columns = routine::parameters(fact(stored, routine::COLUMNS).unwrap_or_default());
    let mut listed = Vec::new();
    for column in &columns {
        rest = rest.strip_prefix(&column.name).unwrap_or(rest).trim_start();
        let end = first_comma(rest).unwrap_or(rest.len());
        listed.push(object(vec![
            ("name", string(&shown(&[&column.name]))),
            ("datatype", string(base_type(&rest[..end]))),
        ]));
        rest = rest[end..].trim_start_matches(", ");
    }
    object(vec![
        ("type", string("TABLE")),
        ("column_list", list(listed.into_iter())),
    ])
}

/// The names in `('a', 'b')`.
fn packages(written: &str) -> String {
    list(written.split('\'').skip(1).step_by(2).map(string))
}

fn language_config(stored: &CatalogObject, of_a_function: bool) -> String {
    let language = fact(stored, routine::LANGUAGE).unwrap_or("SQL");
    // Java, Python and Scala run a handler with packages.
    let handled = !["SQL", "JAVASCRIPT"].contains(&language);
    let mut fields = vec![("language", string(language))];
    if let Some(version) = fact(stored, routine::RUNTIME_VERSION).filter(|_| handled) {
        fields.push(("runtime_version", string(version)));
    }
    let called = fact(stored, routine::NULL_CALL) != Some("FALSE");
    fields.push(("called_on_null_input", called.to_string()));
    if of_a_function {
        let volatile = fact(stored, routine::VOLATILITY) != Some("IMMUTABLE");
        fields.push(("is_volatile", volatile.to_string()));
    }
    if handled {
        let listed = fact(stored, routine::PACKAGES).unwrap_or_default();
        fields.push(("packages", packages(listed)));
        if let Some(handler) = fact(stored, routine::HANDLER) {
            fields.push(("handler", string(handler)));
        }
    }
    object(fields)
}

/// Whether `stored` has all that the API's models ask for. One object without
/// it makes a client refuse the whole listing, and nothing is made up for it.
pub(crate) fn is_described(stored: &CatalogObject) -> bool {
    let has = |key| fact(stored, key).is_some_and(|v| !v.is_empty());
    let language = fact(stored, routine::LANGUAGE).unwrap_or("SQL");
    let handled = match language {
        "SQL" | "JAVASCRIPT" => true,
        "JAVA" | "PYTHON" | "SCALA" => has(routine::RUNTIME_VERSION) && has(routine::HANDLER),
        _ => false,
    };
    // An older version kept the types of the arguments and not their names.
    let parameters = routine::parameters(fact(stored, routine::PARAMETERS).unwrap_or_default());
    handled && has(routine::RETURNS) && parameters.len() == arguments_count(stored)
}

/// The object of `stored`, whose row of the `SHOW` is `row`.
pub(crate) fn routine(row: &Row<'_>, stored: &CatalogObject) -> String {
    let of_a_function = stored.key.kind == "FUNCTION";
    let returns = fact(stored, routine::RETURNS).unwrap_or_default();
    let count = arguments_count(stored).to_string();
    let modifiers = fact(stored, "MODIFIERS").unwrap_or_default();
    let has = |word: &str| modifiers.split(' ').any(|w| w == word);
    let secure = information_schema::is_secure(stored).to_string();

    let mut fields = vec![("name", name(&stored.key.name))];
    if of_a_function {
        fields.extend([
            (
                "is_temporary",
                (has("TEMPORARY") || has("TEMP")).to_string(),
            ),
            ("is_aggregate", has("AGGREGATE").to_string()),
            (
                "is_memoizable",
                (fact(stored, routine::MEMOIZABLE) == Some("TRUE")).to_string(),
            ),
            (
                "is_table_function",
                returns.starts_with("TABLE ").to_string(),
            ),
            ("valid_for_clustering", "null".to_string()),
        ]);
    } else {
        // The API has no other value than these two.
        let rights = fact(stored, routine::EXECUTE_AS).unwrap_or("OWNER");
        if ["CALLER", "OWNER"].contains(&rights) {
            fields.push(("execute_as", string(rights)));
        }
    }
    // Snowflake lists no body, and calls every procedure built in.
    let (body, builtin) = if of_a_function {
        ("null".to_string(), "false")
    } else {
        (string(""), "true")
    };
    fields.extend([
        ("is_secure", secure),
        ("arguments", arguments(stored)),
        ("return_type", return_type(stored)),
        ("language_config", language_config(stored, of_a_function)),
        ("comment", optional(stored.comment.as_deref())),
        ("body", body),
        ("created_on", time(row.value("created_on"))),
        ("schema_name", string(row.text("schema_name"))),
        ("database_name", optional(stored.key.database.as_deref())),
        ("min_num_arguments", count.clone()),
        ("max_num_arguments", count),
        ("owner", string(&stored.owner)),
        ("owner_role_type", string("ROLE")),
        ("is_builtin", builtin.to_string()),
    ]);
    object(fields)
}

fn arguments_count(stored: &CatalogObject) -> usize {
    types(fact(stored, routine::TYPES).unwrap_or(&stored.key.signature)).len()
}

/// Whether `stored` is what the row of the `SHOW` is of: of its overloads, the
/// one with these argument types.
pub(crate) fn is_of(row: &Row<'_>, stored: &CatalogObject) -> bool {
    let listed = fact(stored, routine::TYPES).unwrap_or(&stored.key.signature);
    let start = format!("{}{listed} RETURN", stored.key.name);
    row.text("name") == stored.key.name && row.text("arguments").starts_with(&start)
}
