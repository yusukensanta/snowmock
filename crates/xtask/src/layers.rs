//! `cargo xtask check-layers`: enforce the crate dependency rules in `layers.toml`.
//!
//! Rule 1: a snowmock crate may depend only on snowmock crates of lower rank.
//! Rule 2: every workspace crate (except `xtask`) must have a rank.
//! Rule 3: restricted external crates may be used directly only by the listed crates.
//! Rule 4: the release commit's `Cargo.lock` bump stays correct (see `release_lock`).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, bail};
use cargo_metadata::{DependencyKind, MetadataCommand};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Layers {
    ranks: BTreeMap<String, u32>,
    #[serde(default)]
    restricted: BTreeMap<String, Vec<String>>,
}

/// One rule violation, phrased for the person reading CI output.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Violation(pub(crate) String);

/// Checks the workspace at `root`.
pub(crate) fn check(root: &Path) -> anyhow::Result<()> {
    let layers: Layers = toml::from_str(
        &std::fs::read_to_string(root.join("layers.toml")).context("reading layers.toml")?,
    )
    .context("parsing layers.toml")?;
    let metadata = MetadataCommand::new()
        .manifest_path(root.join("Cargo.toml"))
        .no_deps()
        .exec()
        .context("running cargo metadata")?;

    let mut deps = BTreeMap::new();
    for package in metadata.workspace_packages() {
        let normal: Vec<String> = package
            .dependencies
            .iter()
            .filter(|d| d.kind == DependencyKind::Normal)
            .map(|d| d.name.clone())
            .collect();
        deps.insert(package.name.to_string(), normal);
    }

    let violations = find_violations(&layers, &deps);
    let release = crate::release_lock::check(root, &metadata)?;
    if violations.is_empty() && release.is_empty() {
        println!(
            "check-layers: {} crates OK; Cargo.lock local entries match the workspace",
            deps.len()
        );
        return Ok(());
    }
    for v in violations.iter().chain(&release) {
        eprintln!("  - {}", v.0);
    }
    bail!(
        "{} layering violation(s) (see layers.toml), {} release lock violation(s) \
         (see .github/release-please-config.json)",
        violations.len(),
        release.len()
    )
}

/// Pure rule evaluation, separated from I/O so it can be unit-tested.
fn find_violations(layers: &Layers, deps: &BTreeMap<String, Vec<String>>) -> Vec<Violation> {
    let mut out = Vec::new();
    for (krate, krate_deps) in deps {
        if krate == "xtask" {
            continue;
        }
        let Some(&rank) = layers.ranks.get(krate) else {
            out.push(Violation(format!("{krate} has no rank in layers.toml")));
            continue;
        };
        for dep in krate_deps {
            if let Some(&dep_rank) = layers.ranks.get(dep)
                && dep_rank >= rank
            {
                out.push(Violation(format!(
                    "{krate} (rank {rank}) depends on {dep} (rank {dep_rank}); \
                     dependencies must point to a lower rank"
                )));
            }
            if let Some(allowed) = layers.restricted.get(dep)
                && !allowed.contains(krate)
            {
                out.push(Violation(format!(
                    "{krate} depends on {dep}, which only {} may use directly",
                    allowed.join(", ")
                )));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layers() -> Layers {
        Layers {
            ranks: [
                ("snowmock-core", 0),
                ("snowmock-sql", 2),
                ("snowmock-server", 6),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
            restricted: [("axum".to_string(), vec!["snowmock-server".to_string()])]
                .into_iter()
                .collect(),
        }
    }

    fn deps(pairs: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        pairs
            .iter()
            .map(|(k, v)| {
                (
                    (*k).to_string(),
                    v.iter().map(|s| (*s).to_string()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn downward_dependencies_pass() {
        let d = deps(&[
            ("snowmock-core", &[]),
            ("snowmock-sql", &["snowmock-core"]),
            ("snowmock-server", &["snowmock-sql", "axum"]),
        ]);
        assert_eq!(find_violations(&layers(), &d), Vec::new());
    }

    #[test]
    fn upward_dependency_fails() {
        let d = deps(&[("snowmock-sql", &["snowmock-server"])]);
        let v = find_violations(&layers(), &d);
        assert_eq!(v.len(), 1);
        assert!(v[0].0.contains("must point to a lower rank"));
    }

    #[test]
    fn restricted_dependency_fails() {
        let d = deps(&[("snowmock-sql", &["axum"])]);
        assert_eq!(find_violations(&layers(), &d).len(), 1);
    }

    #[test]
    fn unranked_crate_fails() {
        let d = deps(&[("snowmock-new", &[])]);
        assert_eq!(find_violations(&layers(), &d).len(), 1);
    }
}
