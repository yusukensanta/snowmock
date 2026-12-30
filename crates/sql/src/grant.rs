//! `GRANT`, `REVOKE` and `SHOW GRANTS`, parsed from tokens like the generic
//! DDL (`generic.rs`), because sqlparser's grammar for them is not Snowflake's.
//!
//! ```text
//! GRANT ROLE <role> TO { ROLE <role> [WITH GRANT OPTION] | USER <user> }
//! GRANT { <privilege> [, ...] | ALL [PRIVILEGES] } ON <target> TO [ROLE] <role>
//!       [WITH GRANT OPTION]
//! GRANT OWNERSHIP ON <target> TO [ROLE] <role> [{ COPY | REVOKE } CURRENT GRANTS]
//! REVOKE [GRANT OPTION FOR] ROLE <role> FROM { ROLE <role> | USER <user> }
//!       [RESTRICT | CASCADE]
//! REVOKE [GRANT OPTION FOR] { <privilege> [, ...] | ALL [PRIVILEGES] } ON <target>
//!       FROM [ROLE] <role> [RESTRICT | CASCADE]
//! <target> := ACCOUNT | [<type>] <name>
//!           | { ALL | FUTURE } <plural> IN { DATABASE | SCHEMA } <name>
//! SHOW GRANTS [ON ACCOUNT | ON [<type>] <name> | TO ROLE <role> | TO USER <user>
//!       | OF ROLE <role>] [LIMIT <n>]
//! SHOW FUTURE GRANTS { IN SCHEMA <name> | IN DATABASE <name> | TO ROLE <role> } [LIMIT <n>]
//! ```
//!
//! Everything else Snowflake's grammar has here (shares,
//! applications, privileges for users, timed grants of a
//! role, `INCLUDE HIERARCHY`) is refused as not supported. What a privilege
//! or a type means is not decided here: the service does that.

use snowmock_catalog::CurrentGrants;
use snowmock_catalog::object_types::{self, ObjectType};
use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::Token;

use crate::Compiled;
use crate::generic::{Cursor, end, name, signature, syntax};
use crate::names::ObjName;

/// The type of what a privilege is granted on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantType {
    /// `DATABASE`
    Database,
    /// `SCHEMA`
    Schema,
    /// `TABLE`, or no type at all, which Snowflake reads as a table.
    Table,
    /// Any other object type.
    Other(&'static ObjectType),
}

/// The database or schema of `ALL ... IN` and `FUTURE ... IN`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Within {
    /// `IN DATABASE <db>`
    Database(ObjName),
    /// `IN SCHEMA [<db>.]<schema>`
    Schema(ObjName),
}

/// What privileges are granted on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// `ON ACCOUNT`
    Account,
    /// `ON [<type>] <name>`
    Object {
        /// The type.
        ty: GrantType,
        /// Whether the statement names the type (`ON TABLE t`, not `ON t`).
        typed: bool,
        /// The name.
        name: ObjName,
        /// Argument types of a function or procedure, else empty.
        signature: String,
    },
    /// `ON ALL <plural> IN ...`: every object of the type that exists now.
    All {
        /// The type.
        ty: GrantType,
        /// Where.
        within: Within,
    },
    /// `ON FUTURE <plural> IN ...`: objects of the type created later.
    Future {
        /// The type.
        ty: GrantType,
        /// Where.
        within: Within,
    },
}

/// The privileges of a statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Privileges {
    /// `ALL [PRIVILEGES]`
    All,
    /// Named privileges, upper-case with single spaces, in the order written.
    Named(Vec<String>),
}

/// Who receives or loses a grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Who {
    /// `[ROLE] <name>`
    Role(String),
    /// `USER <name>`
    User(String),
    /// `DATABASE ROLE [<db>.]<name>`
    DatabaseRole(ObjName),
}

/// What a `GRANT` or `REVOKE` is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum What {
    /// `ROLE <name>`
    Role(String),
    /// `DATABASE ROLE [<db>.]<name>`
    DatabaseRole(ObjName),
    /// `OWNERSHIP`, which is not granted like other privileges: it moves.
    Ownership {
        /// Of what.
        on: Target,
        /// `COPY` or `REVOKE CURRENT GRANTS`, if the statement says so.
        current: Option<CurrentGrants>,
    },
    /// Privileges on something.
    Privileges {
        /// Which.
        privileges: Privileges,
        /// On what.
        on: Target,
    },
}

