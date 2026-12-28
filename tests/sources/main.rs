//! Builds projects whose dependencies come from patches, mirrors and private registries.
//!
//! Every test has its own `INGOT_HOME` and `CARGO_HOME`, and only talks to servers it started itself.

mod common;
#[cfg(unix)]
mod credentials;
mod git_index;
mod patch;
mod replace;
