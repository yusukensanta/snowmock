//! Developer tasks: `cargo xtask <command>`.
//!
//! - `check-layers`     enforce crate ranks and restricted dependencies (`layers.toml`),
//!   and the workspace facts the release commit's `Cargo.lock` bump relies on
//! - `registry check`   validate `registry/features.yaml` and its proof requirements,
//!   and that every failing conformance case is explained
//! - `registry stats`   print coverage per fidelity level
//! - `registry coverage` write `docs/coverage.md` from the registry and the conformance cases
//! - `conformance stats` print the pass rate of the conformance cases
//! - `registry seed`    add every documented command and function at L0
//!   (`registry seed <commands-llms.txt> <functions-llms.txt>`)

use std::path::{Path, PathBuf};
use std::process::ExitCode;

mod conformance;
mod coverage;
mod layers;
mod registry;
mod release_lock;
mod seed;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: cargo xtask <check-layers | registry check | registry stats | registry coverage | registry seed <commands> <functions> | conformance stats>"
    );
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = workspace_root();
    let result = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["check-layers"] => layers::check(&root),
        ["registry", "check"] => registry::check(&root),
        ["registry", "stats"] => registry::stats(&root),
        ["conformance", "stats"] => conformance::stats(&root),
        ["registry", "coverage"] => coverage::write(&root),
        ["registry", "seed", commands, functions] => {
            seed::run(&root, Path::new(commands), Path::new(functions))
                .and_then(|()| coverage::write(&root))
        }
        _ => return usage(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}
