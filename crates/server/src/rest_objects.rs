//! Listing, reading and dropping databases, warehouses, schemas, tables, views and stages. Each request is
//! one statement in the session of the token: `SHOW AS RESOURCE …` or `DROP …`.
//! Creating one is [`crate::rest::post`].
//!
//! `above` is what a collection is in: nothing for the databases and warehouses, a database
//! for its schemas, a database and a schema for their tables, views and stages.

use std::collections::BTreeMap;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use snowmock_core::{SfError, SfResult};

use crate::rest::{
    Kind, Resource, failure, invalid, literal, not_found, resource, run, status, text,
};
use crate::routes::{AppState, session_token};

/// The parameters of a request, as the query string has them.
pub(crate) type Parameters = BTreeMap<String, String>;

/// A parameter that is `true` or `false`; the Python client writes `True`.
pub(crate) fn flag(name: &str, value: &str) -> SfResult<bool> {
    value
        .to_ascii_lowercase()
        .parse()
        .map_err(|_| invalid(format!("{name} is not true or false")))
}

/// `SHOW AS RESOURCE …`, with the clauses before and after its `IN`.
fn show(kind: Kind, above: &[String], like: &str, rest: &str) -> String {
    // Snowflake's own functions aren't listed.
    let what = match kind {
        Kind::Function => "USER FUNCTION",
        _ => kind.keyword(),
    };
    let within = match above {
        [] => String::new(),
        [database] => format!(" IN DATABASE {database}"),
        _ => format!(" IN SCHEMA {}", above.join(".")),
    };
    format!("SHOW AS RESOURCE {what}S{like}{within}{rest}")
}

/// What an object of `kind` is called in a message.
fn called(kind: Kind) -> String {
    let keyword = kind.keyword();
    format!("{}{}", &keyword[..1], keyword[1..].to_ascii_lowercase())
}

/// The `SHOW` for a listing with these parameters.
fn listing(kind: Kind, above: &[String], mut parameters: Parameters) -> SfResult<String> {
    let mut pattern = String::new();
    let mut sql = String::new();
    // What `true` would add: what was dropped, and of a table what depends on it;
    // or leave out: the tasks that come after another.
    for name in ["history", "deep", "rootOnly"] {
        if let Some(value) = parameters.remove(name)
            && flag(name, &value)?
        {
            return Err(SfError::not_supported(format!("the parameter {name}=true")));
        }
    }
    if let Some(like) = parameters.remove("like") {
        pattern = format!(" LIKE {}", literal(&like));
    }
    if let Some(prefix) = parameters.remove("startsWith") {
        sql = format!("{sql} STARTS WITH {}", literal(&prefix));
    }
    let limit = parameters.remove("showLimit");
    let from = parameters.remove("fromName");
    if limit.is_some() || from.is_some() {
        // `FROM` is part of `LIMIT`; 10000 is the most that the API allows.
        let limit: u32 = limit.map_or(Ok(10_000), |text| {
            text.parse()
                .map_err(|_| invalid("showLimit is not a whole number"))
        })?;
        sql = format!("{sql} LIMIT {limit}");
        if let Some(from) = from {
            sql = format!("{sql} FROM {}", literal(&from));
        }
    }
    match parameters.keys().next() {
        None => Ok(show(kind, above, &pattern, &sql)),
        Some(name) => Err(SfError::not_supported(format!("the parameter {name}"))),
    }
}

/// The JSON objects that the statement lists.
async fn objects(state: AppState, token: String, sql: String) -> Result<Vec<String>, Response> {
    let out = run(state, token, sql)
        .await
        .map_err(|e| failure(&e.error, e.query_id.as_deref()))?;
    let cells = out.rows.iter().filter_map(|row| row.first());
    Ok(cells.filter_map(text).map(str::to_string).collect())
}

