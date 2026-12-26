//! The role hierarchy: a role granted to another role is its child, and the
//! parent has everything the child has.

use std::collections::BTreeSet;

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

/// The grants of a role to a role that give `start` something: those to it, and
/// those to the roles that it gets with them. `edges` as in [`would_cycle`];
/// each grant once, as `(child, parent)`.
#[must_use]
pub fn reached<'r>(edges: &[(&'r str, &'r str)], start: &str) -> Vec<(&'r str, &'r str)> {
    let mut found: Vec<(&str, &str)> = Vec::new();
    let mut seen = BTreeSet::from([start]);
    let mut todo = vec![start];
    while let Some(role) = todo.pop() {
        for (child, parent) in edges.iter().chain(SYSTEM_GRANTS) {
            if *parent == role && !found.contains(&(child, parent)) {
                found.push((child, parent));
                if seen.insert(child) {
                    todo.push(child);
                }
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
        let mut all = reached(&edges, "A");
        all.sort_unstable();
        assert_eq!(all, [("B", "A"), ("C", "A"), ("C", "B"), ("SYSADMIN", "C")]);
        assert_eq!(reached(&edges, "X"), []);
        assert_eq!(reached(&[], "ACCOUNTADMIN").len(), 3);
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
