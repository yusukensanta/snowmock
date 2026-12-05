//! Snowflake identifier rules.
//!
//! Snowflake stores unquoted identifiers in upper case and compares them
//! case-insensitively; double-quoted identifiers keep their exact case and may
//! contain any character (a doubled `""` stands for one `"`). Every place that
//! names an object goes through [`Ident`] so these rules live in one spot.

use std::fmt;

/// A resolved Snowflake identifier, stored in its canonical form.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ident(String);

impl Ident {
    /// Normalises an identifier as written in SQL.
    ///
    /// `my_table` and `MY_TABLE` both become `MY_TABLE`; `"my_table"` stays
    /// `my_table`; `"a""b"` becomes `a"b`.
    #[must_use]
    pub fn normalize(raw: &str) -> Self {
        match raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            Some(inner) if raw.len() >= 2 => Self(inner.replace("\"\"", "\"")),
            _ => Self(raw.to_uppercase()),
        }
    }

    /// The canonical name, as Snowflake shows it in `SHOW` output.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this name must be quoted to round-trip through SQL.
    #[must_use]
    pub fn needs_quotes(&self) -> bool {
        let mut chars = self.0.chars();
        let valid_start = chars
            .next()
            .is_some_and(|c| c.is_ascii_uppercase() || c == '_');
        !(valid_start
            && self
                .0
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == '$'))
    }
}

impl fmt::Display for Ident {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.needs_quotes() {
            write!(f, "\"{}\"", self.0.replace('"', "\"\""))
        } else {
            f.write_str(&self.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn unquoted_names_are_upper_cased() {
        assert_eq!(Ident::normalize("my_table").as_str(), "MY_TABLE");
        assert_eq!(Ident::normalize("My_Table"), Ident::normalize("MY_TABLE"));
    }

    #[test]
    fn quoted_names_keep_their_case() {
        assert_eq!(Ident::normalize("\"my_table\"").as_str(), "my_table");
        assert_ne!(
            Ident::normalize("\"my_table\""),
            Ident::normalize("my_table")
        );
        assert_eq!(Ident::normalize("\"a\"\"b\"").as_str(), "a\"b");
    }

    #[test]
    fn display_quotes_only_when_needed() {
        assert_eq!(Ident::normalize("orders").to_string(), "ORDERS");
        assert_eq!(Ident::normalize("\"orders\"").to_string(), "\"orders\"");
        assert_eq!(Ident::normalize("\"my table\"").to_string(), "\"my table\"");
    }

    proptest! {
        #[test]
        fn display_round_trips(name in "[a-zA-Z_][a-zA-Z0-9_ \"]{0,20}") {
            let quoted = format!("\"{}\"", name.replace('"', "\"\""));
            let ident = Ident::normalize(&quoted);
            prop_assert_eq!(Ident::normalize(&ident.to_string()), ident);
        }
    }
}
