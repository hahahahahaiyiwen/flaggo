//! Portable scheduling decisions and application service ports.

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use flaggo_analysis_domain::{
    AnalysisAuthority, AnalysisContractIdentity, AnalysisError,
    runs::{
        AdmissionReceipt, NextStep, PolicySnapshot, RunEnd, ServingVersion, VersionObservation,
    },
};
use flaggo_analysis_workspace::runs::{
    AdmissionRecord, OpenRun, RoundTransition, RunSlot, SealedProposal,
};
use flaggo_evidence_store::{
    AuthorityScope, EvidenceQueryLimits,
    telemetry::{ExactTarget, TelemetryAnalysisStore},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RunPlan {
    Start,
    Resume,
    WaitUntil(DateTime<Utc>),
    End(RunEnd),
}

#[derive(Clone)]
pub struct Schedule {
    pub cadence: TimeDelta,
    pub minimum_delay: TimeDelta,
    pub default_delay: TimeDelta,
    pub maximum_delay: TimeDelta,
}

impl Schedule {
    pub fn validate(&self) -> Result<(), AnalysisError> {
        if self.cadence <= TimeDelta::zero()
            || self.minimum_delay <= TimeDelta::zero()
            || self.minimum_delay > self.default_delay
            || self.default_delay > self.maximum_delay
        {
            return Err(AnalysisError::InvalidState(
                "invalid application schedule".into(),
            ));
        }
        Ok(())
    }

    /// Reconcile durable submissions before scheduling new analyst work.
    pub fn plan(&self, slot: &RunSlot, now: DateTime<Utc>) -> Result<RunPlan, AnalysisError> {
        self.validate()?;
        let (due, ready) = match slot {
            RunSlot::Idle { last: None } => return Ok(RunPlan::Start),
            RunSlot::Idle { last: Some(last) } => (
                last.at
                    .checked_add_signed(self.cadence)
                    .ok_or_else(|| AnalysisError::InvalidState("cadence overflow".into()))?,
                RunPlan::Start,
            ),
            RunSlot::Open(run) => {
                if now >= run.deadline
                    || run.ready_at >= run.deadline
                    || run.remaining_attempts == 0
                {
                    return Ok(RunPlan::End(RunEnd::BudgetExhausted));
                }
                (run.ready_at, RunPlan::Resume)
            }
        };
        Ok(if now < due {
            RunPlan::WaitUntil(due)
        } else {
            ready
        })
    }

    /// Waiting consumes the run's wall-clock budget, not another attempt.
    pub fn after_round(
        &self,
        run: &OpenRun,
        step: &NextStep,
        completed_at: DateTime<Utc>,
    ) -> Result<RoundTransition, AnalysisError> {
        self.validate()?;
        if completed_at >= run.deadline {
            return Ok(RoundTransition::End(RunEnd::BudgetExhausted));
        }
        let NextStep::Observe {
            delay,
            expected_evidence,
        } = step
        else {
            return Ok(RoundTransition::End(RunEnd::Concluded));
        };
        let wait = delay.unwrap_or(self.default_delay);
        if !(self.minimum_delay..=self.maximum_delay).contains(&wait)
            || expected_evidence.trim().is_empty()
        {
            return Err(AnalysisError::InvalidState(
                "invalid observation request".into(),
            ));
        }
        if run.remaining_attempts == 0 || wait >= run.deadline - completed_at {
            return Ok(RoundTransition::End(RunEnd::BudgetExhausted));
        }
        Ok(RoundTransition::WaitUntil(completed_at + wait))
    }
}

#[async_trait]
pub trait ApplicationDiscovery: Send + Sync {
    /// Host-authorized scopes, independent of an objective or observed traffic.
    async fn applications(&self) -> Result<Vec<AnalysisAuthority>, AnalysisError>;
}

#[async_trait]
pub trait ApplicationCatalog: Send + Sync {
    async fn declaration(&self, scope: &AnalysisAuthority)
    -> Result<Option<String>, AnalysisError>;
    /// All accessible accepted versions, across catalog pages, not current by name.
    async fn versions(
        &self,
        scope: &AnalysisAuthority,
    ) -> Result<Vec<ServingVersion>, AnalysisError>;
    async fn policy(
        &self,
        target: &AnalysisContractIdentity,
    ) -> Result<PolicySnapshot, AnalysisError>;
}

#[derive(Debug)]
pub enum AdmissionFailure {
    /// Stop until authorized. Denial cannot disprove a prior uncertain admission.
    Denied,
    /// Definitive refusal of this proposal; record it and stop.
    Rejected(String),
    Uncertain(String),
    Conflict(AnalysisError),
}

#[async_trait]
pub trait CandidateAdmission: Send + Sync {
    async fn submit(&self, sealed: &SealedProposal) -> Result<AdmissionReceipt, AdmissionFailure>;
}

/// For a verified seal under a live lease. Do not consult current traffic or
/// the latest version. Only a matching durable record can skip submission.
pub async fn reconcile(
    admission: &dyn CandidateAdmission,
    sealed: &SealedProposal,
    recorded: Option<AdmissionRecord>,
) -> Result<AdmissionRecord, AdmissionFailure> {
    if let Some(record) = recorded {
        sealed
            .verify_record(&record)
            .map_err(AdmissionFailure::Conflict)?;
        return Ok(record);
    }
    let receipt = admission.submit(sealed).await?;
    sealed
        .bind_receipt(receipt)
        .map_err(AdmissionFailure::Conflict)
}

/// Read activity for an accepted catalog entry, never by release or current name.
pub async fn last_seen(
    store: &dyn TelemetryAnalysisStore,
    target: &AnalysisContractIdentity,
    limits: EvidenceQueryLimits,
) -> Result<Option<DateTime<Utc>>, AnalysisError> {
    let scope = AuthorityScope::new(
        target.scope.tenant.clone(),
        target.scope.application.clone(),
        target.scope.environment.clone(),
    )
    .map_err(|err| AnalysisError::Evidence(err.to_string()))?;
    let exact = ExactTarget {
        contract_name: target.name.clone(),
        contract_digest: target.digest.clone(),
    };
    let nanos = store
        .last_seen_unix_nano(&scope, &exact, limits)
        .await
        .map_err(|err| AnalysisError::Evidence(err.to_string()))?;
    nanos
        .map(|ns| {
            TimeDelta::from_std(std::time::Duration::from_nanos(ns))
                .ok()
                .and_then(|elapsed| DateTime::UNIX_EPOCH.checked_add_signed(elapsed))
                .ok_or_else(|| AnalysisError::Evidence("invalid telemetry timestamp".into()))
        })
        .transpose()
}

/// Only for a new proposal. A failed catalog/activity refresh propagates to the caller.
pub fn can_target(
    scope: &AnalysisAuthority,
    target: &AnalysisContractIdentity,
    refreshed: Result<&[VersionObservation], AnalysisError>,
    now: DateTime<Utc>,
) -> Result<bool, AnalysisError> {
    let versions = refreshed?;
    Ok(&target.scope == scope
        && versions
            .iter()
            .any(|v| v.serving.target == *target && v.active_at(now)))
}
