#![cfg_attr(feature = "lifecycle", doc = include_str!("../README.md"))]

pub mod adapter;
#[cfg(feature = "adapters")]
pub mod adapters;
pub mod error;
pub mod git;
pub mod guards;
pub mod lock;
pub mod manager;
#[cfg(feature = "copy")]
pub mod platform;
pub mod ports;
#[cfg(unix)]
pub mod restricted;
pub mod state;
pub mod timestamp;
pub mod types;
pub mod util;

// Re-export all public types at the crate root
pub use adapter::{EcosystemAdapter, SetupContext, SetupEnvironment};
#[cfg(feature = "adapters")]
pub use adapters::{DefaultAdapter, ShellCommandAdapter};
pub use error::WorktreeError;
pub use manager::Manager;
pub use types::{
    AttachOptions, Config, CopyOutcome, CreateOptions, DeleteOptions, GcOptions, GcReport,
    GitCapabilities, GitCryptStatus, GitVersion, PortLease, ReflinkMode, WorktreeHandle,
    WorktreeState,
};
