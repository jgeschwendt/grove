//! The `grove` binary: `grove::run`, nothing else.

use std::process::ExitCode;

// the lib spends these; the binary only calls it
use clap as _;
use grove_api as _;
use grove_daemon as _;
use grove_ops as _;
use hotswap as _;
use nix as _;
use reqwest as _;
use rustix as _;
use serde as _;
use serde_json as _;
#[cfg(test)]
use tempfile as _;
use tokio as _;
use tracing as _;
use tracing_subscriber as _;

fn main() -> ExitCode {
    grove::run()
}
