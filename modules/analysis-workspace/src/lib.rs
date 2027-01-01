//! Durable analysis-workspace contracts and the local filesystem provider.
//!
//! This crate owns claims, run and round persistence, recovery, sealing, and virtual
//! filesystem policy. It does not discover contracts, query evidence, run
//! agents, or submit Candidates.

mod identity;
#[cfg(feature = "local")]
mod local;
pub mod policy;
mod provider;
pub mod runs;

pub use identity::{application_workspace_id, sha256_digest, workspace_id};
#[cfg(feature = "local")]
pub use local::LocalWorkspaceProvider;
pub use provider::{
    CyclePreparation, EXECUTION_CAPABILITY, ExecutionReceipt, ExecutionRequest,
    ExecutionReservation, ExecutionState, HandoffPublication, PrepareCycleResult,
    WORKSPACE_CAPABILITY, WorkspaceArtifact, WorkspaceClaim, WorkspaceEntry, WorkspaceEntryKind,
    WorkspaceFileInfo, WorkspaceFileSystem, WorkspaceLease, WorkspaceProvider,
};
