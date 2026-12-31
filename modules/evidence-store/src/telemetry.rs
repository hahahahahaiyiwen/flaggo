//! Application telemetry worker contracts.

use crate::{
    AuthorityScope, EvidenceMaterializationCommit, EvidenceQueryCapabilities, EvidenceQueryLimits,
    EvidenceQueryRequest, EvidenceQueryResult, EvidenceSourceSelector, EvidenceStoreCommitResult,
    EvidenceStoreError, ProjectionClaim,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Serialize;

pub const RESULT_FORMAT: &str = "flaggo.telemetry.query-result/v1";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExactTarget {
    pub contract_name: String,
    pub contract_digest: String,
}

/// Host-owned grants, never supplied by analyst filters.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum SourceGrant {
    Backend(EvidenceSourceSelector),
    Legacy(EvidenceSourceSelector),
    Browser {
        source: EvidenceSourceSelector,
        target: ExactTarget,
    },
}

impl SourceGrant {
    pub fn source(&self) -> &EvidenceSourceSelector {
        match self {
            Self::Backend(source) | Self::Legacy(source) | Self::Browser { source, .. } => source,
        }
    }
}

/// Filters only. The host binds read permissions independently of these values.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TelemetryQueryScope {
    pub authority: AuthorityScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<EvidenceSourceSelector>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<ExactTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
}

#[derive(Debug)]
pub struct Discovery {
    pub sources: Vec<EvidenceSourceSelector>,
    pub truncated: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("telemetry read denied")]
    Denied,
    #[error(transparent)]
    Store(#[from] EvidenceStoreError),
}

/// A trusted host binds the reader to application and source grants. Enforce them
/// (including exact restricted producer bindings) before discovery, SQL or aggregation.
#[async_trait]
pub trait TelemetryAnalysisStore: Send + Sync {
    fn query_capabilities(&self) -> EvidenceQueryCapabilities;

    async fn discover(
        &self,
        scope: &TelemetryQueryScope,
        limits: EvidenceQueryLimits,
    ) -> Result<Discovery, ReadError>;

    async fn query(
        &self,
        scope: &TelemetryQueryScope,
        request: EvidenceQueryRequest,
    ) -> Result<EvidenceQueryResult, ReadError>;

    /// For an accepted target, return the maximum of min(SDK time, first inbox time)
    /// over visible, valid, distinct receipts. Never return a partial aggregate.
    async fn last_seen_unix_nano(
        &self,
        authority: &AuthorityScope,
        target: &ExactTarget,
        limits: EvidenceQueryLimits,
    ) -> Result<Option<u64>, ReadError>;
}

#[async_trait]
pub trait TelemetryProjectionStore: Send + Sync {
    async fn projection_claim(&self) -> Result<Option<ProjectionClaim>, EvidenceStoreError>;
    async fn replace_projection_claim(
        &self,
        expected: Option<ProjectionClaim>,
    ) -> Result<ProjectionClaim, EvidenceStoreError>;
    async fn forward_checkpoint(&self) -> Result<Option<u64>, EvidenceStoreError>;

    /// Preserve the first inbox time on insert only, in the checkpoint transaction.
    async fn commit(
        &self,
        claim: ProjectionClaim,
        expected_checkpoint: Option<u64>,
        inbox_received_at: DateTime<Utc>,
        commit: EvidenceMaterializationCommit,
    ) -> Result<EvidenceStoreCommitResult, EvidenceStoreError>;
}
