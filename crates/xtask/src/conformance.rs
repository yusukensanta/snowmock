//! The conformance cases (ADR 0021) as far as their files tell, without running them:
//!
//! - part of `cargo xtask registry check`: every case that fails is explained in
//!   `docs/compatibility.md`
//! - `cargo xtask conformance stats` and the table in `docs/coverage.md`: the pass rate
//!
//! The runner (`crates/service/tests/it/conformance.rs`) checks that the cases
//! in the list exist and fail.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::Context;

const FAILING: &str = "clients/conformance/failing.txt";
const CASES: &str = "clients/conformance/cases";
const EXPLAINED: &str = "docs/compatibility.md";
const SECTION: &str = "## Conformance cases that fail";

pub(crate) fn problems(root: &Path) -> anyhow::Result<Vec<String>> {
    let read = |path: &str| {
        std::fs::read_to_string(root.join(path)).with_context(|| format!("reading {path}"))
    };
    Ok(compare(&read(FAILING)?, &read(EXPLAINED)?))
}

/// How many cases an area has, and how many of them pass.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Count {
    pub(crate) cases: usize,
    pub(crate) pass: usize,
    /// A mark of which cases there are and which of them fail.
    pub(crate) mark: u32,
}

impl Count {
    /// Rounded down, so that 100% means every case.
    pub(crate) fn percent(&self) -> usize {
        (self.pass * 100).checked_div(self.cases).unwrap_or(0)
    }
}

/// The counts by suite and area.
pub(crate) type Counts = BTreeMap<(String, String), Count>;

pub(crate) fn counts(root: &Path) -> anyhow::Result<Counts> {
    let failing = std::fs::read_to_string(root.join(FAILING)).context("reading failing.txt")?;
    let mut out = Counts::new();
    for suite in std::fs::read_dir(root.join(CASES)).with_context(|| format!("reading {CASES}"))? {
        let suite = suite?;
        for file in std::fs::read_dir(suite.path())? {
            let path = file?.path();
            let area = path.file_stem().unwrap_or_default().to_string_lossy();
            let key = (suite.file_name().to_string_lossy().into(), area.into());
            out.insert(key, count(&std::fs::read_to_string(&path)?, &failing));
        }
    }
    Ok(out)
}

fn count(cases: &str, failing: &str) -> Count {
    let ids = cases.lines().filter_map(|l| l.strip_prefix("== "));
    let mut out = Count::default();
    for id in ids {
        let fails = failing.lines().any(|l| l == id);
        out.cases += 1;
        out.pass += usize::from(!fails);
        // FNV-1a, which no version of Rust changes.
        for byte in id.bytes().chain([u8::from(fails)]) {
            out.mark = (out.mark ^ u32::from(byte)).wrapping_mul(0x0100_0193);
        }
    }
    out
}

/// Prints the pass rate of each suite and area as Markdown, for the summary of a CI run.
pub(crate) fn stats(root: &Path) -> anyhow::Result<()> {
    let counts = counts(root)?;
    let mut suites: BTreeMap<&str, Count> = BTreeMap::new();
    for ((suite, _), count) in &counts {
        let total = suites.entry(suite).or_default();
        total.cases += count.cases;
        total.pass += count.pass;
    }
    println!("| Conformance cases | Pass | Cases | Rate |\n| --- | --- | --- | --- |");
    for (suite, total) in suites {
        let Count { cases, pass, .. } = total;
        println!("| **{suite}** | {pass} | {cases} | {}% |", total.percent());
        for ((_, area), count) in counts.iter().filter(|((s, _), _)| s == suite) {
            let Count { cases, pass, .. } = count;
            println!("| {area} | {pass} | {cases} | {}% |", count.percent());
        }
    }
    Ok(())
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
    fn a_case_passes_when_it_is_not_listed() {
        let cases = "# == a.x\n== a.b\n> SELECT '\n  == a.y'\n== a.bc\n== a.d\n";
        let found = count(cases, "== a.d\na.b\n");
        assert_eq!((found.cases, found.pass), (3, 2));
        assert_ne!(found.mark, count(cases, "a.d\n").mark, "another one fails");
        let other = cases.replace("a.bc", "a.e");
        assert_ne!(found.mark, count(&other, "a.b\n").mark, "another case");
        assert_eq!((found.percent(), Count::default().percent()), (66, 0));
    }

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
