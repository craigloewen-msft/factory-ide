//! # factory-core
//!
//! The factory's domain model. This crate is deliberately free of I/O and
//! of any dependency on Leptos, Axum or the filesystem, because it compiles to
//! **both** the native server and the `wasm32` browser bundle. Every type the UI
//! renders and the server produces is defined exactly once, right here.
//!
//! Types are named for what they are, not for what the UI calls them: a work
//! order on screen is a [`work::WorkItem`] driving a [`Plan`] here, and a
//! project is a [`City`] inside the opened folder, a [`Kingdom`]. The full
//! translation is the naming table in `AGENTS.md` at the repository root.

pub mod actions;
pub mod charter;
pub mod dependency;
pub mod discussion;
pub mod feedback;
pub mod flow;
pub mod gate;
pub mod guards;
pub mod ids;
pub mod insights;
pub mod intake;
pub mod lease;
pub mod line_change;
pub mod metrics;
pub mod mockdata;
pub mod model;
pub mod model_server;
pub mod naming;
pub mod permissions;
pub mod pipeline;
pub mod plant;
pub mod proposal;
pub mod pull_request;
pub mod queue;
pub mod range;
pub mod review;
pub mod risk;
pub mod sample;
pub mod self_update;
pub mod services;
pub mod stop;
pub mod sync;
pub mod work;

pub use dependency::{Dependency, DependencyEnd};
pub use discussion::{
    discussion_brief, Discussion, DiscussionDelta, ReviewThread, SubmittedReview, ThreadComment,
};
pub use feedback::{CommentPlan, Feedback, FeedbackAction, OpenComment};
pub use gate::ReviewReason;
pub use ids::*;
pub use intake::{
    Decision, External, ExternalKind, IntakeOverview, InvestigatedStop, Request, RequestId,
    RequestState, ReviewedMark, SourceCard, SourceKind, SourceSpec, SourcesFile, TriageReport,
    Trust, UncoveredProject,
};
pub use lease::{Grant, Held, LeaseBook, LeaseMode, Leased};
pub use model::*;
pub use permissions::*;
pub use pipeline::{
    Budget, Executor, GatePolicy, LineError, LineOrigin, Pipeline, Stage, StageKind, TestCoverage,
};
pub use plant::{LineIsolation, Machine, PlantStatus, ProjectIsolation, RunIsolation};
pub use pull_request::{
    comments_to_file, PullRequest, PullRequestList, PullRequestRef, PullRequestReview,
    Recommendation, ReviewComment, ReviewDecision, ReviewEvent,
};
pub use review::*;
pub use self_update::{RunningVersion, ServerBuild, UpdatePhase, UpdateStatus};
pub use services::{
    ManifestError, ManifestTrouble, ResourceInventory, ResourceKind, ServiceManifest, ServiceScope,
    ServiceSpec, ServiceState, SharedResource,
};
pub use stop::{Remedy, RemedyKind, RemedyOption, StopKind};
pub use work::*;
