//! Application workspace boundary. Persistence and fencing belong to adapters.

use crate::{WorkspaceFileSystem, sha256_digest};
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use flaggo_analysis_domain::{
    AnalysisAuthority, AnalysisContractIdentity, AnalysisError,
    runs::{
        AdmissionReceipt, CommittedReport, Lifecycle, NextStep, RoundAttempt, RoundId, RoundReport,
        RunEnd, RunId, TargetedProposal, VersionObservation, WorkingObjective,
    },
};
use flaggo_contract::{AnalysisCandidateProvenance, ExecutableRule, digests::is_sha256_digest};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ApplicationClaim {
    pub scope: AnalysisAuthority,
    pub workspace_id: String,
    pub epoch: u64,
}

impl ApplicationClaim {
    /// Compare inside the adapter's protected read/modify/write operation.
    pub fn require_current(&self, current: Option<&Self>) -> Result<(), AnalysisError> {
        if current != Some(self) {
            return Err(AnalysisError::workspace(
                "stale application workspace claim",
            ));
        }
        Ok(())
    }

    pub fn require_run(&self, run: &RunId) -> Result<(), AnalysisError> {
        if self.scope != run.scope || self.workspace_id != run.workspace_id {
            return Err(AnalysisError::workspace(
                "run belongs to a different workspace",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OpenRun {
    pub round: RoundId,
    pub observation_started_at: Option<DateTime<Utc>>,
    pub ready_at: DateTime<Utc>,
    pub deadline: DateTime<Utc>,
    pub remaining_attempts: u32,
}

impl OpenRun {
    pub fn actual_wait(&self, resumed_at: DateTime<Utc>) -> Option<TimeDelta> {
        self.observation_started_at.map(|start| resumed_at - start)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FinishedRun {
    pub run: RunId,
    pub reason: RunEnd,
    pub at: DateTime<Utc>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RunSlot {
    Idle { last: Option<FinishedRun> },
    Open(OpenRun),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RoundTransition {
    WaitUntil(DateTime<Utc>),
    End(RunEnd),
}

/// Portable transition facts, not a storage format. Adapters fence each update
/// and verify the current attempt inside the same operation as publication.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RunProgress {
    pub slot: RunSlot,
    pub latest_report: Option<RoundAttempt>,
}

impl RunProgress {
    pub fn open(&mut self, claim: &ApplicationClaim, run: OpenRun) -> Result<(), AnalysisError> {
        claim.require_run(&run.round.run)?;
        let RunSlot::Idle { last } = &self.slot else {
            return Err(AnalysisError::workspace("run already open"));
        };
        if let Some(last) = last {
            claim.require_run(&last.run)?;
            if last.run == run.round.run {
                return Err(AnalysisError::workspace("cannot reopen a finished run"));
            }
        }
        if run.round.run.run_id.trim().is_empty()
            || run.round.number.get() != 1
            || run.observation_started_at.is_some()
        {
            return Err(AnalysisError::workspace(
                "expected the first round of a new run",
            ));
        }
        self.slot = RunSlot::Open(run);
        Ok(())
    }

    /// The adapter checks uniqueness and persists the reservation with this debit.
    pub fn reserve_attempt(&mut self, attempt: &RoundAttempt) -> Result<OpenRun, AnalysisError> {
        let RunSlot::Open(run) = &mut self.slot else {
            return Err(AnalysisError::workspace("no open run"));
        };
        if run.round != attempt.round || !valid_id(&attempt.attempt_id) {
            return Err(AnalysisError::workspace("invalid round attempt"));
        }
        run.remaining_attempts = run
            .remaining_attempts
            .checked_sub(1)
            .ok_or_else(|| AnalysisError::LimitExceeded("run attempts exhausted".into()))?;
        Ok(run.clone())
    }

    /// Append the returned record under its attempt atomically with this checkpoint.
    pub fn commit_round(
        &mut self,
        attempt: RoundAttempt,
        report: RoundReport,
        transition: RoundTransition,
        completed_at: DateTime<Utc>,
    ) -> Result<CommittedReport, AnalysisError> {
        let RunSlot::Open(run) = &mut self.slot else {
            return Err(AnalysisError::workspace("no open run"));
        };
        if run.round != attempt.round || completed_at < run.ready_at {
            return Err(AnalysisError::workspace("report outside current round"));
        }
        for version in &report.assessment.versions {
            version.validate_scope(&run.round.run.scope)?;
        }
        match (&report.next, &transition) {
            (NextStep::Observe { .. }, RoundTransition::WaitUntil(_))
            | (NextStep::Observe { .. }, RoundTransition::End(RunEnd::BudgetExhausted)) => {}
            (NextStep::Conclude, RoundTransition::End(RunEnd::BudgetExhausted))
                if completed_at >= run.deadline => {}
            (NextStep::Conclude, RoundTransition::End(RunEnd::Concluded))
                if completed_at < run.deadline => {}
            _ => return Err(AnalysisError::workspace("inconsistent report transition")),
        }
        match transition {
            RoundTransition::WaitUntil(at) => {
                if at <= completed_at || at >= run.deadline || run.remaining_attempts == 0 {
                    return Err(AnalysisError::workspace(
                        "round cannot resume within budget",
                    ));
                }
                run.round.number = run
                    .round
                    .number
                    .checked_add(1)
                    .ok_or_else(|| AnalysisError::workspace("round number overflow"))?;
                run.observation_started_at = Some(completed_at);
                run.ready_at = at;
            }
            RoundTransition::End(reason) => self.end(&attempt.round.run, reason, completed_at)?,
        }
        Ok(CommittedReport {
            previous: self.latest_report.replace(attempt.clone()),
            attempt,
            report,
        })
    }

    /// Interruption or exhaustion between reports leaves the prior handoff intact.
    pub fn end(
        &mut self,
        run: &RunId,
        reason: RunEnd,
        at: DateTime<Utc>,
    ) -> Result<(), AnalysisError> {
        if !matches!(&self.slot, RunSlot::Open(open) if &open.round.run == run) {
            return Err(AnalysisError::workspace("not the open run"));
        }
        self.slot = RunSlot::Idle {
            last: Some(FinishedRun {
                run: run.clone(),
                reason,
                at,
            }),
        };
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SavedQuery {
    pub queried_at: DateTime<Utc>,
    pub dataset_digest: String,
}

/// The host snapshots the inputs actually used, not a mutable workspace directory.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposalManifest {
    pub original: RoundAttempt,
    pub proposal_id: String,
    pub proposal: TargetedProposal,
    pub objective_revision: u64,
    pub versions: Vec<VersionObservation>,
    pub queries: Vec<SavedQuery>,
    pub artifact_digests: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SealedProposal {
    manifest: ProposalManifest,
    manifest_digest: String,
}

/// Management returns a target, not a proposal ID. Bind the response to its
/// request locally so another proposal for the same version cannot satisfy it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AdmissionRecord {
    pub manifest_digest: String,
    pub receipt: AdmissionReceipt,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdmissionRequest<'a> {
    pub contract_digest: &'a str,
    pub rules: &'a [ExecutableRule],
    pub provenance: AnalysisCandidateProvenance,
}

fn valid_id(id: &str) -> bool {
    !id.trim().is_empty() && id.chars().count() <= 256
}

impl SealedProposal {
    /// Digest the stored bytes, never an attempted reconstruction from newer files.
    pub fn from_manifest(bytes: &[u8]) -> Result<Self, AnalysisError> {
        let manifest: ProposalManifest = serde_json::from_slice(bytes)
            .map_err(|err| AnalysisError::workspace(err.to_string()))?;
        let run = &manifest.original.round.run;
        if !valid_id(&manifest.proposal_id)
            || !valid_id(&manifest.original.attempt_id)
            || !is_sha256_digest(&run.workspace_id)
            || !is_sha256_digest(&manifest.proposal.target.digest)
            || manifest.objective_revision == 0
            || manifest.proposal.rules.is_empty()
            || manifest
                .versions
                .iter()
                .any(|v| v.validate_scope(&run.scope).is_err())
            || manifest.artifacts().any(|digest| !is_sha256_digest(digest))
            || !manifest
                .versions
                .iter()
                .any(|v| v.serving.target == manifest.proposal.target)
        {
            return Err(AnalysisError::ProposalConflict(
                "invalid proposal or version binding".into(),
            ));
        }
        Ok(Self {
            manifest,
            manifest_digest: sha256_digest(bytes),
        })
    }

    pub fn target(&self) -> &AnalysisContractIdentity {
        &self.manifest.proposal.target
    }

    pub fn manifest(&self) -> &ProposalManifest {
        &self.manifest
    }

    pub fn digest(&self) -> &str {
        &self.manifest_digest
    }

    /// Recovery always uses the original attempt, never the new claim's identity.
    pub fn request(&self) -> AdmissionRequest<'_> {
        AdmissionRequest {
            contract_digest: &self.target().digest,
            rules: &self.manifest.proposal.rules,
            provenance: AnalysisCandidateProvenance {
                workspace_id: self.manifest.original.round.run.workspace_id.clone(),
                cycle_id: self.manifest.proposal_id.clone(),
                attempt_id: self.manifest.original.attempt_id.clone(),
                analysis_manifest_digest: self.manifest_digest.clone(),
            },
        }
    }

    pub fn restore(
        claim: &ApplicationClaim,
        bytes: &[u8],
        recorded_digest: &str,
    ) -> Result<Self, AnalysisError> {
        let sealed = Self::from_manifest(bytes)?;
        claim.require_run(&sealed.manifest.original.round.run)?;
        if sealed.manifest_digest != recorded_digest {
            return Err(AnalysisError::ProposalConflict(
                "sealed proposal binding mismatch".into(),
            ));
        }
        Ok(sealed)
    }

    pub fn bind_receipt(
        &self,
        receipt: AdmissionReceipt,
    ) -> Result<AdmissionRecord, AnalysisError> {
        let record = AdmissionRecord {
            manifest_digest: self.manifest_digest.clone(),
            receipt,
        };
        self.verify_record(&record)?;
        Ok(record)
    }

    pub fn verify_record(&self, record: &AdmissionRecord) -> Result<(), AnalysisError> {
        if record.manifest_digest != self.manifest_digest
            || record.receipt.contract_name != self.target().name
            || record.receipt.contract_digest != self.target().digest
            || !is_sha256_digest(&record.receipt.executable_digest)
            || (record.receipt.created && record.receipt.lifecycle_state != Lifecycle::Candidate)
        {
            return Err(AnalysisError::ProposalConflict(
                "admission binding mismatch".into(),
            ));
        }
        Ok(())
    }
}

impl ProposalManifest {
    pub fn artifacts(&self) -> impl Iterator<Item = &str> {
        self.artifact_digests.iter().map(String::as_str).chain(
            self.queries
                .iter()
                .map(|query| query.dataset_digest.as_str()),
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CellExecution {
    pub attempt: RoundAttempt,
    pub execution_id: String,
    pub source_digest: String,
}

#[derive(Debug, Eq, PartialEq)]
pub enum CellReservation {
    Granted,
    Uncertain,
    Completed { result_digest: String },
}

#[async_trait]
pub trait ApplicationWorkspaces: Send + Sync {
    /// A busy scope returns WorkspaceBusy, not a second writer.
    async fn claim(
        &self,
        scope: &AnalysisAuthority,
    ) -> Result<Arc<dyn ApplicationLease>, AnalysisError>;
}

#[async_trait]
pub trait ReportHistory: Send + Sync {
    /// Read one committed report in this workspace. None selects the latest;
    /// follow `previous` or supply an exact attempt. Reject foreign identities.
    async fn report(
        &self,
        attempt: Option<&RoundAttempt>,
    ) -> Result<Option<CommittedReport>, AnalysisError>;
}

/// All writes require this live claim. Release revokes derived capabilities too.
#[async_trait]
pub trait ApplicationLease: ReportHistory {
    fn claim(&self) -> &ApplicationClaim;
    async fn release(&self) -> Result<(), AnalysisError>;
    async fn progress(&self) -> Result<RunProgress, AnalysisError>;
    async fn open(&self, run: OpenRun) -> Result<(), AnalysisError>;
    /// Charge before invocation and return the remaining budget. A crash is not a refund.
    async fn reserve_attempt(&self, attempt: &RoundAttempt) -> Result<OpenRun, AnalysisError>;
    async fn record_failure(
        &self,
        attempt: &RoundAttempt,
        reason: &str,
    ) -> Result<(), AnalysisError>;
    async fn filesystem(
        &self,
        attempt: &RoundAttempt,
    ) -> Result<Arc<dyn WorkspaceFileSystem>, AnalysisError>;
    /// Store immutable workspace-local bytes and return their content digest.
    async fn put_artifact(
        &self,
        attempt: &RoundAttempt,
        bytes: &[u8],
    ) -> Result<String, AnalysisError>;
    async fn read_artifact(&self, digest: &str) -> Result<Vec<u8>, AnalysisError>;
    /// An existing pending execution is uncertain, never a second grant.
    async fn reserve_cell(&self, cell: &CellExecution) -> Result<CellReservation, AnalysisError>;
    /// Only the original reservation's epoch can publish an immutable result.
    async fn complete_cell(
        &self,
        cell: &CellExecution,
        result_digest: &str,
    ) -> Result<(), AnalysisError>;
    async fn objective(&self) -> Result<Option<WorkingObjective>, AnalysisError>;
    async fn record_revision(
        &self,
        attempt: &RoundAttempt,
        objective: &WorkingObjective,
    ) -> Result<(), AnalysisError>;
    /// Publish the assessment and its continuation or terminal outcome together.
    async fn commit_round(
        &self,
        attempt: &RoundAttempt,
        report: &RoundReport,
        transition: RoundTransition,
        completed_at: DateTime<Utc>,
    ) -> Result<(), AnalysisError>;
    async fn end_without_report(
        &self,
        run: &RunId,
        reason: RunEnd,
        at: DateTime<Utc>,
    ) -> Result<(), AnalysisError>;
    /// Seal the verified manifest and proposal before any external submission.
    async fn seal(&self, manifest: &ProposalManifest) -> Result<SealedProposal, AnalysisError>;
    /// Verified unresolved submissions across runs, independent of current activity.
    async fn pending(&self) -> Result<Vec<SealedProposal>, AnalysisError>;
    async fn admission(&self, proposal_id: &str) -> Result<Option<AdmissionRecord>, AnalysisError>;
    async fn record_receipt(
        &self,
        seal: &SealedProposal,
        record: &AdmissionRecord,
    ) -> Result<(), AnalysisError>;
    async fn record_rejection(
        &self,
        seal: &SealedProposal,
        reason: &str,
    ) -> Result<(), AnalysisError>;
}
