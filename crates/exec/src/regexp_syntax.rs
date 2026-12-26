//! Snowflake's syntax of regular expressions, written in that of the `regex` crate.
//!
//! The two agree on most patterns. What is read otherwise on Snowflake (recorded,
//! #384):
//!
//! - `\w`, `\d` and the other classes hold ASCII characters only.
//! - There are no groups that start with `(?`, so no flags and no look-ahead, and
//!   no references to a group.
//! - A repetition of a repetition is one of its result: `a*?` is `(a*)?`, which is
//!   as greedy as `a*`. For the crate it is a lazy one.
//! - Its reasons for a pattern that isn't valid have other words.
//!
//! Snowflake writes these reasons like the RE2 library, whose other rules for
//! literal characters are followed too: `{` that starts no count is one, and in
//! square brackets `[`, `&&`, `~~` and `--` mean nothing.

/// The members of the classes `\w`, `\d` and `\s`.
const WORD: &str = "0-9A-Za-z_";
const DIGIT: &str = "0-9";
const SPACE: &str = r"\t\n\f\r ";

/// `pattern` for the `regex` crate and its number of groups, or the reason why
/// Snowflake rejects it. The crate can still reject the result.
pub(crate) fn translate(pattern: &str) -> Result<(String, usize), String> {
    let mut reader = Reader {
        pattern,
        at: 0,
        out: String::with_capacity(pattern.len() + 8),
    };
    let mut groups = 0_usize;
    // Where the groups that are open start in the result.
    let mut open = Vec::new();
    // What is before this place, and where that starts in the result.
    let mut last = Last::Nothing;
    let mut atom = 0;
    while let Some(c) = reader.next() {
        let start = reader.at - c.len_utf8();
        let written = reader.out.len();
        match c {
            '*' | '+' | '?' if last == Last::Nothing => {
                return Err(format!("no argument for repetition operator: {c}"));
            }
            '*' | '+' | '?' => {
                last = Last::Repeated(match last {
                    // Of two that differ the result is any number.
                    Last::Repeated(before) => {
                        reader.out.pop();
                        if before == c { c } else { '*' }
                    }
                    Last::Counted if c == '?' => {
                        reader.out.insert_str(atom, "(?:");
                        reader.out.push(')');
                        c
                    }
                    _ => c,
                });
                if let Last::Repeated(c) = last {
                    reader.out.push(c);
                }
                continue;
            }
            '{' => match count(&pattern[start..]) {
                Some(count) if last == Last::Nothing => {
                    return Err(format!("no argument for repetition operator: {count}"));
                }
                Some(count) if !is_size(count) => {
                    return Err(format!("invalid repetition size: {count}"));
                }
                Some(count) => {
                    reader.out.push_str(count);
                    reader.at = start + count.len();
                    last = Last::Counted;
                    continue;
                }
                None => reader.out.push_str(r"\{"),
            },
            '\\' => reader.escape(false)?,
            '[' => reader.class(start)?,
            '(' => {
                groups += 1;
                open.push(written);
                reader.out.push(c);
            }
            ')' => {
                let group = open.pop();
                atom = group.ok_or_else(|| format!("unexpected ): {pattern}"))?;
                reader.out.push(c);
            }
            ']' | '}' => {
                reader.out.push('\\');
                reader.out.push(c);
            }
            _ => reader.out.push(c),
        }
        if c != ')' {
            atom = written;
        }
        last = if matches!(c, '(' | '|') {
            Last::Nothing
        } else {
            Last::Atom
        };
    }
    if !open.is_empty() {
        return Err(format!("missing ): {pattern}"));
    }
    Ok((reader.out, groups))
}

/// What a repetition operator would repeat.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Last {
    /// The start of the pattern, of a group or of a side of `|`.
    Nothing,
    Atom,
    /// Something with this operator.
    Repeated(char),
    /// Something with a count.
    Counted,
}

/// The count such as `{2}`, `{2,}` or `{2,3}` at the start of `text`.
fn count(text: &str) -> Option<&str> {
    let end = text.find('}')?;
    let inner = &text[1..end];
    let (least, most) = inner.split_once(',').unwrap_or((inner, "0"));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    (!least.is_empty() && digits(least) && digits(most)).then(|| &text[..=end])
}

/// Whether the numbers of a `count` are at most 1000 and in order.
fn is_size(count: &str) -> bool {
    let numbers = count.trim_matches(['{', '}']).split(',');
    let numbers = numbers.filter(|n| !n.is_empty());
    let numbers: Option<Vec<u32>> = numbers.map(|n| n.parse().ok()).collect();
    numbers.is_some_and(|n| n.is_sorted() && n.iter().all(|n| *n <= 1000))
}

struct Reader<'a> {
    pattern: &'a str,
    /// The place of the next character.
    at: usize,
    out: String,
}

