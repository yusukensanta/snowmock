//! The role hierarchy: a role granted to another role is its child, and the
//! parent has everything the child has.

use std::collections::{BTreeMap, BTreeSet};

/// Whether granting `child` to `parent` would make a role contain itself:
/// they are the same role, or `parent` is already below `child`. `edges` are
/// the existing grants of a role to a role, as `(child, parent)`; those between
/// the system roles are always counted.
#[must_use]
pub fn would_cycle(edges: &[(&str, &str)], child: &str, parent: &str) -> bool {
    let edges = || edges.iter().chain(SYSTEM_GRANTS);
    let mut below: BTreeSet<&str> = BTreeSet::new();
    let mut todo = vec![child];
    while let Some(role) = todo.pop() {
        if role == parent {
            return true;
        }
        if below.insert(role) {
            todo.extend(edges().filter(|(_, p)| *p == role).map(|(c, _)| *c));
        }
    }
    false
}

/// The grants of a role to a role that give the roles `starts` something:
/// those to them, and those to the roles that they get. `edges` as in
/// [`would_cycle`]; each grant once, as `(child, parent)`, in order.
#[must_use]
pub fn reached<'r>(
    edges: &[(&'r str, &'r str)],
    starts: &BTreeSet<&'r str>,
) -> BTreeSet<(&'r str, &'r str)> {
    let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (child, parent) in edges.iter().chain(SYSTEM_GRANTS) {
        children.entry(parent).or_default().push(child);
    }
    let mut found = BTreeSet::new();
    let mut seen = starts.clone();
    let mut todo: Vec<&str> = starts.iter().copied().collect();
    while let Some(role) = todo.pop() {
        for child in children.get(role).into_iter().flatten() {
            found.insert((*child, role));
            if seen.insert(child) {
                todo.push(child);
            }
        }
    }
    found
}

/// Names of the roles every Snowflake account has. snowmock does not store
/// them as objects, and a grant can still name them.
pub const SYSTEM_ROLES: &[&str] = &[
    "ACCOUNTADMIN",
    "ORGADMIN",
    "PUBLIC",
    "SECURITYADMIN",
    "SYSADMIN",
    "USERADMIN",
];

/// The system roles granted to each other in every account, as
/// `(child, parent)`. `ORGADMIN` is granted to no role.
const SYSTEM_GRANTS: &[(&str, &str)] = &[
    ("SECURITYADMIN", "ACCOUNTADMIN"),
    ("SYSADMIN", "ACCOUNTADMIN"),
    ("USERADMIN", "SECURITYADMIN"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_role_gets_what_its_roles_have() {
        let edges = [
            ("C", "B"),
            ("B", "A"),
            ("C", "A"),
            ("SYSADMIN", "C"),
            ("X", "Y"),
        ];
        let from = |starts: &[&'static str]| {
            let starts = starts.iter().copied().collect();
            reached(&edges, &starts).into_iter().collect::<Vec<_>>()
        };
        let all = [("B", "A"), ("C", "A"), ("C", "B"), ("SYSADMIN", "C")];
        assert_eq!(from(&["A"]), all);
        assert_eq!(from(&["A", "B", "X"]), all);
        assert_eq!(from(&["X"]), []);
        assert_eq!(from(&["ACCOUNTADMIN"]).len(), 3);
    }

    #[test]
    fn a_role_cannot_contain_itself() {
        let edges = [("C", "B"), ("B", "A")];
        assert!(would_cycle(&edges, "A", "A"));
        assert!(would_cycle(&edges, "A", "C"), "A is above C already");
        assert!(would_cycle(&edges, "A", "B"));
        assert!(!would_cycle(&edges, "C", "A"), "again, the long way");
        assert!(!would_cycle(&edges, "D", "A"));
        assert!(!would_cycle(&edges, "C", "D"));
    }

    #[test]
    fn the_system_roles_have_a_hierarchy() {
        assert!(would_cycle(&[], "ACCOUNTADMIN", "USERADMIN"));
        assert!(would_cycle(&[("R", "SYSADMIN")], "ACCOUNTADMIN", "R"));
        assert!(!would_cycle(&[("R", "SYSADMIN")], "R", "ACCOUNTADMIN"));
        assert!(!would_cycle(&[], "SYSADMIN", "SECURITYADMIN"));
    }
}