/// A `GRANT` or `REVOKE` statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    /// `REVOKE` (true) or `GRANT` (false).
    pub revoke: bool,
    /// The role or the privileges.
    pub what: What,
    /// The grantee.
    pub who: Who,
    /// `WITH GRANT OPTION` of a `GRANT`; `GRANT OPTION FOR` of a `REVOKE`.
    pub grant_option: bool,
    /// `CASCADE` of a `REVOKE` (`RESTRICT` is the default). It says nothing
    /// for a role.
    pub cascade: bool,
}

/// What a `SHOW GRANTS` lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShowGrantsOf {
    /// No clause: the roles of the current user.
    CurrentUser,
    /// `ON ACCOUNT`
    OnAccount,
    /// `ON [<type>] <name>`: as [`Target::Object`].
    On(Target),
    /// `TO ROLE <role>`
    ToRole(String),
    /// `TO USER <user>`
    ToUser(String),
    /// `TO DATABASE ROLE [<db>.]<name>`
    ToDatabaseRole(ObjName),
    /// `OF ROLE <role>`
    OfRole(String),
    /// `OF DATABASE ROLE [<db>.]<name>`
    OfDatabaseRole(ObjName),
    /// `SHOW FUTURE GRANTS IN ...`
    FutureIn(Within),
    /// `SHOW FUTURE GRANTS TO ROLE <role>`
    FutureToRole(String),
}

/// A `SHOW GRANTS` or `SHOW FUTURE GRANTS` statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShowGrants {
    /// What to list.
    pub of: ShowGrantsOf,
    /// `LIMIT <n>`
    pub limit: Option<usize>,
}

/// One-part name of a role or user.
fn simple_name(c: &mut Cursor<'_>) -> SfResult<String> {
    Ok(name(c, 1)?.last().to_string())
}

fn grant_type(ty: &'static ObjectType) -> GrantType {
    GrantType::Other(ty)
}

/// The type at the cursor, if one is named: its singular, or with `plural`
/// its plural.
fn type_here(c: &mut Cursor<'_>, plural: bool) -> Option<GrantType> {
    let (database, schema, table) = if plural {
        ("DATABASES", "SCHEMAS", "TABLES")
    } else {
        ("DATABASE", "SCHEMA", "TABLE")
    };
    let words = c.upcoming_words();
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    let (ty, used) = match refs.first() {
        Some(w) if *w == database => (GrantType::Database, 1),
        Some(w) if *w == schema => (GrantType::Schema, 1),
        Some(w) if *w == table => (GrantType::Table, 1),
        _ => {
            let found = if plural {
                object_types::by_plural(&refs)
            } else {
                object_types::by_name(&refs)
            };
            let (ty, used) = found?;
            (grant_type(ty), used)
        }
    };
    // `ON stage TO ROLE r`, `ON model.public.t TO ROLE r`: a table or its
    // database or schema has the name of a type.
    if !plural
        && (matches!(c.peek_at(used), None | Some(Token::Period))
            || matches!(c.word_at(used).as_deref(), Some("TO" | "FROM" | "LIMIT")))
    {
        return None;
    }
    c.pos += used;
    Some(ty)
}

fn within(c: &mut Cursor<'_>) -> SfResult<Within> {
    if !c.eat(&["IN"]) {
        return Err(syntax("expected IN"));
    }
    if c.eat(&["DATABASE"]) {
        Ok(Within::Database(name(c, 1)?))
    } else if c.eat(&["SCHEMA"]) {
        Ok(Within::Schema(name(c, 2)?))
    } else {
        Err(syntax("expected DATABASE or SCHEMA"))
    }
}

