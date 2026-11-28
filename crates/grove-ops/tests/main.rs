//! The one integration-test binary: every module below compiles into it, so shared
//! helpers build once. Sibling files resolve beside this root.

// the library's dependencies link into this binary too and none is used here
use anyhow as _;
use gix as _;
use opentelemetry as _;
use opentelemetry_http as _;
use opentelemetry_otlp as _;
use opentelemetry_sdk as _;
use rustix as _;
use serde as _;
use serde_json as _;
use tempfile as _;
use thiserror as _;
use toml_edit as _;
use unicode_normalization as _;

mod harness_meta;
