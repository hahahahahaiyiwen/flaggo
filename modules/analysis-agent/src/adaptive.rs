//! Single-analyst interface. Session memory is optional; tools are attempt-scoped.

use async_trait::async_trait;
use chrono::TimeDelta;
use flaggo_analysis_domain::{
    AnalysisContractIdentity, AnalysisError,
    runs::{
        AdmissionReceipt, Interpretation, PolicySnapshot, RoundAttempt, RoundReport, RunId,
        TargetedProposal, VersionObservation, WorkingObjective,
    },
};
use flaggo_analysis_workspace::{WorkspaceFileSystem, runs::ReportHistory};
use serde_json::Value;
use std::sync::Arc;

pub struct Turn {
    pub attempt: RoundAttempt,
    pub versions: Vec<VersionObservation>,
    pub now: chrono::DateTime<chrono::Utc>,
    pub declaration: Option<String>,
    pub remaining: TimeDelta,
    pub remaining_attempts: u32,
    /// From `OpenRun::actual_wait` at resumption, not the scheduled delay.
    pub actual_wait: Option<TimeDelta>,
    pub minimum_delay: TimeDelta,
    pub default_delay: TimeDelta,
    pub maximum_delay: TimeDelta,
}

#[async_trait]
pub trait Analyst: Send + Sync {
    async fn start_session(&self, run: &RunId) -> Result<Box<dyn AnalystSession>, AnalysisError>;
}

#[async_trait]
pub trait AnalystSession: Send {
    /// Invoke sequentially. Rebind capabilities under the current claim on every turn.
    async fn analyze(
        &mut self,
        turn: Turn,
        files: Arc<dyn WorkspaceFileSystem>,
        tools: Arc<dyn AnalystTools>,
    ) -> Result<RoundReport, AnalysisError>;
}

#[async_trait]
pub trait ScopedSql: Send + Sync {
    /// Scoped, bounded result for native analysts and the Python sql() binding.
    async fn query(&self, sql: &str) -> Result<Value, AnalysisError>;
}

#[async_trait]
pub trait AnalystTools: ReportHistory + ScopedSql {
    /// Latest interpretation only if valid and its origin matches this turn's declaration.
    async fn objective(&self) -> Result<Option<WorkingObjective>, AnalysisError>;
    async fn revise_objective(
        &self,
        interpretation: Interpretation,
    ) -> Result<WorkingObjective, AnalysisError>;
    async fn list_decisions(&self) -> Result<Vec<VersionObservation>, AnalysisError>;
    /// Fetch the exact definition, serving identity and ordered executable rules.
    async fn get_policy(
        &self,
        target: &AnalysisContractIdentity,
    ) -> Result<PolicySnapshot, AnalysisError>;
    /// Authorized telemetry sources, query capabilities and bounds, including truncation.
    async fn describe(&self) -> Result<Value, AnalysisError>;
    /// A cell in this turn's interpreter. Live sql() calls use the host's scoped reader.
    async fn run_python(&self, execution_id: &str, code: &str) -> Result<Value, AnalysisError>;
    /// Requires a current objective and a get_policy read of this target in this attempt.
    async fn propose_executable(
        &self,
        proposal: TargetedProposal,
    ) -> Result<AdmissionReceipt, AnalysisError>;
}
