//! Application analysis values. A target is never an execution identity.

use crate::{AnalysisAuthority, AnalysisContractIdentity, AnalysisError};
use chrono::{DateTime, TimeDelta, Utc};
use flaggo_contract::ExecutableRule;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RunId {
    pub scope: AnalysisAuthority,
    pub workspace_id: String,
    pub run_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RoundId {
    pub run: RunId,
    pub number: NonZeroU32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RoundAttempt {
    pub round: RoundId,
    pub attempt_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ObjectiveOrigin {
    Declared(String),
    Inferred,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Measure {
    pub population: String,
    pub quantity: String,
    pub unit: String,
    pub denominator: Option<String>,
    pub window: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Interpretation {
    pub beneficiary: String,
    pub desired_outcome: String,
    pub direction: String,
    pub horizon: String,
    pub measures: Vec<Measure>,
    pub guardrails: Vec<Measure>,
    pub assumptions: Vec<String>,
    pub unknowns: Vec<String>,
    pub observation_refs: Vec<String>,
    pub rationale: String,
}

impl Interpretation {
    fn validate(&self, origin: &ObjectiveOrigin) -> Result<(), AnalysisError> {
        let blank = |s: &String| s.trim().is_empty();
        if [
            &self.beneficiary,
            &self.desired_outcome,
            &self.direction,
            &self.horizon,
            &self.rationale,
        ]
        .into_iter()
        .any(blank)
        {
            return Err(AnalysisError::Agent(
                "objective requires beneficiary, outcome, direction, horizon and rationale".into(),
            ));
        }
        if self.measures.is_empty()
            || self.measures.iter().chain(&self.guardrails).any(|m| {
                [&m.population, &m.quantity, &m.unit, &m.window]
                    .into_iter()
                    .any(blank)
                    || m.denominator.as_ref().is_some_and(blank)
            })
        {
            return Err(AnalysisError::Agent(
                "provide a measure; each measure and guardrail needs population, quantity, unit, window and a nonblank denominator if supplied".into(),
            ));
        }
        if *origin == ObjectiveOrigin::Inferred && !self.observation_refs.iter().any(|r| !blank(r))
        {
            return Err(AnalysisError::Agent(
                "an inferred objective requires supporting observations".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkingObjective {
    pub revision: u64,
    pub origin: ObjectiveOrigin,
    pub interpretation: Interpretation,
}

impl WorkingObjective {
    pub fn is_current_for(&self, declaration: Option<&str>) -> bool {
        let source = match &self.origin {
            ObjectiveOrigin::Declared(text) => Some(text.as_str()),
            ObjectiveOrigin::Inferred => None,
        };
        source == declaration && self.interpretation.validate(&self.origin).is_ok()
    }

    /// The host supplies the owner read, not the analyst. A failed read cannot clear it.
    pub fn revise(
        previous: Option<&Self>,
        declaration: Result<Option<String>, AnalysisError>,
        interpretation: Interpretation,
    ) -> Result<Self, AnalysisError> {
        let origin = match declaration? {
            Some(text) => ObjectiveOrigin::Declared(text),
            None => ObjectiveOrigin::Inferred,
        };
        interpretation.validate(&origin)?;
        let revision = previous
            .map_or(0, |objective| objective.revision)
            .checked_add(1)
            .ok_or_else(|| AnalysisError::InvalidState("objective revision overflow".into()))?;
        Ok(Self {
            revision,
            origin,
            interpretation,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ServingVersion {
    pub target: AnalysisContractIdentity,
    pub active_executable_digest: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PolicySnapshot {
    pub serving: ServingVersion,
    pub definition: serde_json::Value,
    pub rules: Vec<ExecutableRule>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VersionObservation {
    pub serving: ServingVersion,
    /// None means a successful activity read found no qualifying receipt.
    pub last_seen: Option<DateTime<Utc>>,
    pub observed_releases: Vec<String>,
    /// More release labels were visible than the bounded read returned.
    pub observed_releases_truncated: bool,
}

impl VersionObservation {
    pub fn validate_scope(&self, scope: &AnalysisAuthority) -> Result<(), AnalysisError> {
        self.serving.target.resource()?;
        if &self.serving.target.scope != scope
            || !flaggo_contract::digests::is_sha256_digest(&self.serving.target.digest)
            || !flaggo_contract::digests::is_sha256_digest(&self.serving.active_executable_digest)
        {
            return Err(AnalysisError::InvalidState(
                "invalid observed version".into(),
            ));
        }
        Ok(())
    }

    pub fn active_at(&self, now: DateTime<Utc>) -> bool {
        self.last_seen
            .is_some_and(|seen| seen <= now && now - seen < TimeDelta::hours(24))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TargetedProposal {
    pub target: AnalysisContractIdentity,
    pub rules: Vec<ExecutableRule>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Lifecycle {
    Candidate,
    Active,
    Inactive,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AdmissionReceipt {
    pub contract_name: String,
    pub contract_digest: String,
    pub executable_digest: String,
    pub lifecycle_state: Lifecycle,
    pub created_at: DateTime<Utc>,
    pub created: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Judgment {
    Retain,
    Investigate,
    InsufficientEvidence,
    ChangeWarranted,
}

/// Analyst conclusions, independent of host-recorded admissions and activation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Assessment {
    pub judgment: Judgment,
    pub versions: Vec<VersionObservation>,
    pub observation_refs: Vec<String>,
    pub measurements: Vec<String>,
    pub rationale: String,
    pub uncertainty: String,
    pub expected_effect: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum NextStep {
    Observe {
        delay: Option<TimeDelta>,
        expected_evidence: String,
    },
    Conclude,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RoundReport {
    pub assessment: Assessment,
    pub next: NextStep,
}

/// The host links reports in workspace commit order, including across runs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CommittedReport {
    pub attempt: RoundAttempt,
    pub previous: Option<RoundAttempt>,
    pub report: RoundReport,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RunEnd {
    Concluded,
    BudgetExhausted,
    Interrupted,
}
