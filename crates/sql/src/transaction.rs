//! `BEGIN` and `START TRANSACTION`.
//!
//! ```text
//! BEGIN [ WORK | TRANSACTION ] [ NAME <name> ]
//! START TRANSACTION [ NAME <name> ]
//! ```
//!
//! Only these whole statements are recognised here. A `BEGIN` that opens a
//! Snowflake Scripting block has more after it and goes to the other parsers.

use crate::Compiled;

/// `Compiled::Begin` when `sql` is one of the forms above, else `None`.
pub(crate) fn compile(sql: &str) -> Option<Compiled> {
    // Comments can stand anywhere, as on Snowflake (recorded 2026-12-26).
    let words = crate::stage::only_words(sql, &["BEGIN", "START"])?;
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    // In this order: `WORK` and `TRANSACTION` are not names.
    let (["BEGIN", "WORK" | "TRANSACTION", rest @ ..]
    | ["START", "TRANSACTION", rest @ ..]
    | ["BEGIN", rest @ ..]) = words.as_slice()
    else {
        return None;
    };
    // The name is only a label.
    let named = matches!(rest, ["NAME", name] if name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$'));
    (rest.is_empty() || named).then_some(Compiled::Begin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_forms_of_begin() {
        for sql in [
            "begin",
            "BEGIN;",
            "Begin Work",
            "BEGIN TRANSACTION",
            "begin name t1",
            "BEGIN TRANSACTION NAME load_1;",
            "start transaction",
            "START TRANSACTION NAME t1 ;",
            "/* a */ begin -- b",
            "begin /* a */ transaction // b\n name t1 /* c */;",
        ] {
            assert_eq!(compile(sql), Some(Compiled::Begin), "{sql}");
        }
        for sql in [
            "BEGIN RETURN 1; END",
            "BEGIN\n  LET x := 1;\nEND;",
            "begin name",
            "begin name a b",
            "start",
            "start transaction read only",
            "commit",
            "select 1",
            "",
        ] {
            assert_eq!(compile(sql), None, "{sql}");
        }
    }
}
