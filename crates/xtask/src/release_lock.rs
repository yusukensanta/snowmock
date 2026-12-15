//! Part of `cargo xtask check-layers`: keep the release commit's `Cargo.lock` bump correct.
//!
//! The release commit bumps the version of every `Cargo.lock` entry without a
//! `source` (the `toml` extra-file in `.github/release-please-config.json`,
//! #171). That writes the right lock only while
//!
//! - every workspace crate inherits `version.workspace = true`, and
//! - the lock entries without a `source` are exactly the workspace members
//!   (no path dependency outside the workspace).
//!
//! Release branches get no CI (#52), so a break would show up only after a
//! release merged. This check runs on every PR instead (#172).

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Context;
use cargo_metadata::Metadata;
use serde::Deserialize;

use crate::layers::Violation;

const CONFIG: &str = ".github/release-please-config.json";

#[derive(Deserialize)]
struct Lock {
    #[serde(default)]
    package: Vec<LockPackage>,
}

#[derive(Deserialize)]
struct LockPackage {
    name: String,
    source: Option<String>,
}

/// Reads the members' manifests and `Cargo.lock` under `root`.
pub(crate) fn check(root: &Path, metadata: &Metadata) -> anyhow::Result<Vec<Violation>> {
    let mut manifests = Vec::new();
    for package in metadata.workspace_packages() {
        let text = std::fs::read_to_string(&package.manifest_path)
            .with_context(|| format!("reading {}", package.manifest_path))?;
        manifests.push((package.name.to_string(), text));
    }
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).context("reading Cargo.lock")?;
    find_violations(&manifests, &lock)
}

/// Pure evaluation over `(crate name, Cargo.toml text)` pairs and the lock text.
fn find_violations(manifests: &[(String, String)], lock: &str) -> anyhow::Result<Vec<Violation>> {
    let mut out = Vec::new();
    for (name, text) in manifests {
        let manifest: toml::Table =
            toml::from_str(text).with_context(|| format!("parsing the manifest of {name}"))?;
        if !inherits_workspace_version(&manifest) {
            out.push(Violation(format!(
                "{name} does not set `version.workspace = true`; the release commit bumps \
                 every Cargo.lock entry without a `source` to the workspace version \
                 (jsonpath in {CONFIG}), so this crate's lock entry would go wrong"
            )));
        }
    }

    let lock: Lock = toml::from_str(lock).context("parsing Cargo.lock")?;
    let local: BTreeSet<&str> = lock
        .package
        .iter()
        .filter(|p| p.source.is_none())
        .map(|p| p.name.as_str())
        .collect();
    let members: BTreeSet<&str> = manifests.iter().map(|(n, _)| n.as_str()).collect();
    for name in local.difference(&members) {
        out.push(Violation(format!(
            "{name} is in Cargo.lock without a `source` but is not a workspace member; \
             the release commit would set its version to the workspace version \
             (jsonpath in {CONFIG})"
        )));
    }
    for name in members.difference(&local) {
        out.push(Violation(format!(
            "workspace member {name} has no Cargo.lock entry without a `source`, so the \
             release commit would not bump it (jsonpath in {CONFIG}); run `cargo update --workspace`"
        )));
    }
    Ok(out)
}

/// `version.workspace = true` and `version = { workspace = true }` parse the same.
fn inherits_workspace_version(manifest: &toml::Table) -> bool {
    manifest
        .get("package")
        .and_then(|p| p.get("version"))
        .and_then(|v| v.get("workspace"))
        .and_then(toml::Value::as_bool)
        == Some(true)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const INHERITED: &str = "[package]\nname = \"a\"\nversion.workspace = true\n";

    fn manifests(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(n, t)| ((*n).to_string(), (*t).to_string()))
            .collect()
    }

    fn lock(local: &[&str], registry: &[&str]) -> String {
        let local = local
            .iter()
            .map(|name| format!("\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n"));
        let registry = registry.iter().map(|name| {
            format!(
                "\n[[package]]\nname = \"{name}\"\nversion = \"1.0.0\"\n\
                 source = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
            )
        });
        std::iter::once("version = 4\n".to_string())
            .chain(local)
            .chain(registry)
            .collect()
    }

    #[test]
    fn inherited_versions_and_matching_lock_pass() {
        let m = manifests(&[
            ("a", INHERITED),
            (
                "b",
                "[package]\nname = \"b\"\nversion = { workspace = true }\n",
            ),
        ]);
        let v = find_violations(&m, &lock(&["a", "b"], &["serde"])).unwrap();
        assert_eq!(v, Vec::new());
    }

    #[test]
    fn own_version_fails_and_names_the_crate() {
        let m = manifests(&[
            ("a", INHERITED),
            ("b", "[package]\nname = \"b\"\nversion = \"0.1.0\"\n"),
        ]);
        let v = find_violations(&m, &lock(&["a", "b"], &[])).unwrap();
        assert_eq!(v.len(), 1);
        assert!(
            v[0].0
                .starts_with("b does not set `version.workspace = true`")
        );
        assert!(v[0].0.contains(CONFIG));
    }

    #[test]
    fn missing_version_fails() {
        let m = manifests(&[("a", "[package]\nname = \"a\"\n")]);
        assert_eq!(find_violations(&m, &lock(&["a"], &[])).unwrap().len(), 1);
    }

    #[test]
    fn path_dependency_outside_the_workspace_fails() {
        let m = manifests(&[("a", INHERITED)]);
        let v = find_violations(&m, &lock(&["a", "vendored"], &["serde"])).unwrap();
        assert_eq!(v.len(), 1);
        assert!(
            v[0].0
                .starts_with("vendored is in Cargo.lock without a `source`")
        );
        assert!(v[0].0.contains(CONFIG));
    }

    #[test]
    fn member_missing_from_the_lock_fails() {
        let m = manifests(&[("a", INHERITED), ("b", INHERITED)]);
        let v = find_violations(&m, &lock(&["a"], &["b"])).unwrap();
        assert_eq!(v.len(), 1);
        assert!(
            v[0].0
                .starts_with("workspace member b has no Cargo.lock entry")
        );
        assert!(v[0].0.contains(CONFIG));
    }
}
