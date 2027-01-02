//! `cargo xtask registry check|stats` (and `seed`, in `seed.rs`): the feature registry (`registry/features.yaml`).
//!
//! Every Snowflake command, function, object type, view and parameter has a
//! fidelity level. A level is a claim, and each claim needs proof:
//!
//! | Level | Meaning                         | Proof checked here                    |
//! |-------|---------------------------------|---------------------------------------|
//! | L0    | parsed, rejected clearly        | entry exists                          |
//! | L1    | accepted and stored             | `crate` is set                        |
//! | L2    | behaviour emulated              | `internals_note` file exists          |
//! | L3    | verified against real Snowflake | every `conformance` path exists       |
//!
//! Functions that DataFusion provides run although they are at L0. `measured`
//! says how a few calls of them compared with Snowflake.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, bail};
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
pub(crate) enum Level {
    L0,
    L1,
    L2,
    L3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Command,
    Function,
    Object,
    View,
    Parameter,
}

/// How calls of a function compared with Snowflake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Measured {
    /// Every compared call agreed.
    Same,
    /// Some calls agreed, the others fail in snowmock.
    Partial,
    /// A call returns something else than Snowflake.
    Differs,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub(crate) id: String,
    pub(crate) kind: Kind,
    /// Command or function name as Snowflake writes it (`CREATE TABLE`).
    #[serde(default)]
    pub(crate) name: Option<String>,
    pub(crate) docs: String,
    pub(crate) level: Level,
    #[serde(default)]
    pub(crate) measured: Option<Measured>,
    #[serde(rename = "crate")]
    krate: Option<String>,
    #[serde(default)]
    edition: Option<String>,
    #[serde(default)]
    internals_note: Option<String>,
    #[serde(default)]
    conformance: Vec<String>,
}

pub(crate) fn load(root: &Path) -> anyhow::Result<Vec<Entry>> {
    let path = root.join("registry/features.yaml");
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_yaml_ng::from_str(&text).context("parsing registry/features.yaml")
}

/// Problems with one entry, or with the registry as a whole.
fn problems(root: &Path, entries: &[Entry]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for e in entries {
        if !seen.insert(e.id.as_str()) {
            out.push(format!("{}: duplicate id", e.id));
        }
        if e.name.as_deref().is_some_and(|n| n.trim().is_empty()) {
            out.push(format!("{}: name must not be blank", e.id));
        }
        if !e.docs.starts_with("https://docs.snowflake.com/") {
            out.push(format!("{}: docs must link to docs.snowflake.com", e.id));
        }
        if let Some(edition) = &e.edition
            && !["standard", "enterprise", "business-critical"].contains(&edition.as_str())
        {
            out.push(format!("{}: unknown edition {edition}", e.id));
        }
        if e.measured.is_some() && (e.kind != Kind::Function || e.level != Level::L0) {
            out.push(format!("{}: measured is only for functions at L0", e.id));
        }
        if e.level >= Level::L1 && e.krate.is_none() {
            out.push(format!(
                "{}: L1 and above must name the crate that implements it",
                e.id
            ));
        }
        if e.level >= Level::L2 {
            match &e.internals_note {
                Some(note) if root.join(note).is_file() => {}
                Some(note) => out.push(format!("{}: internals note {note} does not exist", e.id)),
                None => out.push(format!("{}: L2 and above need an internals_note", e.id)),
            }
        }
        if e.level == Level::L3 {
            if e.conformance.is_empty() {
                out.push(format!("{}: L3 needs conformance cases", e.id));
            }
            for case in &e.conformance {
                if !root.join("clients/conformance/cases").join(case).is_file() {
                    out.push(format!("{}: conformance case {case} does not exist", e.id));
                }
            }
        }
    }
    out
}

/// Validates the registry and the proof behind each level.
pub(crate) fn check(root: &Path) -> anyhow::Result<()> {
    let entries = load(root)?;
    let mut problems = problems(root, &entries);
    problems.extend(crate::conformance::problems(root)?);
    if problems.is_empty() {
        crate::coverage::check(root, &entries, &crate::conformance::counts(root)?)?;
        println!("registry: {} entries OK", entries.len());
        return Ok(());
    }
    for p in &problems {
        eprintln!("  - {p}");
    }
    bail!("{} registry problem(s)", problems.len())
}

/// Prints how many entries sit at each level, per kind.
pub(crate) fn stats(root: &Path) -> anyhow::Result<()> {
    let entries = load(root)?;
    let mut by_level: BTreeMap<Level, usize> = BTreeMap::new();
    for e in &entries {
        *by_level.entry(e.level).or_default() += 1;
    }
    let commands = entries.iter().filter(|e| e.kind == Kind::Command).count();
    let commands_l1 = entries
        .iter()
        .filter(|e| e.kind == Kind::Command && e.level >= Level::L1)
        .count();
    println!("entries: {} ({commands} commands)", entries.len());
    if let Some(percent) = (commands_l1 * 100).checked_div(commands) {
        println!("commands at L1+: {commands_l1}/{commands} ({percent}%)");
    }
    for (level, count) in by_level {
        println!("{level:?}: {count}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(level: Level) -> Entry {
        Entry {
            id: "sql.create_table".into(),
            kind: Kind::Command,
            name: None,
            docs: "https://docs.snowflake.com/en/sql-reference/sql/create-table".into(),
            level,
            measured: None,
            krate: None,
            edition: None,
            internals_note: None,
            conformance: vec![],
        }
    }

    #[test]
    fn l0_needs_no_proof() {
        assert_eq!(
            problems(Path::new("."), &[entry(Level::L0)]),
            Vec::<String>::new()
        );
    }

    #[test]
    fn l2_without_note_is_reported() {
        let mut e = entry(Level::L2);
        e.krate = Some("snowmock-catalog".into());
        let p = problems(Path::new("."), &[e]);
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("internals_note"));
    }

    #[test]
    fn measured_is_only_for_functions_at_l0() {
        let mut e = entry(Level::L0);
        e.measured = Some(Measured::Same);
        assert_eq!(problems(Path::new("."), &[e]).len(), 1);
        let mut e = entry(Level::L0);
        e.kind = Kind::Function;
        e.measured = Some(Measured::Same);
        assert_eq!(problems(Path::new("."), &[e]).len(), 0);
    }

    #[test]
    fn duplicate_ids_are_reported() {
        let p = problems(Path::new("."), &[entry(Level::L0), entry(Level::L0)]);
        assert!(p.iter().any(|m| m.contains("duplicate")));
    }
}
