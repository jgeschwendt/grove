# .config

nextest profiles: `default` (local and pre-commit) excludes the slow tier; `ci` (`NEXTEST_PROFILE=ci`) runs everything and reports slow tests.

## Invariants

- The slow tier is a naming convention enforced by a nextest filter: a test named `slow_*` is excluded by `default` and included by `ci`, so a tier is visible at the call site and needs no registration. `#[ignore]` is forbidden, since an ignored test runs under neither profile. `crates/grove-ops/tests/harness_meta.rs` enforces both.
