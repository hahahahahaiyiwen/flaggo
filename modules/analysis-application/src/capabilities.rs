use async_trait::async_trait;
use flaggo_analysis_agent::adaptive::{AnalystTools, Turn};
use flaggo_analysis_domain::{
    AnalysisAuthority, AnalysisContractIdentity, AnalysisError,
    runs::{
        AdmissionReceipt, Assessment, CommittedReport, Interpretation, Judgment, ObjectiveOrigin,
        PolicySnapshot, RoundAttempt, TargetedProposal, VersionObservation, WorkingObjective,
    },
};
use flaggo_analysis_execution::{Interpreter, PythonRuntime};
use flaggo_analysis_workspace::runs::{
    ApplicationLease, CellExecution, CellReservation, ProposalManifest, ReportHistory, SavedQuery,
    SealedProposal,
};
use flaggo_evidence_store::{
    AuthorityScope, EVIDENCE_VALUE_FORMAT, EvidenceQueryLimits, EvidenceQueryRequest,
    EvidenceValue,
    telemetry::{ExactTarget, RESULT_FORMAT, TelemetryAnalysisStore, TelemetryQueryScope},
};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::{
    Clock,
    observability::INSTRUMENTATION_SCOPE,
    runs::{
        AdmissionFailure, ApplicationCatalog, CandidateAdmission, can_target, last_seen, reconcile,
    },
};

#[derive(Clone)]
pub struct Capabilities {
    pub catalog: Arc<dyn ApplicationCatalog>,
    pub admission: Arc<dyn CandidateAdmission>,
    pub evidence: Arc<dyn TelemetryAnalysisStore>,
    pub limits: EvidenceQueryLimits,
    pub clock: Arc<dyn Clock>,
    pub python: Arc<dyn PythonRuntime>,
}

fn evidence_error(error: impl std::fmt::Display) -> AnalysisError {
    AnalysisError::Evidence(error.to_string())
}

fn query_scope(scope: &AnalysisAuthority) -> Result<TelemetryQueryScope, AnalysisError> {
    Ok(TelemetryQueryScope {
        authority: AuthorityScope::new(
            scope.tenant.clone(),
            scope.application.clone(),
            scope.environment.clone(),
        )
        .map_err(evidence_error)?,
        source: None,
        target: None,
        release: None,
    })
}

impl Capabilities {
    pub(crate) async fn observations(
        &self,
        scope: &AnalysisAuthority,
    ) -> Result<Vec<VersionObservation>, AnalysisError> {
        let mut observations = Vec::new();
        for serving in self.catalog.versions(scope).await? {
            let mut observation = VersionObservation {
                serving,
                last_seen: None,
                observed_releases: vec![],
                observed_releases_truncated: false,
            };
            observation.validate_scope(scope)?;
            let target = &observation.serving.target;
            observation.last_seen = last_seen(self.evidence.as_ref(), target, self.limits).await?;
            if observation.last_seen.is_some() {
                let mut filter = query_scope(scope)?;
                filter.target = Some(ExactTarget {
                    contract_name: target.name.clone(),
                    contract_digest: target.digest.clone(),
                });
                let releases = self.query(&filter, "SELECT DISTINCT service_version FROM observations WHERE protocol_kind = 'decision.received' AND service_version IS NOT NULL ORDER BY service_version").await?;
                observation.observed_releases_truncated = releases.truncated;
                for row in releases.rows {
                    if let Some(EvidenceValue::Text { value }) = row.get("service_version") {
                        observation.observed_releases.push(value.clone());
                    }
                }
            }
            observations.push(observation);
        }
        Ok(observations)
    }

    async fn query(
        &self,
        scope: &TelemetryQueryScope,
        sql: &str,
    ) -> Result<flaggo_evidence_store::EvidenceQueryResult, AnalysisError> {
        let caps = self.evidence.query_capabilities();
        if caps.result_format != RESULT_FORMAT || caps.value_format != EVIDENCE_VALUE_FORMAT {
            return Err(evidence_error("unsupported query result format"));
        }
        let result = self
            .evidence
            .query(
                scope,
                EvidenceQueryRequest {
                    profile: caps.profile.into(),
                    limits: self.limits,
                    sql: sql.into(),
                },
            )
            .await
            .map_err(evidence_error)?;
        if result.profile != caps.profile {
            return Err(evidence_error("query profile mismatch"));
        }
        Ok(result)
    }

