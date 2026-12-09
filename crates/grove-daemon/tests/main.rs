//! The one integration-test binary: every module below compiles into it, so the shared
//! `common` helpers build once. Sibling files resolve beside this root.

// dependencies the library or its unit tests use and this binary does not
use axum as _;
use notify as _;
use rustix as _;
use thiserror as _;
use tokio_stream as _;
use tower as _;

mod common;
mod drain;
mod engine;
mod http_contract;
mod observe;
mod scenario;
