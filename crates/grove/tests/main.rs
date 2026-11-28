//! The one integration-test binary: every module below compiles into it, so the shared
//! `common` harness builds once. Sibling files resolve beside this root.

#[cfg(test)]
mod cli_e2e;
#[cfg(test)]
mod common;
#[cfg(test)]
mod setup_e2e;

// the binary under test is spawned, never linked; the lib's own dependencies are its
use clap as _;
use grove as _;
use grove_api as _;
use grove_daemon as _;
use hotswap as _;
use reqwest as _;
use rustix as _;
use serde as _;
use serde_json as _;
use tokio as _;
use tracing as _;
use tracing_subscriber as _;
