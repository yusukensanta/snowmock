//! Part of `cargo xtask registry check`: every conformance case that fails is
//! explained in `docs/compatibility.md` (ADR 0021).
//!
//! The runner (`crates/service/tests/it/conformance.rs`) checks that the cases
//! in the list exist and fail.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Context;

const FAILING: &str = "clients/conformance/failing.txt";
const EXPLAINED: &str = "docs/compatibility.md";
const SECTION: &str = "## Conformance cases that fail";

pub(crate) fn problems(root: &Path) -> anyhow::Result<Vec<String>> {
    let read = |path: &str| {
        std::fs::read_to_string(root.join(path)).with_context(|| format!("reading {path}"))
    };
    Ok(compare(&read(FAILING)?, &read(EXPLAINED)?))
}

fn compare(failing: &str, explained: &str) -> Vec<String> {
    let mut out = Vec::new();
    let section: Vec<&str> = explained
        .lines()
        .skip_while(|l| *l != SECTION)
        .skip(1)
        .take_while(|l| !l.starts_with("## "))
        .filter_map(|l| l.strip_prefix("- **")?.split_once("**: "))
        .map(|(name, _)| name)
        .collect();
    // The groups and how many cases each has.
    let mut groups: Vec<(&str, usize)> = Vec::new();
    let mut listed = BTreeSet::new();
    for line in failing.lines() {
        if let Some(name) = line.strip_prefix("== ") {
            if groups.iter().any(|(n, _)| *n == name) {
                out.push(format!("{FAILING}: two groups are called {name}"));
            }
            groups.push((name, 0));
        } else if !line.is_empty() && !line.starts_with('#') {
            if !listed.insert(line) {
                out.push(format!("{FAILING}: {line} is listed twice"));
            }
            match groups.last_mut() {
                Some((_, cases)) => *cases += 1,
                None => out.push(format!("{FAILING}: {line} is in no group")),
            }
        }
    }
    for (name, cases) in &groups {
        if *cases == 0 {
            out.push(format!("{FAILING}: {name} has no cases"));
        }
        if !section.contains(name) {
            out.push(format!("{EXPLAINED}: \"{SECTION}\" doesn't explain {name}"));
        }
    }
    for name in section {
        if !groups.iter().any(|(n, _)| *n == name) {
            out.push(format!(
                "{EXPLAINED}: {name} explains no group of {FAILING}"
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "- **c**: no\n## Conformance cases that fail\n\n- **a**: why\n- **b**: why\n\n## Next\n- **d**: no\n";

    #[test]
    fn every_group_and_every_explanation_has_its_partner() {
        assert_eq!(
            compare("# x\n== a\nj.one\n\n== b\nj.two\n", DOC),
            Vec::<String>::new()
        );
        for (failing, found) in [
            (
                "j.one\n== a\nj.two\n== b\nj.three\n",
                "j.one is in no group",
            ),
            ("== a\n== b\nj.one\n", "a has no cases"),
            ("== a\nj.one\n", "b explains no group"),
            ("== a\nj.one\n== b\nj.one\n", "j.one is listed twice"),
            (
                "== a\nj.one\n== b\nj.two\n== c\nj.three\n",
                "doesn't explain c",
            ),
            ("== a\nj.one\n== b\nj.two\n== a\nj.three\n", "two groups"),
        ] {
            let problems = compare(failing, DOC);
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert!(problems[0].contains(found), "{problems:?}");
        }
    }
}
