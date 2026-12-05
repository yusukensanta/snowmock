//! `cargo xtask registry seed <commands-llms.txt> <functions-llms.txt>`.
//!
//! Adds every SQL command and function listed in Snowflake's documentation
//! indexes to `registry/features.yaml` at L0, with a link to its page.
//!
//! The inputs are the per-section `llms.txt` index files that
//! `https://docs.snowflake.com/llms.txt` links to: flat lists of
//! `- [LABEL](https://docs.snowflake.com/en/sql-reference/<sql|functions>/<slug>.md)`.
//! Only the label (a command or function name) and the link are kept; no page
//! text is copied (CLAUDE.md, rule 5).
//!
//! Seeding never changes an existing entry, so re-running it is idempotent and
//! hand-edited levels are safe. New entries are appended, sorted by id, after a
//! marker comment, one compact line each.
//!
//! Downloading happens outside this tool (`.github/workflows/registry-seed.yml`),
//! so the tool stays offline and testable.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Context;

use crate::registry::Kind;

const DOCS: &str = "https://docs.snowflake.com/en/sql-reference/";
const MARKER: &str =
    "# ---- Seeded from Snowflake's llms.txt indexes by `cargo xtask registry seed`. ----";

/// One command or function found in an index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Seed {
    pub id: String,
    pub kind: Kind,
    pub name: String,
    pub docs: String,
}

/// Parses an index file. `section` is `sql` (commands) or `functions`.
pub(crate) fn parse_index(text: &str, section: &str) -> Vec<Seed> {
    let (prefix, kind) = match section {
        "sql" => ("sql.", Kind::Command),
        _ => ("fn.", Kind::Function),
    };
    let base = format!("{DOCS}{section}/");
    let mut out = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("- [") else {
            continue;
        };
        let Some((label, link)) = rest.rsplit_once("](") else {
            continue;
        };
        let url = link.trim_end_matches(')');
        let Some(slug) = url
            .strip_prefix(&base)
            .and_then(|s| s.strip_suffix(".md"))
            .filter(|s| !s.is_empty() && !s.contains('/'))
        else {
            continue;
        };
        out.push(Seed {
            id: format!("{prefix}{}", slug.replace('-', "_").to_ascii_lowercase()),
            kind,
            // Labels write placeholders as *<object>*; keep just <object>.
            name: label.replace('*', "").trim().to_string(),
            docs: format!("{base}{slug}"),
        });
    }
    out
}

/// A YAML single-quoted scalar.
fn quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn line(seed: &Seed) -> String {
    let kind = match seed.kind {
        Kind::Command => "command",
        _ => "function",
    };
    format!(
        "- {{ id: {}, kind: {kind}, name: {}, docs: {}, level: L0, crate: null }}",
        quoted(&seed.id),
        quoted(&seed.name),
        quoted(&seed.docs)
    )
}

/// Appends the seeds whose id and docs link are both new. Returns the new text
/// and how many entries were added.
pub(crate) fn merge(
    registry: &str,
    existing: &[(String, String)],
    seeds: Vec<Seed>,
) -> (String, usize) {
    let ids: BTreeSet<&str> = existing.iter().map(|(id, _)| id.as_str()).collect();
    let links: BTreeSet<&str> = existing.iter().map(|(_, d)| d.as_str()).collect();
    let mut fresh: Vec<Seed> = Vec::new();
    for seed in seeds {
        let dup = ids.contains(seed.id.as_str())
            || links.contains(seed.docs.as_str())
            || fresh.iter().any(|f| f.id == seed.id);
        if !dup {
            fresh.push(seed);
        }
    }
    if fresh.is_empty() {
        return (registry.to_string(), 0);
    }
    fresh.sort_by(|a, b| a.id.cmp(&b.id));
    let mut out = registry.trim_end().to_string();
    out.push('\n');
    if !registry.contains(MARKER) {
        out.push('\n');
        out.push_str(MARKER);
        out.push('\n');
    }
    for seed in &fresh {
        out.push_str(&line(seed));
        out.push('\n');
    }
    (out, fresh.len())
}

/// Runs the seed against the two index files.
pub(crate) fn run(root: &Path, commands: &Path, functions: &Path) -> anyhow::Result<()> {
    let read =
        |p: &Path| std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()));
    let mut seeds = parse_index(&read(commands)?, "sql");
    let command_count = seeds.len();
    seeds.extend(parse_index(&read(functions)?, "functions"));
    anyhow::ensure!(
        command_count > 0 && seeds.len() > command_count,
        "no commands or no functions found; are these the sql/ and functions/ llms.txt indexes?"
    );
    let path = root.join("registry/features.yaml");
    let registry = read(&path)?;
    let existing = crate::registry::load(root)?
        .into_iter()
        .map(|e| (e.id, e.docs))
        .collect::<Vec<_>>();
    let (text, added) = merge(&registry, &existing, seeds);
    if added > 0 {
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    }
    println!("registry seed: {added} new entries");
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const COMMANDS: &str = "\
# Snowflake Documentation — SQL Commands
> Commands.

- [ALTER *<object>*](https://docs.snowflake.com/en/sql-reference/sql/alter.md)
- [CREATE TABLE](https://docs.snowflake.com/en/sql-reference/sql/create-table.md)
- [CREATE TAG](https://docs.snowflake.com/en/sql-reference/sql/create-tag.md)
- [ALTER APPLICATION ... { APPROVE | DECLINE} SPECIFICATION](https://docs.snowflake.com/en/sql-reference/sql/alter-application-approve-app-spec.md)
- [Elsewhere](https://docs.snowflake.com/en/user-guide/tables.md)
";

    #[test]
    fn parses_links_and_cleans_labels() {
        let seeds = parse_index(COMMANDS, "sql");
        assert_eq!(seeds.len(), 4);
        assert_eq!(seeds[0].id, "sql.alter");
        assert_eq!(seeds[0].name, "ALTER <object>");
        assert_eq!(
            seeds[1].docs,
            "https://docs.snowflake.com/en/sql-reference/sql/create-table"
        );
        let f = parse_index(
            "- [ARRAY_AGG](https://docs.snowflake.com/en/sql-reference/functions/array_agg.md)",
            "functions",
        );
        assert_eq!(f[0].id, "fn.array_agg");
        assert_eq!(f[0].kind, Kind::Function);
    }

    #[test]
    fn merge_skips_existing_and_is_idempotent() {
        let registry = "- id: sql.create_table\n  kind: command\n  docs: https://docs.snowflake.com/en/sql-reference/sql/create-table\n  level: L2\n  crate: x\n";
        let existing = vec![(
            "sql.create_table".to_string(),
            "https://docs.snowflake.com/en/sql-reference/sql/create-table".to_string(),
        )];
        let (once, added) = merge(registry, &existing, parse_index(COMMANDS, "sql"));
        assert_eq!(added, 3);
        assert!(once.contains(MARKER));
        assert!(
            once.starts_with(registry.trim_end()),
            "existing text is untouched"
        );

        // The result parses, with names that need quoting intact.
        let parsed: Vec<crate::registry::Entry> = serde_yaml_ng::from_str(&once).unwrap();
        assert_eq!(parsed.len(), 4);
        assert!(parsed.iter().any(|e| e.name.as_deref()
            == Some("ALTER APPLICATION ... { APPROVE | DECLINE} SPECIFICATION")));

        let existing: Vec<_> = parsed.into_iter().map(|e| (e.id, e.docs)).collect();
        let (twice, added) = merge(&once, &existing, parse_index(COMMANDS, "sql"));
        assert_eq!(added, 0);
        assert_eq!(twice, once);
    }
}
