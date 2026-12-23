//! TuxUtil library: the Rust port of the Python package, module by module
//! (docs/rust-port-plan.md). The CLI contract is preserved verbatim.

pub mod apps;
pub mod cli;
pub mod flash;
#[cfg(feature = "gui")]
pub mod gui;
pub mod isodl;
pub mod linuxiso;
pub mod runner;
pub mod selfupdate;
pub mod system;
pub mod tweaks;
pub mod winiso;

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod test_common;