/// `[<type>] <name>`
fn object(c: &mut Cursor<'_>) -> SfResult<Target> {
    // Not a database named ROLE, which nothing but a clause can follow.
    if c.clone().eat(&["DATABASE", "ROLE"])
        && c.peek_at(2).is_some()
        && !matches!(c.word_at(2).as_deref(), Some("TO" | "FROM" | "LIMIT"))
    {
        return Err(SfError::not_supported("grants on a DATABASE ROLE"));
    }
    let named = type_here(c, false);
    let ty = named.unwrap_or(GrantType::Table);
    let (parts, with_signature) = match ty {
        GrantType::Database => (1, false),
        GrantType::Schema => (2, false),
        GrantType::Table => (3, false),
        GrantType::Other(t) => (
            match t.scope {
                object_types::Scope::Account => 1,
                object_types::Scope::Database => 2,
                object_types::Scope::Schema => 3,
            },
            t.signature,
        ),
    };
    let name = name(c, parts)?;
    let signature = if with_signature {
        signature(c, false)?
    } else {
        String::new()
    };
    Ok(Target::Object {
        ty,
        typed: named.is_some(),
        name,
        signature,
    })
}

fn target(c: &mut Cursor<'_>) -> SfResult<Target> {
    // `ON ACCOUNT`, but not a table named ACCOUNT in `ON account.t`.
    if c.word_at(0).as_deref() == Some("ACCOUNT")
        && (c.peek_at(1).is_none() || matches!(c.word_at(1).as_deref(), Some("TO" | "FROM")))
    {
        c.pos += 1;
        return Ok(Target::Account);
    }
    for (word, future) in [("ALL", false), ("FUTURE", true)] {
        if c.word_at(0).as_deref() != Some(word) {
            continue;
        }
        let mut ahead = c.clone();
        ahead.pos += 1;
        if let Some(ty) = type_here(&mut ahead, true)
            && ahead.word_at(0).as_deref() == Some("IN")
        {
            *c = ahead;
            let within = within(c)?;
            return Ok(if future {
                Target::Future { ty, within }
            } else {
                Target::All { ty, within }
            });
        }
    }
    object(c)
}

/// The privileges up to `ON`, which is consumed.
fn privileges(c: &mut Cursor<'_>) -> SfResult<Privileges> {
    if c.eat(&["ALL", "PRIVILEGES", "ON"]) || c.eat(&["ALL", "ON"]) {
        return Ok(Privileges::All);
    }
    let mut list = Vec::new();
    let mut words: Vec<String> = Vec::new();
    loop {
        match (c.word_at(0), c.peek()) {
            (Some(w), _) if w == "ON" && !words.is_empty() => {
                c.pos += 1;
                list.push(words.join(" "));
                return Ok(Privileges::Named(list));
            }
            (Some(w), _) => {
                c.pos += 1;
                words.push(w);
            }
            (None, Some(Token::Comma)) if !words.is_empty() => {
                c.pos += 1;
                list.push(std::mem::take(&mut words).join(" "));
            }
            _ => return Err(syntax("expected a privilege")),
        }
    }
}

/// The grantee after `TO` or `FROM`. A role (`of_role`) goes to a role or a
/// user; privileges and a database role (not `of_role`) to what takes them.
fn who(c: &mut Cursor<'_>, revoke: bool, of_role: bool) -> SfResult<Who> {
    let word = if revoke { "FROM" } else { "TO" };
    if !c.eat(&[word]) {
        return Err(syntax(&format!("expected {word}")));
    }
    if of_role && !matches!(c.word_at(0).as_deref(), Some("ROLE" | "USER")) {
        return Err(syntax("expected ROLE or USER"));
    }
    // A database role takes privileges; it is no grantee of an account role,
    // and `TO database` is a role of that name.
    if !of_role && c.clone().eat(&["DATABASE", "ROLE"]) && !end_of_grantee(c, 2) {
        c.pos += 2;
        return Ok(Who::DatabaseRole(name(c, 2)?));
    }
    for unsupported in [
        &["APPLICATION", "ROLE"][..],
        &["APPLICATION"],
        &["SHARE"],
        &["SERVICE", "ROLE"],
    ] {
        // A role may be named like one of these words: `TO share` is a role.
        let named = unsupported.len();
        if c.eat(unsupported) {
            if c.done() && named == 1 {
                return Ok(Who::Role(unsupported[0].to_string()));
            }
            return Err(SfError::not_supported(format!(
                "{} {word} {}",
                if revoke { "REVOKE" } else { "GRANT" },
                unsupported.join(" ")
            )));
        }
    }
    if c.word_at(0).as_deref() == Some("USER") && !end_of_grantee(c, 1) {
        c.pos += 1;
        return Ok(Who::User(simple_name(c)?));
    }
    if c.word_at(0).as_deref() == Some("ROLE") && !end_of_grantee(c, 1) {
        c.pos += 1;
    } else if of_role {
        return Err(syntax("expected ROLE or USER"));
    }
    Ok(Who::Role(simple_name(c)?))
}

