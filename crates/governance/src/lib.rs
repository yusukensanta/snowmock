//! Governance: roles, privileges and policies (cloud services layer).
//!
//! Today this crate knows which privileges exist for which kind of object
//! ([`privileges`]) and how roles contain each other ([`roles`]). Grants are
//! stored by `snowmock-catalog` and nothing checks them yet; privilege checks,
//! masking, row access and tag-based policies are later work (milestone M5,
//! `docs/design.md`).

pub mod privileges;
pub mod roles;
