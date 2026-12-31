//! Semantic authority for explicitly scoped resources.
//! Mutations commit their preconditions and complete outcomes atomically.
use async_trait::async_trait;
use flaggo_contract::{ContractResourceId, ResourceScope};
use flaggo_contract_store::{AcceptedContractVersion, ContractStoreError, ContractVersionPage};

use crate::*;

#[derive(Debug, thiserror::Error)]
pub enum AuthorityError {
    #[error(transparent)]
    Contract(#[from] ContractStoreError),
    #[error(transparent)]
    Executable(#[from] ExecutableStoreError),
}

pub type AuthorityResult<T> = Result<T, AuthorityError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateOperation {
    Submit,
    Activate,
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
pub enum CandidateAccessError {
    #[error("Candidate operation forbidden.")]
    Forbidden,
    #[error("Candidate resource not visible.")]
    Hidden,
    #[error("Candidate authorization unavailable.")]
    Unavailable,
}

/// A live check for the acting identity, not the submitter recorded in provenance.
/// Adapters check after acquiring the write fence, without charging request quota.
#[async_trait]
pub trait CandidateAuthorizer: Send + Sync {
    async fn authorize(
        &self,
        resource: &ContractResourceId,
        operation: CandidateOperation,
    ) -> Result<(), CandidateAccessError>;
}

pub struct ReadyPublication {
    pub accepted: AcceptedContractVersion,
    pub active: StoredExecutable,
    pub created: bool,
    pub bootstrap_activations: Vec<String>,
}

/// One implementation must own the complete authority transaction domain.
/// A successful publication exposes no accepted version without activation.
/// Candidate writes require an accepted scoped version, never the current pointer.
/// Admission identity is (application scope, workspace, cycle), across all targets.
/// Active reads must observe acknowledged activation or a later committed one.
#[async_trait]
pub trait ContractAuthority: Send + Sync {
    async fn publish_ready(
        &self,
        version: &AcceptedContractVersion,
        default: &StoredExecutable,
        authored: Option<&StoredExecutable>,
    ) -> AuthorityResult<ReadyPublication>;

    async fn admit_candidate(
        &self,
        actor: &dyn CandidateAuthorizer,
        executable: &StoredExecutable,
        admission: &AnalysisCandidateAdmission,
    ) -> AuthorityResult<AnalysisCandidateStoreResult>;

    async fn get_contract(
        &self,
        resource: &ContractResourceId,
        digest: &str,
    ) -> AuthorityResult<Option<AcceptedContractVersion>>;
    async fn get_current_contract(
        &self,
        resource: &ContractResourceId,
    ) -> AuthorityResult<Option<AcceptedContractVersion>>;
    /// Owner intent only. Absence is distinct from any failed read.
    async fn objective(&self, scope: &ResourceScope) -> AuthorityResult<Option<String>>;
    async fn replace_objective(
        &self,
        scope: &ResourceScope,
        declaration: Option<&str>,
    ) -> AuthorityResult<()>;
    /// All accepted versions ordered by (name, digest), with scope-bound continuation.
    async fn catalog(
        &self,
        scope: &ResourceScope,
        limit: i32,
        cursor: Option<&str>,
    ) -> AuthorityResult<ContractVersionPage>;
    async fn list_contract_versions(
        &self,
        resource: &ContractResourceId,
        limit: i32,
        cursor: Option<&str>,
    ) -> AuthorityResult<ContractVersionPage>;
    async fn get_executable(&self, digest: &str) -> AuthorityResult<Option<StoredExecutable>>;
    async fn get_active_executable(
        &self,
        digest: &str,
    ) -> AuthorityResult<Option<StoredExecutable>>;
    async fn list_executables(
        &self,
        digest: &str,
        limit: i32,
        cursor: Option<&str>,
        history: bool,
    ) -> AuthorityResult<ExecutablePage>;
    async fn activate_candidate(
        &self,
        actor: &dyn CandidateAuthorizer,
        command: &CandidateActivationCommand,
    ) -> AuthorityResult<CandidateActivationResult>;
    /// Page one newest pending admission per (resource, digest) in stable target order.
    async fn list_pending(
        &self,
        limit: i32,
        after: Option<&str>,
    ) -> AuthorityResult<AnalysisCandidateActivationPage>;
    async fn resolve(
        &self,
        actor: &dyn CandidateAuthorizer,
        command: &AnalysisCandidateResolutionCommand,
    ) -> AuthorityResult<AnalysisCandidateResolutionResult>;
    async fn readiness(&self) -> AuthorityResult<(bool, bool)>;
}
