//! streamtop library (CLI binary + integration tests).

#![forbid(unsafe_code)]
// The only lints still allowed crate-wide are documentation policy, not
// correctness. The public API exists for the streamtop binary and its tests,
// so a `#[must_use]` on every getter and an `# Errors` section on every
// color_eyre::Result function would add noise without catching mistakes;
// an unused `Result` already warns. Casts, long functions and the like are
// allowed only where they occur, with the reason next to the allow.
#![allow(clippy::must_use_candidate)]
#![allow(clippy::missing_errors_doc)]

pub mod engine;
pub mod models;
pub mod ui;
