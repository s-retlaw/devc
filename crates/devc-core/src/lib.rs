//! Core logic for devc container lifecycle management
//!
//! This crate provides:
//! - Container lifecycle management (build, start, stop, remove)
//! - State tracking for managed containers
//! - Dotfiles injection
//! - Command execution with proper PTY handling
//! - SSH setup for proper terminal resize support
//! - Enhanced builds with devc requirements (dropbear) injected

pub mod agents;
pub mod browser_forward;
mod build;
mod container;
pub mod credentials;
mod dotfiles;
mod error;
pub mod features;
mod manager;
pub mod ports;
pub mod shell;
mod ssh;
mod state;
pub mod tunnel;

pub use build::*;
pub use container::*;
pub use dotfiles::*;
pub use error::*;
pub use manager::*;
pub use ssh::*;
pub use state::*;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
