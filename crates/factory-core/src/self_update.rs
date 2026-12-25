//! Where the server is in replacing itself with a newer build of its own
//! source. The server works it out; the shell and the plant page draw it.

use serde::{Deserialize, Serialize};

/// The step an update is at.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdatePhase {
    /// The running build is the latest, as far as the server knows.
    #[default]
    Idle,
    /// Compiling and trying out `commit`.
    Building { commit: String },
    /// Built. New stages are held while `running` pieces of work finish; the
    /// restart happens anyway after `minutes_left`.
    Waiting {
        commit: String,
        running: usize,
        minutes_left: u64,
    },
    /// About to be replaced.
    Restarting { commit: String },
    /// `commit` did not build or did not start. The old build keeps running.
    Failed { commit: String, why: String },
}

impl UpdatePhase {
    /// Whether new work is held back because a restart is coming.
    pub fn holds_work(&self) -> bool {
        matches!(self, Self::Waiting { .. } | Self::Restarting { .. })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatus {
    /// Whether this server can update itself: it was started from a git
    /// checkout of its own source, and nothing else is rebuilding it.
    pub supported: bool,
    /// The user's switch.
    pub on: bool,
    pub phase: UpdatePhase,
    /// `None` when the server does not know which commit it runs.
    pub version: Option<RunningVersion>,
}

/// Which build of the factory is running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningVersion {
    /// How many work items have landed in it.
    pub landed: usize,
    pub commit: String,
}

/// Sent first on the factory-wide socket: which build is answering. A tab that
/// reconnects to a different one is running an old bundle and must reload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerBuild {
    pub build: String,
}