    pub(crate) fn tools(&self, lease: Arc<dyn ApplicationLease>, turn: &Turn) -> Arc<Tools> {
        Arc::new(Tools {
            caps: self.clone(),
            lease,
            attempt: turn.attempt.clone(),
            declaration: turn.declaration.clone(),
            inputs: Mutex::new(Inputs::default()),
            python: Mutex::new(self.python.interpreter()),
            submission: Mutex::new(()),
        })
    }

    pub(crate) async fn recover(&self, lease: &dyn ApplicationLease) -> Result<(), AnalysisError> {
        for seal in lease.pending().await? {
            self.submit(lease, &seal, true).await?;
        }
        Ok(())
    }

    async fn submit(
        &self,
        lease: &dyn ApplicationLease,
        seal: &SealedProposal,
        recovery: bool,
    ) -> Result<Option<AdmissionReceipt>, AnalysisError> {
        lease
            .claim()
            .require_run(&seal.manifest().original.round.run)?;
        let id = &seal.manifest().proposal_id;
        let recorded = lease.admission(id).await?;
        let result = reconcile(self.admission.as_ref(), seal, recorded).await;
        let outcome = match &result {
            Ok(_) => "admitted",
            Err(AdmissionFailure::Denied) => "denied",
            Err(AdmissionFailure::Rejected(_)) => "rejected",
            Err(AdmissionFailure::Uncertain(_)) => "uncertain",
            Err(AdmissionFailure::Conflict(_)) => "conflict",
        };
        let original = &seal.manifest().original;
        tracing::info!(target: INSTRUMENTATION_SCOPE, {"event.name" = "flaggo.analysis.admission",
            flaggo.tenant = %original.round.run.scope.tenant,
            flaggo.application = %original.round.run.scope.application,
            flaggo.environment = %original.round.run.scope.environment,
            flaggo.analysis.run.id = %original.round.run.run_id,
            flaggo.analysis.attempt.id = %original.attempt_id,
            flaggo.contract.name = %seal.target().name, flaggo.contract.digest = %seal.target().digest,
            flaggo.analysis.proposal.id = %id, flaggo.analysis.recovery = recovery,
            flaggo.operation.outcome = outcome}, "Candidate admission");
        match result {
            Ok(record) => {
                lease.record_receipt(seal, &record).await?;
                Ok(Some(record.receipt))
            }
            // A conflict proves neither admission nor rejection. Keep only this target pending.
            Err(AdmissionFailure::Conflict(_)) if recovery => Ok(None),
            Err(AdmissionFailure::Conflict(error)) => Err(error),
            Err(failure) => {
                if let AdmissionFailure::Rejected(reason) = &failure {
                    lease.record_rejection(seal, reason).await?;
                }
                if recovery {
                    return Ok(None);
                }
                Err(AnalysisError::Candidate(match failure {
                    AdmissionFailure::Rejected(reason) => reason,
                    _ => format!("submission {outcome}; original seal pending"),
                }))
            }
        }
    }
}

#[derive(Default)]
struct Inputs {
    refreshed_versions: Option<Vec<VersionObservation>>,
    inspected: Vec<AnalysisContractIdentity>,
    queries: Vec<SavedQuery>,
    artifacts: Vec<String>,
}

pub(crate) struct Tools {
    caps: Capabilities,
    lease: Arc<dyn ApplicationLease>,
    attempt: RoundAttempt,
    declaration: Option<String>,
    inputs: Mutex<Inputs>,
    python: Mutex<Box<dyn Interpreter>>,
    submission: Mutex<()>,
}

