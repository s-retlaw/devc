//! Configuration parsing for devc
//!
//! This crate handles parsing of:
//! - Global configuration (`~/.config/devc/config.toml`)
//! - devcontainer.json files (VSCode compatible)

mod devcontainer;
mod error;
pub mod fs_lock;
mod global;
mod substitute;

pub use devcontainer::*;
pub use error::*;
pub use fs_lock::{atomic_write, lock_path_for, with_path_lock};
pub use global::*;
pub use substitute::*;
