//! The name of an upload in the `PUT` that the Go driver sends for one file.
//!
//! For each file the driver sends the `PUT` again, to get a URL for it, and
//! means to replace the local path by the name in the stage. But from the
//! path's end it cuts only the characters that the name has too
//! (`strings.TrimRight`), and then adds the name. A whole path goes away like
//! that; of a pattern, the part up to the last wildcard stays: for
//! `part_*.csv` it asks for `part_*part_0.csv.gz`.

/// One element of a pattern, by the rules of Go's `filepath.Glob`.
enum Element {
    One(char),
    AnyOne,
    Any,
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

/// The elements of `pattern`, and whether its last class is still open. A `\`
/// at the end has lost the character it escapes to the driver's cut, and is
/// left out.
fn elements(pattern: &[char]) -> (Vec<Element>, bool) {
    let mut chars = pattern.iter().copied().peekable();
    let mut elements = Vec::new();
    let mut open = false;
    while let Some(c) = chars.next() {
        elements.push(match c {
            '*' => Element::Any,
            '?' => Element::AnyOne,
            '\\' => match chars.next() {
                Some(escaped) => Element::One(escaped),
                None => break,
            },
            '[' => {
                let negated = chars.next_if_eq(&'^').is_some();
                let mut ranges = Vec::new();
                open = true;
                while let Some(c) = chars.next() {
                    if c == ']' {
                        open = false;
                        break;
                    }
                    let first = if c == '\\' {
                        chars.next().unwrap_or(c)
                    } else {
                        c
                    };
                    let last = match chars.next_if_eq(&'-') {
                        Some(_) => chars.next().unwrap_or(first),
                        None => first,
                    };
                    ranges.push((first, last));
                }
                Element::Class { negated, ranges }
            }
            c => Element::One(c),
        });
    }
    (elements, open)
}

/// Whether some name that `pattern` and anything after it match is `name`.
fn begins(pattern: &[char], name: &[char]) -> bool {
    let (mut elements, open) = elements(pattern);
    // The driver cuts the `]` of a class only when the name has one too, and
    // may have cut characters of the class with it, so it can match any.
    if open {
        if !name.contains(&']') {
            return false;
        }
        elements.pop();
        elements.push(Element::AnyOne);
    }
    // `reached[i]`: the elements so far match the first `i` characters.
    let mut reached = vec![false; name.len() + 1];
    reached[0] = true;
    for element in elements {
        if let Element::Any = element {
            let first = reached.iter().position(|r| *r).unwrap_or(reached.len());
            reached[first..].fill(true);
            continue;
        }
        for i in (0..name.len()).rev() {
            let c = name[i];
            let one = match &element {
                Element::One(expected) => c == *expected,
                Element::AnyOne | Element::Any => true,
                Element::Class { negated, ranges } => {
                    ranges.iter().any(|(a, b)| (*a..=*b).contains(&c)) != *negated
                }
            };
            reached[i + 1] = reached[i] && one;
        }
        reached[0] = false;
    }
    reached.contains(&true)
}

/// The file's name in `sent`, the last part of the path in such a `PUT`, or
/// `None` when it can be more than one.
///
/// A split of `sent` into what is left of a pattern and a name is possible
/// when the pattern's last character isn't in the name, or the driver would
/// have cut it, and when the pattern can match the name. When the pattern ends
/// in an open `[` and the name begins with the rest of it, the split is inside
/// brackets and isn't considered. Without a possible split, `sent` is a file's
/// name that has such characters of its own, unless a split inside brackets
/// after a `*` or `?` fits: then the file's name can have a `]` alone.
///
/// `*_*a_b.csv` can be `a_b.csv` or `_*a_b.csv`. Hardly a file has a `*` or a
/// `\` in its name, so such a name only counts when there is no other. A `?` is
/// not so rare (`index.html?page=2`), and brackets aren't either.
pub(crate) fn uploaded(sent: &str) -> Option<&str> {
    if !sent.contains(['*', '?', '[', '\\']) {
        return Some(sent);
    }
    let chars: Vec<char> = sent.chars().collect();
    let mut names: Vec<&str> = Vec::new();
    let mut unclear = false;
    for (split, (at, _)) in sent.char_indices().enumerate().skip(1) {
        let (pattern, name) = chars.split_at(split);
        let cut = pattern.last().is_none_or(|last| name.contains(last));
        let bracket = name.iter().find(|c| matches!(c, '[' | ']'));
        let inside = bracket == Some(&']') && elements(pattern).1;
        if cut || !begins(pattern, name) {
            continue;
        }
        if inside {
            unclear |= pattern.contains(&'*') || pattern.contains(&'?');
        } else {
            names.push(&sent[at..]);
        }
    }
    let rare = ['*', '\\'];
    if names.iter().any(|name| !name.contains(rare)) {
        names.retain(|name| !name.contains(rare));
    }
    match names[..] {
        [] => (!unclear).then_some(sent),
        [name] => Some(name),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the driver sends for the file `name`, found by `pattern`.
    fn sent(pattern: &str, name: &str) -> String {
        let kept = pattern.trim_end_matches(|c| name.contains(c));
        format!("{kept}{name}")
    }

    #[test]
    fn names_are_found_after_the_pattern() {
        for (pattern, name) in [
            ("a.csv", "a.csv.gz"),
            ("part_*.csv", "part_0.csv.gz"),
            ("*", "a.csv.gz"),
            ("a?.csv", "a1.csv.gz"),
            ("a[12].csv", "a1.csv.gz"),
            ("a[^2-9].csv", "a1.csv.gz"),
            ("a*[12].csv", "ax1.csv.gz"),
            ("*_*.csv", "a_b.csv.gz"),
            ("data_*_*.csv", "data_1_2.csv.gz"),
            (".env[12]", ".env1.gz"),
            // The driver cuts the pattern's own `]` here.
            ("a*[12].csv", "a[x]1.csv.gz"),
            ("sales_*_[0-9].csv", "sales_[x]_9.csv.gz"),
            // Names with characters of patterns.
            ("*.csv", "a[1].csv.gz"),
            ("*", "index.html?page=2.gz"),
            ("part_*", "part_1?part_2.gz"),
            ("a*b.csv", "a*b.csv.gz"),
            ("[2024]sales.csv", "[2024]sales.csv.gz"),
            // Escapes.
            ("report\\[1\\]_*.csv", "report[1]_a.csv.gz"),
            ("part\\_*.csv", "part_0.csv.gz"),
            ("my\\_file.csv", "my_file.csv.gz"),
            ("report\\[1\\].csv", "report[1].csv.gz"),
            ("*\\_0.csv", "part_0.csv.gz"),
            // A `]` alone.
            ("*", "a].csv.gz"),
            ("a*.csv", "a].csv.gz"),
            ("日本*.csv", "日本語.csv.gz"),
        ] {
            let sent = sent(pattern, name);
            assert_eq!(uploaded(&sent), Some(name), "{pattern}: {sent}");
        }
        // `*[12].csv` with `x1.csv`, or `*.csv` with `[12]x1.csv`.
        assert_eq!(uploaded("*[12]x1.csv.gz"), None);
        // The pattern's `]` is cut, and the name has one alone.
        assert_eq!(uploaded(&sent("a*[0-9].csv", "ax]_1.csv.gz")), None);
        // `*` with `page?page=2`, or `*page?` with `page=2`.
        assert_eq!(uploaded("*page?page=2.gz"), None);
    }

    /// Every pattern of up to four elements with every name of up to four
    /// characters that it matches: never a wrong name without a word.
    #[test]
    fn no_name_is_wrong() {
        fn words(of: &[&str], longest: usize) -> Vec<String> {
            let mut all = vec![String::new()];
            let mut last = all.clone();
            for _ in 0..longest {
                last = last
                    .iter()
                    .flat_map(|w| of.iter().map(move |e| format!("{w}{e}")))
                    .collect();
                all.extend(last.iter().cloned());
            }
            all.split_off(1)
        }
        /// `begins` matches the start of a name, so a full match needs an end.
        fn matches(pattern: &str, name: &str) -> bool {
            let chars = |s: &str| s.chars().chain(['\n']).collect::<Vec<_>>();
            begins(&chars(pattern), &chars(name))
        }
        let names = words(&["a", "1", "_", "."], 4);
        let (mut right, mut refused) = (0, 0);
        for pattern in words(&["*", "?", "[a1]", "[^a]", "a", "\\_", "."], 4) {
            for name in names.iter().filter(|name| matches(&pattern, name)) {
                for name in [name.clone(), format!("{name}.gz")] {
                    match uploaded(&sent(&pattern, &name)) {
                        Some(found) => {
                            assert_eq!(found, name, "{pattern}");
                            right += 1;
                        }
                        None => refused += 1,
                    }
                }
            }
        }
        assert!(right > refused, "{right} found, {refused} refused");
    }
}