/// An answer whose body is JSON text already, with the fields in their order.
fn answer(body: String) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// `GET` of a collection.
pub(crate) async fn list(
    state: AppState,
    token: String,
    kind: Kind,
    above: &[String],
    parameters: Parameters,
) -> Response {
    let sql = match listing(kind, above, parameters) {
        Ok(sql) => sql,
        Err(e) => return failure(&e, None),
    };
    match objects(state, token, sql).await {
        Ok(listed) => answer(format!("[{}]", listed.join(","))),
        Err(response) => response,
    }
}

/// `GET` of one object; the last of `names`, identifiers as SQL writes them.
pub(crate) async fn fetch(
    state: AppState,
    token: String,
    kind: Kind,
    names: &[String],
) -> Response {
    let Some((name, above)) = names.split_last() else {
        return failure(&SfError::internal("a path without a name"), None);
    };
    if matches!(kind, Kind::Procedure | Kind::Function) {
        return fetch_routine(state, token, kind, above, name).await;
    }
    let wanted = match name.strip_prefix('"') {
        Some(quoted) => quoted
            .strip_suffix('"')
            .unwrap_or(quoted)
            .replace("\"\"", "\""),
        None => name.to_ascii_uppercase(),
    };
    // Names are listed in order, so the name itself is the first with it as
    // its prefix.
    let first = format!(" STARTS WITH {} LIMIT 1", literal(&wanted));
    let sql = show(kind, above, "", &first);
    let listed = match objects(state, token, sql).await {
        Ok(listed) => listed,
        Err(response) => return response,
    };
    let is_wanted = |object: &String| {
        // A name that is no plain identifier is listed in quotes.
        serde_json::from_str::<serde_json::Value>(object).is_ok_and(|object| {
            object["name"] == wanted.as_str() || object["name"] == format!("\"{wanted}\"")
        })
    };
    if let Some(object) = listed.into_iter().next().filter(is_wanted) {
        answer(object)
    } else {
        let what = called(kind);
        let message = format!("SQL compilation error:\n{what} '{wanted}' does not exist.");
        failure(&SfError::new("002003", "02000", message), None)
    }
}

/// `GET` of one function or procedure: of those with the name, the one whose
/// arguments have the types of `reference`.
async fn fetch_routine(
    state: AppState,
    token: String,
    kind: Kind,
    above: &[String],
    reference: &str,
) -> Response {
    let Some((name, types)) = snowmock_sql::routine_reference(reference) else {
        return failure(&SfError::internal("a path without its types"), None);
    };
    let name = name.last();
    let first = format!(" STARTS WITH {}", literal(name));
    let resources = show(kind, above, "", &first);
    let listed = match objects(state.clone(), token.clone(), resources).await {
        Ok(listed) => listed,
        Err(response) => return response,
    };
    let is_wanted = |object: &String| {
        serde_json::from_str::<serde_json::Value>(object).is_ok_and(|object| {
            let listed = object["arguments"].as_array().map(|arguments| {
                let types = arguments.iter().filter_map(|a| a["datatype"].as_str());
                format!("({})", types.collect::<Vec<_>>().join(", "))
            });
            let same = object["name"] == name || object["name"] == format!("\"{name}\"");
            same && listed.as_ref() == Some(&types)
        })
    };
    if let Some(object) = listed.into_iter().find(is_wanted) {
        return answer(object);
    }
    // One that the listing leaves out is there all the same: a client that is
    // told it is missing would make it again.
    let what = called(kind);
    let shown = show(kind, above, "", &first).replacen("SHOW AS RESOURCE", "SHOW", 1);
    let out = match run(state, token, shown).await {
        Ok(out) => out,
        Err(e) => return failure(&e.error, e.query_id.as_deref()),
    };
    let start = format!("{name}{types} RETURN");
    let at = out.columns.iter().position(|c| c.name == "arguments");
    let there = at.is_some_and(|at| {
        let mut listed = out.rows.iter().filter_map(|row| row.get(at).and_then(text));
        listed.any(|arguments| arguments.replace("DEFAULT ", "").starts_with(&start))
    });
    if there {
        let what = format!("showing the {what} '{name}{types}' over the REST API");
        return failure(&SfError::not_supported(what), None);
    }
    let message = format!("SQL compilation error:\n{what} '{name}{types}' does not exist.");
    failure(&SfError::new("002003", "02000", message), None)
}

