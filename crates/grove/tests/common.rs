//! What both end-to-end suites share: the built binary they spawn.

use std::path::Path;

/// The built `grove` binary, which every end-to-end test spawns.
pub fn grove_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_grove"))
}
