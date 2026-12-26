//! What may be written behind a key: `RELY`, `COMMENT '…'`, `ENABLE`,
//! `NOT ENFORCED`, `DEFERRABLE`, `ON DELETE …` and the like.
//!
//! sqlparser reads some of them and fails for `RELY`. They all mean one of
//! three things (recorded 2026-12-26): `RELY` and `COMMENT` are kept with the
//! key, most ask for what a key is anyway, and the rest ask for what Snowflake
//! can't do: it accepts such a key, and doesn't keep it. So they are taken out
//! of the statement here, before it is parsed, and given back by the place of
//! the key, which sqlparser keeps: that of its first column in `UNIQUE (a, b)`,
//! and that of the column in `a INT UNIQUE`.

use snowmock_core::{SfError, SfResult};
use sqlparser::ast::Ident;
use sqlparser::tokenizer::{Location, Token, TokenWithSpan};

/// What the options of a key say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyOptions {
    /// `RELY` or `NORELY`, if one was written.
    pub rely: Option<bool>,
    /// `COMMENT '…'` of a key that is not part of a column.
    pub comment: Option<String>,
    /// Whether Snowflake keeps the key.
    pub kept: bool,
}

impl Default for KeyOptions {
    fn default() -> Self {
        Self {
            rely: None,
            comment: None,
            kept: true,
        }
    }
}

/// The kinds of keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Primary,
    Unique,
    Foreign,
}

/// The options of the keys of a statement, by kind and place.
#[derive(Debug, Default)]
pub(crate) struct Written(Vec<(Kind, Location, KeyOptions)>);

impl Written {
    /// Those of the key of `kind` whose first column is `column`. A column can
    /// have several of a kind: `before` is how many came before this one.
    pub(crate) fn of(&self, kind: Kind, column: Option<&Ident>, before: usize) -> KeyOptions {
        let at = column.map(|c| c.span.start);
        let here = |(k, l, _): &&(Kind, Location, KeyOptions)| *k == kind && Some(*l) == at;
        let found = self.0.iter().filter(here).nth(before);
        found.map(|(_, _, o)| o.clone()).unwrap_or_default()
    }
}

/// The tokens of a statement without white space, by their places in it.
struct Reader<'t> {
    tokens: &'t [TokenWithSpan],
    places: Vec<usize>,
    pos: usize,
}