/// The `DROP` of one object; `object` is its keyword and name.
fn drop_statement(object: (&str, &str), mut parameters: Parameters) -> SfResult<String> {
    let mut given = |key: &str| {
        parameters
            .remove(key)
            .map_or(Ok(false), |value| flag(key, &value))
    };
    let if_exists = if given("ifExists")? { "IF EXISTS " } else { "" };
    let (keyword, name) = object;
    let restrict = if given("restrict")? { " RESTRICT" } else { "" };
    // These `DROP`s have no such word.
    let unrestricted = ["WAREHOUSE", "TASK", "PROCEDURE", "FUNCTION"];
    if unrestricted.contains(&keyword) && !restrict.is_empty() {
        return Err(SfError::not_supported("the parameter restrict=true"));
    }
    match parameters.keys().next() {
        None => Ok(format!("DROP {keyword} {if_exists}{name}{restrict}")),
        Some(name) => Err(SfError::not_supported(format!("the parameter {name}"))),
    }
}

/// `DELETE /api/v2/…`: drops one object.
pub(crate) async fn delete(
    State(state): State<AppState>,
    Path(path): Path<String>,
    Query(parameters): Query<Parameters>,
    headers: HeaderMap,
) -> Response {
    let token = match session_token(&headers) {
        Ok(token) => token.to_string(),
        Err(e) => return failure(&e, None),
    };
    let Some(Resource::One(kind, names)) = resource(&path) else {
        return not_found(&path);
    };
    let sql = match drop_statement((kind.keyword(), &names.join(".")), parameters) {
        Ok(sql) => sql,
        Err(e) => return failure(&e, None),
    };
    status(state, token, sql).await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn parameters(pairs: &[(&str, &str)]) -> Parameters {
        let owned = |(k, v): &(&str, &str)| ((*k).to_string(), (*v).to_string());
        pairs.iter().map(owned).collect()
    }

    #[test]
    fn a_listing_is_one_show_statement() {
        let asked = parameters(&[("like", "a'%"), ("startsWith", "A"), ("fromName", "AB")]);
        assert_eq!(
            listing(Kind::Database, &[], asked).unwrap(),
            "SHOW AS RESOURCE DATABASES LIKE 'a''%' STARTS WITH 'A' LIMIT 10000 FROM 'AB'"
        );
        let asked = parameters(&[("like", "p%"), ("showLimit", "1")]);
        assert_eq!(
            listing(Kind::Schema, &["d".to_string()], asked).unwrap(),
            "SHOW AS RESOURCE SCHEMAS LIKE 'p%' IN DATABASE d LIMIT 1"
        );
        let above = ["d".to_string(), "s".to_string()];
        assert_eq!(
            listing(Kind::View, &above, parameters(&[])).unwrap(),
            "SHOW AS RESOURCE VIEWS IN SCHEMA d.s"
        );
        for refused in [("history", "True"), ("showLimit", "1 x"), ("other", "1")] {
            assert!(
                listing(Kind::Database, &[], parameters(&[refused])).is_err(),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn a_drop_takes_if_exists_and_restrict() {
        let asked = parameters(&[("ifExists", "True"), ("restrict", "False")]);
        assert_eq!(
            drop_statement(("DATABASE", "d"), asked).unwrap(),
            "DROP DATABASE IF EXISTS d"
        );
        assert!(drop_statement(("SCHEMA", "d.s"), parameters(&[("ifExists", "x")])).is_err());
        let asked = parameters(&[("restrict", "true")]);
        assert!(drop_statement(("WAREHOUSE", "w"), asked).is_err());
    }
}
