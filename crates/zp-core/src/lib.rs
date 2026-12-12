//! Shared application core for ZP: paths, logging, settings, projects, checkpoints.
//!
//! Paths, logging, the persisted model catalog layers, the system prompt,
//! [`CodingSession`] (agent + tools + persisted session), projects, the persisted UI
//! state, and file change tracking (snapshots, diffs, restores, git). See `PLAN.md`.

pub mod app_state;
pub mod attachments;
pub mod changes;
pub mod checkpoint;
pub mod coding_session;
pub mod commit_message;
pub mod compaction;
pub mod context_updates;
pub mod credentials;
pub mod diff;
pub mod fs;
pub mod git;
pub mod logging;
pub mod model_catalog;
pub mod panes;
pub mod paths;
pub mod permissions;
pub mod plan;
pub mod project;
pub mod providers;
pub mod resources;
pub mod restore;
pub mod settings;
pub mod shadow_snapshot;
pub mod subagents;
pub mod system_prompt;
pub mod temp;
pub mod title;
pub mod update;

pub use coding_session::{
    CodingHooks, CodingSession, CodingSessionOptions, UsageTotals, session_model,
};

/// Human-readable application name.
pub const APP_NAME: &str = "ZP";

/// Application version, shared by every binary in the workspace.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