/// Whether the grantee's name ends before the token `ahead`: nothing follows,
/// or one of the clauses that can.
fn end_of_grantee(c: &Cursor<'_>, ahead: usize) -> bool {
    matches!(
        c.word_at(ahead).as_deref(),
        Some("WITH" | "RESTRICT" | "CASCADE")
    ) || c.peek_at(ahead).is_none()
}

/// `OWNERSHIP ON <target> { TO | FROM } [ROLE] <role> ...`
fn ownership(c: &mut Cursor<'_>, revoke: bool, option_for: bool) -> SfResult<Compiled> {
    c.pos += 1;
    if !c.eat(&["ON"]) {
        return Err(syntax("expected ON"));
    }
    let on = target(c)?;
    if !revoke && c.clone().eat(&["TO", "USER"]) && !end_of_grantee(c, 2) {
        return Err(SfError::new(
            "511501",
            "23001",
            "SQL execution error: Cannot grant OWNERSHIP to users.",
        ));
    }
    let who = who(c, revoke, false)?;
    if matches!(who, Who::DatabaseRole(_)) {
        return Err(SfError::not_supported("GRANT OWNERSHIP to a DATABASE ROLE"));
    }
    // The clauses say nothing of an object that exists; on future objects the
    // service refuses them.
    let mut grant_option = option_for;
    let mut cascade = false;
    let current = if revoke {
        // Also `RESTRICT`: a clause is there.
        cascade = c.eat(&["CASCADE"]) || c.eat(&["RESTRICT"]);
        None
    } else if c.eat(&["COPY", "CURRENT", "GRANTS"]) {
        Some(CurrentGrants::Copy)
    } else if c.eat(&["REVOKE", "CURRENT", "GRANTS"]) {
        Some(CurrentGrants::Revoke)
    } else {
        // An owner can grant everything.
        grant_option = c.eat(&["WITH", "GRANT", "OPTION"]);
        None
    };
    end(c)?;
    Ok(Compiled::Grant(Grant {
        revoke,
        what: What::Ownership { on, current },
        who,
        grant_option,
        cascade,
    }))
}

/// `GRANT ...` and `REVOKE ...`, after the verb.
pub(crate) fn compile(c: &mut Cursor<'_>, revoke: bool) -> SfResult<Compiled> {
    let verb = if revoke { "REVOKE" } else { "GRANT" };
    let mut grant_option = revoke && c.eat(&["GRANT", "OPTION", "FOR"]);
    // In a list with other privileges it is left to the service, which refuses
    // it with Snowflake's error.
    if c.word_at(0).as_deref() == Some("OWNERSHIP") && c.peek_at(1) != Some(&Token::Comma) {
        return ownership(c, revoke, grant_option);
    }
    for unsupported in [
        &["APPLICATION", "ROLE"][..],
        &["SERVICE", "ROLE"],
        &["CALLER"],
        &["INHERITED", "CALLER"],
    ] {
        if c.eat(unsupported) {
            return Err(SfError::not_supported(format!(
                "{verb} {}",
                unsupported.join(" ")
            )));
        }
    }
    // `GRANT ROLE r TO ...`; a privilege never starts with ROLE or DATABASE ROLE.
    let what = if c.eat(&["DATABASE", "ROLE"]) {
        What::DatabaseRole(name(c, 2)?)
    } else if c.eat(&["ROLE"]) {
        What::Role(simple_name(c)?)
    } else {
        let privileges = privileges(c)?;
        What::Privileges {
            privileges,
            on: target(c)?,
        }
    };
    let of_role = matches!(what, What::Role(_));
    let who = who(c, revoke, of_role)?;
    let mut cascade = false;
    if revoke {
        if c.eat(&["CASCADE"]) {
            cascade = true;
        } else {
            c.eat(&["RESTRICT"]);
        }
    } else if c.eat(&["WITH", "GRANT", "OPTION"]) {
        grant_option = true;
    } else if of_role && matches!(c.word_at(0).as_deref(), Some("FOR" | "UNTIL")) {
        return Err(SfError::not_supported("GRANT ROLE with an expiration"));
    }
    end(c)?;
    // Neither is recorded for a user.
    if let (Who::User(_), What::Privileges { on, .. }) = (&who, &what)
        && (grant_option || matches!(on, Target::Future { .. } | Target::Account))
    {
        return Err(SfError::not_supported(
            "privileges for a user on the account, with a grant option or on future objects",
        ));
    }
    if !revoke && of_role && grant_option && matches!(who, Who::User(_)) {
        return Err(SfError::new(
            "000002",
            "0A000",
            "Unsupported feature 'GRANT ROLE TO USER WITH GRANT OPTION'.",
        ));
    }
    Ok(Compiled::Grant(Grant {
        revoke,
        what,
        who,
        grant_option,
        cascade,
    }))
}