impl Tools {
    pub(crate) async fn validate_assessment(
        &self,
        assessment: &Assessment,
    ) -> Result<(), AnalysisError> {
        if assessment.rationale.trim().is_empty() || assessment.uncertainty.trim().is_empty() {
            return Err(AnalysisError::Agent(
                "state the reasoning and remaining uncertainty".into(),
            ));
        }
        if self.declaration.is_none() && assessment.judgment == Judgment::InsufficientEvidence {
            return Ok(());
        }
        if self.objective().await?.is_none() {
            return Err(AnalysisError::Agent(
                "interpret the current objective before concluding".into(),
            ));
        }
        if assessment.judgment == Judgment::ChangeWarranted
            && (assessment
                .observation_refs
                .iter()
                .all(|r| r.trim().is_empty())
                || assessment.expected_effect.trim().is_empty())
        {
            return Err(AnalysisError::Agent(
                "a change needs supporting observations and a prediction".into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn take_refreshed_versions(&self) -> Option<Vec<VersionObservation>> {
        self.inputs.lock().await.refreshed_versions.take()
    }

    fn scope(&self) -> &AnalysisAuthority {
        &self.attempt.round.run.scope
    }

    async fn check(&self) -> Result<(), AnalysisError> {
        self.lease.filesystem(&self.attempt).await.map(drop)
    }
}

#[async_trait]
impl ReportHistory for Tools {
    async fn report(
        &self,
        key: Option<&RoundAttempt>,
    ) -> Result<Option<CommittedReport>, AnalysisError> {
        self.check().await?;
        self.lease.report(key).await
    }
}

#[async_trait]
impl AnalystTools for Tools {
    async fn objective(&self) -> Result<Option<WorkingObjective>, AnalysisError> {
        self.check().await?;
        Ok(self
            .lease
            .objective()
            .await?
            .filter(|objective| match &objective.origin {
                ObjectiveOrigin::Declared(text) => self.declaration.as_ref() == Some(text),
                ObjectiveOrigin::Inferred => self.declaration.is_none(),
            }))
    }

    async fn revise_objective(
        &self,
        interpretation: Interpretation,
    ) -> Result<WorkingObjective, AnalysisError> {
        self.check().await?;
        // A superseded interpretation still owns its revision number.
        let objective = WorkingObjective::revise(
            self.lease.objective().await?.as_ref(),
            Ok(self.declaration.clone()),
            interpretation,
        )?;
        self.lease
            .record_revision(&self.attempt, &objective)
            .await?;
        Ok(objective)
    }

    async fn list_decisions(&self) -> Result<Vec<VersionObservation>, AnalysisError> {
        self.check().await?;
        let versions = self.caps.observations(self.scope()).await?;
        self.inputs.lock().await.refreshed_versions = Some(versions.clone());
        Ok(versions)
    }

    async fn get_policy(
        &self,
        target: &AnalysisContractIdentity,
    ) -> Result<PolicySnapshot, AnalysisError> {
        self.check().await?;
        if &target.scope != self.scope() {
            return Err(AnalysisError::Contract("foreign target".into()));
        }
        let snapshot = self.caps.catalog.policy(target).await?;
        if snapshot.serving.target != *target {
            return Err(AnalysisError::Contract("policy target mismatch".into()));
        }
        self.inputs.lock().await.inspected.push(target.clone());
        Ok(snapshot)
    }

    async fn describe(&self) -> Result<Value, AnalysisError> {
        self.check().await?;
        let filter = query_scope(self.scope())?;
        let limits = self.caps.limits;
        let discovery = self
            .caps
            .evidence
            .discover(&filter, limits)
            .await
            .map_err(evidence_error)?;
        Ok(
            json!({"authority":filter.authority, "sources":discovery.sources, "sourcesTruncated":discovery.truncated,
            "queryCapabilities":self.caps.evidence.query_capabilities(),
            "rules":{"readOnly":true,"singleStatement":true,"consistency":"live","resultRowsLimited":limits.max_rows,
                "resultBytesLimited":limits.max_bytes,"queryTimeoutMs":limits.timeout.as_millis()}}),
        )
    }

    async fn run_python(&self, execution_id: &str, code: &str) -> Result<Value, AnalysisError> {
        let mut python = self.python.lock().await;
        let source = self
            .lease
            .put_artifact(&self.attempt, code.as_bytes())
            .await?;
        let cell = CellExecution {
            attempt: self.attempt.clone(),
            execution_id: execution_id.into(),
            source_digest: source.clone(),
        };
        match self.lease.reserve_cell(&cell).await? {
            CellReservation::Uncertain => Err(AnalysisError::Agent(
                "cell execution uncertain; not replayed".into(),
            )),
            CellReservation::Completed { result_digest } => {
                serde_json::from_slice(&self.lease.read_artifact(&result_digest).await?)
                    .map_err(evidence_error)
            }
            CellReservation::Granted => {
                let result = python.run(code, self).await?;
                let digest = self
                    .lease
                    .put_artifact(
                        &self.attempt,
                        &serde_json::to_vec(&result).map_err(evidence_error)?,
                    )
                    .await?;
                self.lease.complete_cell(&cell, &digest).await?;
                self.inputs.lock().await.artifacts.extend([source, digest]);
                Ok(result)
            }
        }
    }

    async fn propose_executable(
        &self,
        proposal: TargetedProposal,
    ) -> Result<AdmissionReceipt, AnalysisError> {
        let _submission = self.submission.lock().await;
        if &proposal.target.scope != self.scope() {
            return Err(AnalysisError::Candidate("foreign target".into()));
        }
        let objective = self
            .objective()
            .await?
            .ok_or_else(|| AnalysisError::Candidate("working objective required".into()))?;
        if !self
            .inputs
            .lock()
            .await
            .inspected
            .contains(&proposal.target)
        {
            return Err(AnalysisError::Candidate(
                "inspect the exact target with get_policy before proposing".into(),
            ));
        }
        if self
            .lease
            .pending()
            .await?
            .iter()
            .any(|p| p.target() == &proposal.target)
        {
            return Err(AnalysisError::Candidate(
                "submission already pending for target".into(),
            ));
        }
        // This eligibility read belongs to the seal, not the analyst's assessment.
        let versions = self.caps.observations(self.scope()).await?;
        if !can_target(
            self.scope(),
            &proposal.target,
            Ok(&versions),
            self.caps.clock.now(),
        )? {
            return Err(AnalysisError::Candidate(
                "target absent or without recent activity".into(),
            ));
        }
        let manifest = {
            let inputs = self.inputs.lock().await;
            ProposalManifest {
                original: self.attempt.clone(),
                proposal_id: Uuid::new_v4().to_string(),
                proposal,
                objective_revision: objective.revision,
                versions,
                queries: inputs.queries.clone(),
                artifact_digests: inputs.artifacts.clone(),
            }
        };
        let seal = self.lease.seal(&manifest).await?;
        self.caps
            .submit(self.lease.as_ref(), &seal, false)
            .await?
            .ok_or_else(|| AnalysisError::Candidate("no receipt".into()))
    }
}

#[async_trait]
impl flaggo_analysis_agent::adaptive::ScopedSql for Tools {
    async fn query(&self, sql: &str) -> Result<Value, AnalysisError> {
        self.check().await?;
        let filter = query_scope(self.scope())?;
        let start = self.caps.clock.now();
        let r = self.caps.query(&filter, sql).await?;
        let limits = self.caps.limits;
        let result = json!({
            "resultFormat":RESULT_FORMAT,"valueFormat":EVIDENCE_VALUE_FORMAT,"profile":r.profile,
            "queryId":Uuid::new_v4().to_string(), "scope":filter,
            "limits":{"maxRows":limits.max_rows,"maxRowBytes":limits.max_bytes,"timeoutNanoseconds":limits.timeout.as_nanos().to_string()},
            "readConsistency":"live","queryStartedAt":start,"queryCompletedAt":self.caps.clock.now(),
            "normalizedSql":r.normalized_sql,"columns":r.columns,"rows":r.rows,"projectedObservationIds":r.observation_ids,
            "provenance":"projected-ids-only","rowBytes":r.result_bytes,"truncated":r.truncated
        });
        let digest = self
            .lease
            .put_artifact(
                &self.attempt,
                &serde_json::to_vec(&result).map_err(evidence_error)?,
            )
            .await?;
        self.inputs.lock().await.queries.push(SavedQuery {
            queried_at: start,
            dataset_digest: digest,
        });
        Ok(result)
    }
}