impl Reader<'_> {
    fn peek(&self) -> Option<char> {
        self.pattern[self.at..].chars().next()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += c.len_utf8();
        Some(c)
    }

    /// The escape sequence after a backslash, in square brackets if `in_class`.
    fn escape(&mut self, in_class: bool) -> Result<(), String> {
        let Some(c) = self.next() else {
            return Err(r"trailing \".to_string());
        };
        match c {
            'w' => self.members("", WORD),
            'W' => self.members("^", WORD),
            'd' => self.members("", DIGIT),
            'D' => self.members("^", DIGIT),
            's' => self.members("", SPACE),
            'S' => self.members("^", SPACE),
            'b' if !in_class => self.out.push_str(r"(?-u:\b)"),
            'B' if !in_class => self.out.push_str(r"(?-u:\B)"),
            'a' | 'f' | 'n' | 'r' | 't' | 'v' => {
                self.out.push('\\');
                self.out.push(c);
            }
            'x' => {
                self.out.push('\\');
                self.out.push(c);
                if self.peek() == Some('{') {
                    let rest = &self.pattern[self.at..];
                    let end = rest.find('}').map_or(rest.len(), |end| end + 1);
                    self.out.push_str(&rest[..end]);
                    self.at += end;
                }
            }
            c if c.is_ascii() && !c.is_ascii_alphanumeric() => self.literal(c),
            c => return Err(format!("invalid escape sequence: \\{c}")),
        }
        Ok(())
    }

    /// A class of ASCII characters. The crate can have it inside another.
    fn members(&mut self, negation: &str, members: &str) {
        self.out.push('[');
        self.out.push_str(negation);
        self.out.push_str(members);
        self.out.push(']');
    }

    fn literal(&mut self, c: char) {
        let mut buffer = [0; 4];
        let text: &str = c.encode_utf8(&mut buffer);
        self.out.push_str(&regex::escape(text));
    }

    /// The rest of the square brackets that open at `start`.
    fn class(&mut self, start: usize) -> Result<(), String> {
        let missing = format!("missing ]: {}", &self.pattern[start..]);
        self.out.push('[');
        if self.peek() == Some('^') {
            self.at += 1;
            self.out.push('^');
        }
        let first = self.at;
        loop {
            let at = self.at;
            let Some(c) = self.next() else {
                return Err(missing);
            };
            if c == ']' && at > first {
                break;
            }
            let rest = &self.pattern[at..];
            // The end is looked for after the start: `[[:]` holds `[` and `:`.
            let end = rest.strip_prefix("[:").and_then(|name| name.find(":]"));
            if let Some(end) = end {
                let name = &rest[..end + 4];
                if !is_named_class(name) {
                    return Err(format!("invalid character class range: {name}"));
                }
                self.out.push_str(name);
                self.at = at + name.len();
                continue;
            }
            self.member(c)?;
            let least = &self.pattern[at..self.at];
            let holds_many = c == '\\' && rest[1..].starts_with(CLASS_LETTERS);
            let mut rest = self.pattern[self.at..].chars();
            if !holds_many && rest.next() == Some('-') && rest.next().is_some_and(|c| c != ']') {
                self.at += 1;
                self.out.push('-');
                let start = self.at;
                if let Some(end) = self.next() {
                    self.member(end)?;
                }
                let most = &self.pattern[start..self.at];
                if let (Some(least), Some(most)) = (character(least), character(most))
                    && least > most
                {
                    let range = &self.pattern[at..self.at];
                    return Err(format!("invalid character class range: {range}"));
                }
            }
        }
        self.out.push(']');
        Ok(())
    }

    /// The member `c` of square brackets, or the escape sequence that it starts.
    fn member(&mut self, c: char) -> Result<(), String> {
        if c == '\\' {
            return self.escape(true);
        }
        self.literal(c);
        Ok(())
    }
}

/// The character that a `member` of square brackets stands for, if that is plain to
/// see: itself or an escaped sign.
fn character(member: &str) -> Option<char> {
    let mut chars = member.strip_prefix('\\').unwrap_or(member).chars();
    let c = chars.next()?;
    let is_plain = chars.next().is_none() && (member.len() == c.len_utf8() || !c.is_alphanumeric());
    is_plain.then_some(c)
}

const CLASS_LETTERS: [char; 6] = ['w', 'W', 'd', 'D', 's', 'S'];

