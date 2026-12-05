//! Developer tasks: `cargo xtask <command>`.
//!
//! - `check-layers`     enforce crate ranks and restricted dependencies (`layers.toml`)
//! - `registry check`   validate `registry/features.yaml` and its proof requirements
//! - `registry stats`   print coverage per fidelity level

use std::path::{Path, PathBuf};
use std::process::ExitCode;

mod layers;
mod registry;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

fn usage() -> ExitCode {
    eprintln!("usage: cargo xtask <check-layers | registry check | registry stats>");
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