fn role_after(c: &mut Cursor<'_>, clause: &str) -> SfResult<String> {
    for unsupported in [
        &["DATABASE", "ROLE"][..],
        &["APPLICATION", "ROLE"],
        &["APPLICATION"],
        &["SHARE"],
        &["SERVICE", "ROLE"],
    ] {
        if c.eat(unsupported) {
            return Err(SfError::not_supported(format!(
                "SHOW GRANTS {clause} {}",
                unsupported.join(" ")
            )));
        }
    }
    if !c.eat(&["ROLE"]) {
        return Err(syntax("expected ROLE"));
    }
    simple_name(c)
}

/// `SHOW [FUTURE] GRANTS ...` after `SHOW`, or `None` when it is another SHOW.
pub(crate) fn show(c: &mut Cursor<'_>) -> Option<SfResult<Compiled>> {
    let future = if c.eat(&["FUTURE", "GRANTS"]) {
        true
    } else if c.eat(&["GRANTS"]) {
        false
    } else {
        return None;
    };
    Some((|| {
        let of = if future {
            if c.word_at(0).as_deref() == Some("IN") {
                ShowGrantsOf::FutureIn(within(c)?)
            } else if c.eat(&["TO"]) {
                ShowGrantsOf::FutureToRole(role_after(c, "TO")?)
            } else {
                return Err(syntax("expected IN or TO"));
            }
        } else if c.eat(&["ON"]) {
            match target_of_show(c)? {
                Target::Account => ShowGrantsOf::OnAccount,
                on => ShowGrantsOf::On(on),
            }
        } else if c.eat(&["TO", "DATABASE", "ROLE"]) {
            ShowGrantsOf::ToDatabaseRole(name(c, 2)?)
        } else if c.eat(&["TO", "USER"]) {
            ShowGrantsOf::ToUser(simple_name(c)?)
        } else if c.eat(&["TO"]) {
            ShowGrantsOf::ToRole(role_after(c, "TO")?)
        } else if c.eat(&["OF", "DATABASE", "ROLE"]) {
            ShowGrantsOf::OfDatabaseRole(name(c, 2)?)
        } else if c.eat(&["OF"]) {
            ShowGrantsOf::OfRole(role_after(c, "OF")?)
        } else if c.eat(&["IN"]) {
            return Err(SfError::not_supported("SHOW GRANTS IN"));
        } else {
            ShowGrantsOf::CurrentUser
        };
        if c.eat(&["INCLUDE", "HIERARCHY"]) {
            return Err(SfError::not_supported("SHOW GRANTS ... INCLUDE HIERARCHY"));
        }
        let limit = if c.eat(&["LIMIT"]) {
            match c.next() {
                Some(Token::Number(n, _)) => match n.parse() {
                    Ok(0) => {
                        return Err(SfError::new(
                            "090037",
                            "22023",
                            "page size \"0\" must be greater than 0 in limit clause",
                        ));
                    }
                    Ok(n) => Some(n),
                    Err(_) => return Err(syntax("expected a number after LIMIT")),
                },
                _ => return Err(syntax("expected a number after LIMIT")),
            }
        } else {
            None
        };
        end(c)?;
        Ok(Compiled::ShowGrants(ShowGrants { of, limit }))
    })())
}