impl Reader<'_> {
    fn token(&self, ahead: usize) -> Option<&Token> {
        let place = self.places.get(self.pos + ahead)?;
        Some(&self.tokens[*place].token)
    }

    fn is(&self, ahead: usize, word: &str) -> bool {
        matches!(self.token(ahead), Some(Token::Word(w))
            if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
    }

    fn at(&self, words: &[&str]) -> bool {
        words.iter().enumerate().all(|(i, word)| self.is(i, word))
    }

    fn eat(&mut self, words: &[&str]) -> bool {
        let found = self.at(words);
        if found {
            self.pos += words.len();
        }
        found
    }

    fn location(&self) -> Option<Location> {
        let place = self.places.get(self.pos)?;
        Some(self.tokens[*place].span.start)
    }

    /// Goes behind the bracket that closes the one here.
    fn skip_brackets(&mut self) {
        let mut depth = 0_usize;
        while let Some(token) = self.token(0) {
            match token {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            self.pos += 1;
            if depth == 0 {
                return;
            }
        }
    }

    /// Goes behind `<name>[.<name>…]`, but not behind the end.
    fn skip_name(&mut self) {
        self.pos += 1;
        while matches!(self.token(0), Some(Token::Period)) {
            self.pos += 2;
        }
        self.pos = self.pos.min(self.places.len());
    }

    /// Goes behind `<table> [(<columns>)]`.
    fn skip_table(&mut self) {
        self.skip_name();
        if matches!(self.token(0), Some(Token::LParen)) {
            self.skip_brackets();
        }
    }

    /// The options here. `own`: of a key that is not part of a column, whose
    /// `COMMENT` is its own.
    fn options(&mut self, kind: Kind, own: bool) -> SfResult<KeyOptions> {
        let mut found = KeyOptions::default();
        loop {
            let rely = match (self.is(0, "RELY"), self.is(0, "NORELY")) {
                (true, _) => Some(true),
                (_, true) => Some(false),
                _ => None,
            };
            if rely.is_some() {
                if found.rely.is_some_and(|before| Some(before) != rely) {
                    return Err(SfError::new(
                        "001461",
                        "42601",
                        "SQL compilation error:\nConflicting constraint properties",
                    ));
                }
                found.rely = rely;
                self.pos += 1;
                continue;
            }
            if own && self.is(0, "COMMENT") {
                let text = match self.token(1) {
                    Some(Token::SingleQuotedString(text)) => Some(text.clone()),
                    Some(Token::DollarQuotedString(text)) => Some(text.value.clone()),
                    _ => None,
                };
                if text.is_some() {
                    found.comment = text;
                    self.pos += 2;
                    continue;
                }
            }
            if !self.asks(kind, &mut found.kept) {
                return Ok(found);
            }
        }
    }

    /// Goes behind an option that is neither `RELY` nor `COMMENT`; false if
    /// there is none. `kept` becomes false for one that Snowflake can't do.
    fn asks(&mut self, kind: Kind, kept: &mut bool) -> bool {
        const AS_IT_IS: &[&[&str]] = &[
            &["NOT", "ENFORCED"],
            &["ENFORCED"],
            &["NOT", "DEFERRABLE"],
            &["INITIALLY", "DEFERRED"],
            &["DISABLE", "NOVALIDATE"],
        ];
        const NEVER: &[&[&str]] = &[
            &["DEFERRABLE"],
            &["INITIALLY", "IMMEDIATE"],
            &["ENABLE", "VALIDATE"],
            &["ENABLE", "NOVALIDATE"],
            &["ENABLE"],
            &["DISABLE", "VALIDATE"],
        ];
        if AS_IT_IS.iter().any(|words| self.eat(words)) {
            return true;
        }
        if NEVER.iter().any(|words| self.eat(words)) {
            *kept = false;
            return true;
        }
        if self.eat(&["DISABLE"]) {
            return true;
        }
        if kind != Kind::Foreign {
            return false;
        }
        if self.eat(&["MATCH", "FULL"]) {
            return true;
        }
        if self.eat(&["MATCH", "SIMPLE"]) || self.eat(&["MATCH", "PARTIAL"]) {
            *kept = false;
            return true;
        }
        let before = self.pos;
        if self.eat(&["ON", "UPDATE"]) || self.eat(&["ON", "DELETE"]) {
            if self.eat(&["NO", "ACTION"]) {
                return true;
            }
            let others: &[&[&str]] = &[
                &["CASCADE"],
                &["RESTRICT"],
                &["SET", "NULL"],
                &["SET", "DEFAULT"],
            ];
            if others.iter().any(|words| self.eat(words)) {
                *kept = false;
                return true;
            }
        }
        self.pos = before;
        false
    }
}

/// Takes the options of keys out of the tokens of a `CREATE TABLE` or an
/// `ALTER TABLE … ADD`, and the words `FOREIGN KEY` before the `REFERENCES` of
/// a column, which sqlparser doesn't know there.
///
/// # Errors
/// `001461` for `RELY NORELY`.
pub(crate) fn take(tokens: &mut Vec<TokenWithSpan>) -> SfResult<Written> {
    let places = tokens.iter().enumerate();
    let places = places.filter(|(_, t)| !matches!(t.token, Token::Whitespace(_)));
    let mut reader = Reader {
        tokens,
        places: places.map(|(at, _)| at).collect(),
        pos: 0,
    };
    let mut written = Written::default();
    // Places among the meaningful tokens, from and to.
    let mut out: Vec<(usize, usize)> = Vec::new();
    let alters = reader.at(&["ALTER"]);
    if !find_elements(&mut reader) {
        return Ok(written);
    }
    while reader.token(0).is_some() {
        element(&mut reader, &mut written, &mut out)?;
        if !matches!(reader.token(0), Some(Token::Comma)) {
            break;
        }
        reader.pos += 1;
        if alters {
            skip_add(&mut reader);
        }
    }
    let gone: Vec<usize> = out
        .iter()
        .flat_map(|(from, to)| reader.places[*from..*to].iter().copied())
        .collect();
    let mut at = 0;
    tokens.retain(|_| {
        at += 1;
        gone.binary_search(&(at - 1)).is_err()
    });
    Ok(written)
}

/// Goes to the first element of the table that the statement makes or changes;
/// false for any other statement.
fn find_elements(reader: &mut Reader<'_>) -> bool {
    if reader.eat(&["ALTER", "TABLE"]) {
        reader.eat(&["IF", "EXISTS"]);
        reader.skip_name();
        // The first change can be another one, `DROP CONSTRAINT k, ADD …`.
        while !reader.is(0, "ADD") {
            while !matches!(reader.token(0), Some(Token::Comma)) {
                match reader.token(0) {
                    None => return false,
                    Some(Token::LParen) => reader.skip_brackets(),
                    Some(_) => reader.pos += 1,
                }
            }
            reader.pos += 1;
        }
        skip_add(reader);
        return true;
    }
    if !reader.eat(&["CREATE"]) {
        return false;
    }
    // `OR REPLACE`, `TEMPORARY` and the like.
    while !reader.is(0, "TABLE") {
        if !matches!(reader.token(0), Some(Token::Word(_))) {
            return false;
        }
        reader.pos += 1;
    }
    reader.pos += 1;
    reader.eat(&["IF", "NOT", "EXISTS"]);
    reader.skip_name();
    // Clauses can come before the columns (recorded 2026-12-26). Some have
    // brackets of their own, and some a name, which can be any word:
    // `CLUSTER BY (a)`, `TAG (…)`, `ROW ACCESS POLICY p ON (a)`, `x = (…)`.
    loop {
        match reader.token(0) {
            None | Some(Token::SemiColon) => return false,
            Some(Token::LParen) => {
                reader.pos += 1;
                return true;
            }
            Some(Token::Eq) => {
                reader.pos += 1;
                if matches!(reader.token(0), Some(Token::LParen)) {
                    reader.skip_brackets();
                } else {
                    reader.skip_name();
                }
                continue;
            }
            _ => {}
        }
        if ["AS", "LIKE", "CLONE", "USING"]
            .iter()
            .any(|w| reader.is(0, w))
        {
            return false;
        }
        if reader.eat(&["POLICY"]) {
            reader.skip_name();
            continue;
        }
        let brackets = ["BY", "TAG", "ON"].iter().any(|w| reader.is(0, w));
        reader.pos += 1;
        if brackets && matches!(reader.token(0), Some(Token::LParen)) {
            reader.skip_brackets();
        }
    }
}

/// Goes behind `ADD [COLUMN] [IF NOT EXISTS]`.
fn skip_add(reader: &mut Reader<'_>) {
    if reader.eat(&["ADD"]) {
        reader.eat(&["COLUMN"]);
        reader.eat(&["IF", "NOT", "EXISTS"]);
    }
}

/// Reads a column or a key, up to the comma or the bracket behind it.
fn element(
    reader: &mut Reader<'_>,
    written: &mut Written,
    out: &mut Vec<(usize, usize)>,
) -> SfResult<()> {
    let start = reader.pos;
    if reader.eat(&["CONSTRAINT"]) {
        reader.pos += 1;
    }
    let kind = [
        (Kind::Primary, &["PRIMARY", "KEY"][..]),
        (Kind::Unique, &["UNIQUE"]),
        (Kind::Foreign, &["FOREIGN", "KEY"]),
    ];
    let kind = kind.iter().find(|(_, words)| reader.eat(words));
    if let Some((kind, _)) = kind
        && matches!(reader.token(0), Some(Token::LParen))
    {
        reader.pos += 1;
        let place = reader.location();
        reader.pos -= 1;
        reader.skip_brackets();
        if *kind == Kind::Foreign && reader.eat(&["REFERENCES"]) {
            reader.skip_table();
        }
        let from = reader.pos;
        let options = reader.options(*kind, true)?;
        out.push((from, reader.pos));
        written.0.extend(place.map(|place| (*kind, place, options)));
        return Ok(());
    }
    // A column: its name, its type and what is behind them.
    reader.pos = start;
    let place = reader.location();
    reader.pos += 1;
    while let Some(token) = reader.token(0) {
        match token {
            Token::Comma | Token::RParen => break,
            Token::LParen => {
                reader.skip_brackets();
                continue;
            }
            _ => {}
        }
        let words = reader.pos;
        let kind = if reader.eat(&["PRIMARY", "KEY"]) {
            Kind::Primary
        } else if reader.eat(&["UNIQUE"]) {
            Kind::Unique
        } else if reader.eat(&["FOREIGN", "KEY", "REFERENCES"]) {
            out.push((words, words + 2));
            reader.skip_table();
            Kind::Foreign
        } else if reader.eat(&["REFERENCES"]) {
            reader.skip_table();
            Kind::Foreign
        } else {
            reader.pos += 1;
            continue;
        };
        let from = reader.pos;
        let options = reader.options(kind, false)?;
        out.push((from, reader.pos));
        written.0.extend(place.map(|place| (kind, place, options)));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::KeyOptions;
    use crate::{Compiled, NewConstraint, TableChange, compile};

    fn keys(sql: &str) -> Vec<NewConstraint> {
        let compiled = match compile(sql).unwrap() {
            Compiled::WithOptions(create, _) => *create,
            other => other,
        };
        match compiled {
            Compiled::CreateTable { constraints, .. } => constraints,
            Compiled::AlterTable { changes, .. } => changes
                .into_iter()
                .flat_map(|change| match change {
                    TableChange::AddColumn { keys, .. } => keys,
                    TableChange::AddConstraint(key) => vec![key],
                    _ => Vec::new(),
                })
                .collect(),
            other => panic!("{other:?}"),
        }
    }

    /// Each key of `sql` as `<columns>:<RELY or NORELY>:<comment>`, with `-`
    /// for one that isn't kept.
    fn options(sql: &str) -> String {
        let shown = |key: NewConstraint| {
            let KeyOptions {
                rely,
                comment,
                kept,
            } = key.options;
            let rely = rely.map_or("", |r| if r { "RELY" } else { "NORELY" });
            let columns = key.columns.join(",");
            let kept = if kept { "" } else { "-" };
            format!("{kept}{columns}:{rely}:{}", comment.unwrap_or_default())
        };
        let all: Vec<String> = keys(sql).into_iter().map(shown).collect();
        all.join(" ")
    }

    /// Recorded 2026-12-26.
    #[test]
    fn options_are_those_of_their_key() {
        assert_eq!(
            options(
                "create table t (a int constraint k primary key rely comment 'of a', \
                 b number(10, 2) unique norely not null, c int unique, \
                 constraint u unique (c, b) disable novalidate rely comment 'of u', \
                 foreign key (c) references p (id) rely, unique (b))"
            ),
            "A:RELY: B:NORELY: C:: C,B:RELY:of u C:RELY: B::"
        );
        for (written, kept) in [
            ("", true),
            ("enable", false),
            ("enable novalidate rely", false),
            ("disable", true),
            ("disable validate", false),
            ("not enforced", true),
            ("enforced", true),
            ("deferrable", false),
            ("not deferrable initially deferred", true),
            ("initially immediate", false),
            ("rely rely", true),
        ] {
            for sql in [
                format!("create table t (a int, unique (a) {written})"),
                format!("create table t (a int primary key {written})"),
                format!("alter table t add constraint k unique (a) {written}"),
                format!("alter table s.t add column a int unique {written}, add column b int"),
            ] {
                assert_eq!(keys(&sql)[0].options.kept, kept, "{sql}");
            }
        }
        for (written, kept) in [
            ("match full on update no action on delete no action", true),
            ("match simple", false),
            ("on delete cascade rely", false),
            ("on update set null", false),
        ] {
            for sql in [
                format!("create table t (a int, foreign key (a) references d.s.p (id) {written})"),
                format!("create table t (a int references p {written}, b int)"),
                format!("create table t (a int foreign key references p (id) {written})"),
            ] {
                assert_eq!(keys(&sql)[0].options.kept, kept, "{sql}");
            }
        }
    }

    #[test]
    fn options_are_found_wherever_the_key_is() {
        // Recorded 2026-12-26.
        let sql = "create table t (a int, unique (a) comment $$it's$$ rely)";
        assert_eq!(options(sql), "A:RELY:it's");
        let sql = "alter table t drop constraint k, add foreign key (a) references p (id) \
                   on delete cascade, add b int unique rely";
        assert_eq!(options(sql), "-A:: B:RELY:");
        let sql = "alter table t drop constraint add, add b int unique enable";
        assert_eq!(options(sql), "-B::");
        let sql = "create table t (x int, add int primary key rely, column int unique enable)";
        assert_eq!(options(sql), "ADD:RELY: -COLUMN::");
        for sql in [
            "alter table t add a int references",
            "alter table t add foreign key (a) references",
            "create table t (a int references",
            "create table t (a int references s.",
            "create table t (a int unique",
            "create table t (constraint",
            "create table",
            "alter table",
            "alter table t add",
            "alter table t drop column",
            "create table t (a number(1",
        ] {
            assert_eq!(compile(sql).unwrap_err().code, "001003", "{sql}");
        }
    }

    /// Recorded 2026-12-26.
    #[test]
    fn clauses_can_come_before_the_columns() {
        for (clause, option, kept) in [
            ("comment = 'x'", "rely", "A:RELY:"),
            ("comment = 'x'", "deferrable", "-A::"),
            ("cluster by (a)", "rely", "A:RELY:"),
            ("cluster by (a) comment = '('", "deferrable", "-A::"),
            ("data_retention_time_in_days = 1", "enable", "-A::"),
            ("with tag (cost = 'x')", "rely", "A:RELY:"),
            ("row access policy s.p on (a)", "deferrable", "-A::"),
            // Names that are words of other clauses.
            ("with aggregation policy tag", "deferrable", "-A::"),
            ("with aggregation policy s.clone", "rely", "A:RELY:"),
        ] {
            let sql = format!("create table t {clause} (a int primary key {option})");
            assert_eq!(options(&sql), kept, "{sql}");
            let sql = format!("create table t {clause} (a int, unique (a) {option})");
            assert_eq!(options(&sql), kept, "{sql}");
        }
        let sql = "create table t comment = 'x' (a int references p (id) on delete cascade)";
        assert_eq!(options(sql), "-A::");
    }

    /// Recorded 2026-12-26.
    #[test]
    fn a_column_can_have_several_keys_of_a_kind() {
        let sql = "create table t (a int constraint u1 unique enable constraint u2 unique rely)";
        assert_eq!(options(sql), "-A:: A:RELY:");
        let sql = "create table t (a int primary key rely primary key enable)";
        assert_eq!(options(sql), "A:RELY: -A::");
    }

    /// Recorded 2026-12-26.
    #[test]
    fn a_column_can_refer_to_several_tables() {
        let both = |first: &str, second: &str| {
            options(&format!(
                "create table t (a int references p (id) {first} references p2 (id) {second})"
            ))
        };
        assert_eq!(both("", "on delete cascade"), "A:: -A::");
        assert_eq!(both("on delete cascade", "rely"), "-A:: A:RELY:");
        let sql = "create table t (a int references p (id) rely \
                   foreign key references p2 (id) match simple)";
        assert_eq!(options(sql), "A:RELY: -A::");
    }

    #[test]
    fn what_is_no_option_stays() {
        let conflict = compile("create table t (a int primary key rely norely)");
        assert_eq!(conflict.unwrap_err().code, "001461");
        for sql in [
            "create table t (a int, unique (a) comment = 'x')",
            "create table t (a int, unique (a) on delete cascade)",
            "create table t (a int primary key validate)",
            "create table t (a int rely)",
        ] {
            assert_eq!(compile(sql).unwrap_err().code, "001003", "{sql}");
        }
        // Names, and words in other places.
        let sql = "create table t (rely int default 1 comment 'unique rely', \"unique\" int, \
                   comment varchar(3)) comment = 'rely'";
        assert_eq!(options(sql), "");
        compile("select 1 as rely, 2 as enable").unwrap();
    }
}