/// Whether `name` is one such as `[:alpha:]` or `[:^alpha:]`.
fn is_named_class(name: &str) -> bool {
    const NAMES: [&str; 14] = [
        "alnum", "alpha", "ascii", "blank", "cntrl", "digit", "graph", "lower", "print", "punct",
        "space", "upper", "word", "xdigit",
    ];
    let name = name.trim_matches(['[', ']', ':']);
    NAMES.contains(&name.strip_prefix('^').unwrap_or(name))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Whether `pattern` matches the whole of each text.
    fn matches<const N: usize>(pattern: &str, texts: [&str; N]) -> [bool; N] {
        let regex = regex::Regex::new(&format!(r"\A(?:{})\z", translate(pattern).unwrap().0));
        let regex = regex.unwrap_or_else(|e| panic!("{pattern}: {e}"));
        texts.map(|text| regex.is_match(text))
    }

    #[test]
    fn classes_hold_ascii_only() {
        for (pattern, inside, outside) in [
            (r"\w", "z", "é"),
            (r"\W", "é", "z"),
            (r"\d", "7", "٣"),
            (r"\D", "٣", "7"),
            (r"\s", "\t", "\u{a0}"),
            (r"\S", "\u{a0}", " "),
            (r"[\w-]", "-", "é"),
            (r"[^\w]", "é", "a"),
            (r"[\D]", "٣", "7"),
            (r"[[:alpha:]]", "a", "é"),
            (r"[[:^alpha:]]", "é", "a"),
            (r"[[:digit:]x]", "x", "٣"),
        ] {
            assert_eq!(
                matches(pattern, [inside, outside]),
                [true, false],
                "{pattern}"
            );
        }
        // A boundary is one between an ASCII word character and another.
        assert_eq!(matches(r"a\bé", ["aé"]), [true]);
        assert_eq!(matches(r"a\Bé", ["aé"]), [false]);
        assert_eq!(matches(r"a\Bb", ["ab"]), [true]);
    }

    #[test]
    fn what_starts_nothing_is_a_character() {
        for (pattern, text) in [
            ("a{", "a{"),
            ("a{x}", "a{x}"),
            ("a{,2}", "a{,2}"),
            ("a]}", "a]}"),
            (r"\<\_\-\/\{", "<_-/{"),
            ("[]a]", "]"),
            ("[^]a]", "b"),
            ("[[a]", "["),
            ("[a&&b]", "&"),
            ("[a~~b]", "~"),
            ("[a-]", "-"),
            ("[-a]", "-"),
            (r"[\]\-]", "]"),
            ("[+--]", ","),
            ("[[:a]", ":"),
            ("[[:]", ":"),
            ("[[:]", "["),
            ("a#b c", "a#b c"),
            (r"a\ b", "a b"),
            (r"a[\ ]b", "a b"),
            ("a\\\nb", "a\nb"),
            (r"\x41\x{e9}", "Aé"),
            (r"[\x41-\x43]", "B"),
        ] {
            assert_eq!(matches(pattern, [text]), [true], "{pattern}");
        }
        for (pattern, text) in [
            ("[a-c]{2,3}", "abc"),
            ("a{2}", "aa"),
            ("(a|b)*", "ab"),
            ("^*a", "a"),
        ] {
            assert_eq!(matches(pattern, [text]), [true], "{pattern}");
        }
    }

    #[test]
    fn a_repetition_is_never_lazy() {
        for (pattern, written) in [
            ("a*?", "a*"),
            ("a+?", "a*"),
            ("a??", "a?"),
            ("a???", "a?"),
            ("a+??", "a*"),
            ("a**", "a*"),
            ("a*+b", "a*b"),
            ("a{2}?", "(?:a{2})?"),
            ("ba{1,2}{3}??", "b(?:a{1,2}{3})?"),
            ("x(a|b){2}?", "x(?:(a|b){2})?"),
            ("a{2}*", "a{2}*"),
            ("a*{2}", "a*{2}"),
            ("[a]*?", "[a]*"),
            (r"\.*?", r"\.*"),
            ("a{,2}?", r"a\{,2\}?"),
            (r"a\??", r"a\??"),
        ] {
            assert_eq!(translate(pattern).unwrap().0, written, "{pattern}");
        }
    }

    #[test]
    fn a_bad_pattern_has_a_reason() {
        let nothing = "no argument for repetition operator:";
        for (pattern, reason) in [
            ("(", "missing ): (".into()),
            ("a(b", "missing ): a(b".into()),
            ("a)", "unexpected ): a)".into()),
            ("a)(b", "unexpected ): a)(b".into()),
            ("[", "missing ]: [".into()),
            ("a[b", "missing ]: [b".into()),
            ("[]", "missing ]: []".into()),
            ("*a", format!("{nothing} *")),
            ("a|+", format!("{nothing} +")),
            ("({2})", format!("{nothing} {{2}}")),
            ("(?i)a", format!("{nothing} ?")),
            ("a(?=b)b", format!("{nothing} ?")),
            (r"(a)\1", r"invalid escape sequence: \1".into()),
            (r"\é", r"invalid escape sequence: \é".into()),
            (r"a\", r"trailing \".into()),
            (r"[a\", r"trailing \".into()),
            (r"\Aa", r"invalid escape sequence: \A".into()),
            (r"a\z", r"invalid escape sequence: \z".into()),
            (r"\pL", r"invalid escape sequence: \p".into()),
            ("a{1001}", "invalid repetition size: {1001}".into()),
            ("a{2,1001}", "invalid repetition size: {2,1001}".into()),
            ("a{3,2}", "invalid repetition size: {3,2}".into()),
            ("[z-a]", "invalid character class range: z-a".into()),
            (r"[a\]-\[]", r"invalid character class range: \]-\[".into()),
            (r"[\b]", r"invalid escape sequence: \b".into()),
            ("[[:foo:]]", "invalid character class range: [:foo:]".into()),
        ] {
            assert_eq!(translate(pattern), Err(reason), "{pattern}");
        }
        // The crate finds these.
        for pattern in [r"[a-\d]", r"\x{"] {
            assert!(
                regex::Regex::new(&translate(pattern).unwrap().0).is_err(),
                "{pattern}"
            );
        }
    }
}