/// `ACCOUNT` or `[<type>] <name>` of `SHOW GRANTS ON`, which ends at `LIMIT`
/// or the end of the statement.
fn target_of_show(c: &mut Cursor<'_>) -> SfResult<Target> {
    if c.word_at(0).as_deref() == Some("ACCOUNT")
        && (c.peek_at(1).is_none() || c.word_at(1).as_deref() == Some("LIMIT"))
    {
        c.pos += 1;
        return Ok(Target::Account);
    }
    // Before `object`, which would read a database named ROLE.
    if c.clone().eat(&["DATABASE", "ROLE"])
        && c.peek_at(2).is_some()
        && c.word_at(2).as_deref() != Some("LIMIT")
    {
        c.pos += 2;
        let ty = object_types::by_name(&["DATABASE", "ROLE"]).map(|(ty, _)| ty);
        let ty = ty.ok_or_else(|| SfError::internal("no type DATABASE ROLE"))?;
        return Ok(Target::Object {
            ty: grant_type(ty),
            typed: true,
            name: name(c, 2)?,
            signature: String::new(),
        });
    }
    object(c)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::compile;

    fn grant(sql: &str) -> Grant {
        match compile(sql) {
            Ok(Compiled::Grant(g)) => g,
            other => panic!("{sql}: {other:?}"),
        }
    }

    fn shown(sql: &str) -> ShowGrants {
        match compile(sql) {
            Ok(Compiled::ShowGrants(s)) => s,
            other => panic!("{sql}: {other:?}"),
        }
    }

    fn name(parts: &[&str]) -> ObjName {
        ObjName(parts.iter().map(ToString::to_string).collect())
    }

    fn named(privileges: &[&str]) -> Privileges {
        Privileges::Named(privileges.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn privileges_on_an_object() {
        let g = grant("grant select, insert on table d.s.t to role r with grant option");
        assert_eq!(
            g,
            Grant {
                revoke: false,
                what: What::Privileges {
                    privileges: named(&["SELECT", "INSERT"]),
                    on: Target::Object {
                        ty: GrantType::Table,
                        typed: true,
                        name: name(&["D", "S", "T"]),
                        signature: String::new(),
                    },
                },
                who: Who::Role("R".into()),
                grant_option: true,
                cascade: false,
            }
        );
        // What dbt sends: no type and no ROLE.
        let g = grant("grant select on db.sch.\"my model\" to reporter");
        assert_eq!(g.who, Who::Role("REPORTER".into()));
        assert_eq!(
            g.what,
            What::Privileges {
                privileges: named(&["SELECT"]),
                on: Target::Object {
                    ty: GrantType::Table,
                    typed: false,
                    name: name(&["DB", "SCH", "my model"]),
                    signature: String::new(),
                },
            }
        );
    }

    #[test]
    fn privileges_of_several_words_and_other_types() {
        let g = grant("GRANT CREATE TABLE, USAGE ON SCHEMA d.s TO ROLE r");
        let What::Privileges { privileges, on } = g.what else {
            panic!()
        };
        assert_eq!(privileges, named(&["CREATE TABLE", "USAGE"]));
        assert!(matches!(
            on,
            Target::Object {
                ty: GrantType::Schema,
                ..
            }
        ));

        let g = grant("grant usage on file format d.s.ff to role r");
        let What::Privileges { on, .. } = g.what else {
            panic!()
        };
        let Target::Object {
            ty: GrantType::Other(ty),
            name: n,
            ..
        } = on
        else {
            panic!("{on:?}")
        };
        assert_eq!((ty.name, n), ("FILE FORMAT", name(&["D", "S", "FF"])));

        let g = grant("grant all privileges on warehouse wh to role r");
        let What::Privileges { privileges, .. } = g.what else {
            panic!()
        };
        assert_eq!(privileges, Privileges::All);
        let g = grant("grant create warehouse, monitor usage on account to role r");
        assert_eq!(
            g.what,
            What::Privileges {
                privileges: named(&["CREATE WAREHOUSE", "MONITOR USAGE"]),
                on: Target::Account
            }
        );
    }

    #[test]
    fn all_and_future_objects() {
        let g = grant("grant select on all tables in schema d.s to role r");
        assert_eq!(
            g.what,
            What::Privileges {
                privileges: named(&["SELECT"]),
                on: Target::All {
                    ty: GrantType::Table,
                    within: Within::Schema(name(&["D", "S"]))
                }
            }
        );
        let g = grant("grant all on future views in database d to role r");
        let What::Privileges { privileges, on } = g.what else {
            panic!()
        };
        assert_eq!(privileges, Privileges::All);
        let Target::Future {
            ty: GrantType::Other(ty),
            within,
        } = on
        else {
            panic!("{on:?}")
        };
        assert_eq!((ty.name, within), ("VIEW", Within::Database(name(&["D"]))));
        let g = grant("grant usage on future schemas in database d to role r");
        assert!(matches!(
            g.what,
            What::Privileges {
                on: Target::Future {
                    ty: GrantType::Schema,
                    ..
                },
                ..
            }
        ));
        // A table named ALL or FUTURE is a table.
        let g = grant("grant select on future to role r");
        assert!(matches!(
            g.what,
            What::Privileges {
                on: Target::Object { typed: false, .. },
                ..
            }
        ));
    }

    #[test]
    fn roles() {
        let g = grant("grant role analyst to role \"Parent\"");
        assert_eq!(g.what, What::Role("ANALYST".into()));
        assert_eq!(g.who, Who::Role("Parent".into()));
        let g = grant("grant role analyst to user bob;");
        assert_eq!(g.who, Who::User("BOB".into()));
        let g = grant("revoke role analyst from user bob");
        assert!(g.revoke);
        assert_eq!(g.who, Who::User("BOB".into()));
        // The clauses of privileges are accepted for a role too.
        let g = grant("grant role a to role b with grant option");
        assert!(g.grant_option);
        let g = grant("revoke grant option for role a from role b cascade");
        assert_eq!(g.what, What::Role("A".into()));
        assert!(g.grant_option && g.cascade);
        let err = compile("grant role a to user u with grant option").unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("000002", "0A000")
        );
        // A role named USER or ROLE.
        assert_eq!(
            grant("grant select on t to user").who,
            Who::Role("USER".into())
        );
        assert_eq!(
            grant("grant select on t to role").who,
            Who::Role("ROLE".into())
        );
    }

    #[test]
    fn names_that_start_with_the_word_of_a_type() {
        for (sql, parts) in [
            (
                "grant select on model.public.t to role r",
                &["MODEL", "PUBLIC", "T"][..],
            ),
            ("grant select on tag.t to role r", &["TAG", "T"]),
            ("grant select on table tag.t to role r", &["TAG", "T"]),
            ("grant select on schema.t to role r", &["SCHEMA", "T"]),
            ("grant select on stage to role r", &["STAGE"]),
        ] {
            let What::Privileges { on, .. } = grant(sql).what else {
                panic!("{sql}")
            };
            let Target::Object { ty, name: n, .. } = on else {
                panic!("{sql}: {on:?}")
            };
            assert_eq!((ty, n), (GrantType::Table, name(parts)), "{sql}");
        }
        let ShowGrantsOf::On(Target::Object { name: n, .. }) = shown("show grants on tag.t").of
        else {
            panic!()
        };
        assert_eq!(n, name(&["TAG", "T"]));
    }

    #[test]
    fn revoke_forms() {
        let g = grant("revoke grant option for select on t from role r cascade");
        assert!(g.revoke && g.grant_option && g.cascade);
        let g = grant("revoke all on database d from r restrict");
        assert!(g.revoke && !g.grant_option && !g.cascade);
        assert_eq!(g.who, Who::Role("R".into()));
    }

    #[test]
    fn show_grants_forms() {
        use ShowGrantsOf as Of;
        assert_eq!(shown("show grants").of, Of::CurrentUser);
        assert_eq!(shown("show grants on account").of, Of::OnAccount);
        assert_eq!(shown("SHOW GRANTS TO ROLE r").of, Of::ToRole("R".into()));
        assert_eq!(shown("show grants to user u").of, Of::ToUser("U".into()));
        assert_eq!(shown("show grants of role r").of, Of::OfRole("R".into()));
        assert_eq!(
            shown("show future grants in schema d.s").of,
            Of::FutureIn(Within::Schema(name(&["D", "S"])))
        );
        assert_eq!(
            shown("show future grants in database d limit 3"),
            ShowGrants {
                of: Of::FutureIn(Within::Database(name(&["D"]))),
                limit: Some(3)
            }
        );
        assert_eq!(
            shown("show future grants to role r").of,
            Of::FutureToRole("R".into())
        );
        // What dbt sends.
        assert_eq!(
            shown("show grants on db.sch.model").of,
            Of::On(Target::Object {
                ty: GrantType::Table,
                typed: false,
                name: name(&["DB", "SCH", "MODEL"]),
                signature: String::new(),
            })
        );
        let Of::On(Target::Object {
            ty: GrantType::Other(ty),
            ..
        }) = shown("show grants on warehouse wh").of
        else {
            panic!()
        };
        assert_eq!(ty.name, "WAREHOUSE");
    }

    #[test]
    fn ownership_in_a_list_and_a_database_named_role() {
        let What::Privileges { privileges, .. } =
            grant("grant ownership, select on t to role r").what
        else {
            panic!()
        };
        assert_eq!(privileges, named(&["OWNERSHIP", "SELECT"]));
        let What::Privileges { on, .. } = grant("grant usage on database role to role r").what
        else {
            panic!()
        };
        assert!(
            matches!(on, Target::Object { ty: GrantType::Database, name: n, .. } if n == name(&["ROLE"]))
        );
    }

    #[test]
    fn ownership_and_the_current_grants() {
        for (sql, expected) in [
            ("grant ownership on table t to role r", None),
            ("grant ownership on t to r", None),
            ("grant ownership on model.t to role r", None),
            (
                "grant ownership on table t to role r with grant option",
                None,
            ),
            (
                "grant ownership on table t to role r copy current grants",
                Some(CurrentGrants::Copy),
            ),
            (
                "grant ownership on table t to r revoke current grants;",
                Some(CurrentGrants::Revoke),
            ),
        ] {
            let g = grant(sql);
            assert_eq!(g.who, Who::Role("R".into()), "{sql}");
            let What::Ownership { on, current } = g.what else {
                panic!("{sql}")
            };
            assert_eq!(current, expected, "{sql}");
            assert!(matches!(
                on,
                Target::Object {
                    ty: GrantType::Table,
                    ..
                }
            ));
        }
        let g = grant("grant ownership on table t to role copy copy current grants");
        assert_eq!(g.who, Who::Role("COPY".into()));
        assert!(grant("revoke ownership on table t from role r").revoke);
        assert!(grant("revoke grant option for ownership on table t from role r").revoke);
        let err = compile("grant ownership on table t to user u").unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("511501", "23001")
        );
        for sql in [
            "grant ownership on table t to role r copy grants",
            "grant ownership table t to role r",
            "revoke ownership on table t from role r copy current grants",
        ] {
            assert_eq!(compile(sql).unwrap_err().code, "001003", "{sql}");
        }
    }

    #[test]
    fn a_limit_of_zero_is_refused() {
        let err = compile("show grants on t limit 0").unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("090037", "22023")
        );
    }

    #[test]
    fn a_database_role_is_a_grantee_of_privileges() {
        let who = |sql: &str| grant(sql).who;
        assert_eq!(
            who("grant select on t to database role d.dr"),
            Who::DatabaseRole(name(&["D", "DR"]))
        );
        assert_eq!(
            who("revoke select on t from database role dr cascade"),
            Who::DatabaseRole(name(&["DR"]))
        );
        // A role of that name.
        assert_eq!(
            who("grant select on t to database"),
            Who::Role("DATABASE".into())
        );
        assert_eq!(
            shown("show grants to database role d.dr").of,
            ShowGrantsOf::ToDatabaseRole(name(&["D", "DR"]))
        );
        assert_eq!(
            compile("grant role r to database role d.dr")
                .unwrap_err()
                .code,
            "001003"
        );
    }

    #[test]
    fn what_is_not_supported_says_so() {
        for sql in [
            "grant select on t to share s",
            "grant select on t to user u with grant option",
            "grant select on future tables in schema s to user u",
            "grant role r to user u for interval '1 day'",
            "show grants to share s",
            "show grants to role r include hierarchy",
            "grant usage on database role d.r to role r",
        ] {
            let err = compile(sql).unwrap_err();
            assert_eq!(err.code, "SNOWMOCK-0001", "{sql}: {err:?}");
        }
        for sql in [
            "grant select on t",
            "grant on t to role r",
            "grant select on t to role r with",
            "grant role r to x",
            "grant role r to share",
            "grant role r to share s",
            "grant role r to database role d.dr",
            "show grants on",
            "show future grants",
        ] {
            let err = compile(sql).unwrap_err();
            assert_eq!(err.code, "001003", "{sql}: {err:?}");
        }
    }
}
