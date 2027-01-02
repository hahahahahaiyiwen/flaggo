use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use chrono::TimeDelta;
use flaggo_analysis_application::{
    AnalysisCoordinator, Capabilities, CoordinatorConfig, Outcome, SystemClock,
    runs::{
        AdmissionFailure, ApplicationCatalog, ApplicationDiscovery, CandidateAdmission, Schedule,
    },
};
use flaggo_analysis_domain::{
    AnalysisAuthority, AnalysisContractIdentity, AnalysisError,
    runs::{AdmissionReceipt, Judgment, ObjectiveOrigin, PolicySnapshot, RunEnd, ServingVersion},
};
use flaggo_analysis_execution::local::PythonConfig;
use flaggo_analysis_workspace::{LocalWorkspaceProvider, runs::SealedProposal, sha256_digest};
use flaggo_evidence_store::{
    AuthorityScope, EvidenceQueryLimits, SqliteEvidenceAnalysisStore, SqliteEvidenceStore,
};
use flaggo_tetris_playground_analysis::TetrisPlaygroundAgentProvider;

const INTENT: &str = "Increase the fraction of active play with balanced challenge.";

struct Management(AnalysisAuthority);

#[async_trait]
impl ApplicationDiscovery for Management {
    async fn applications(&self) -> Result<Vec<AnalysisAuthority>, AnalysisError> {
        Ok(vec![self.0.clone()])
    }
}

#[async_trait]
impl ApplicationCatalog for Management {
    async fn declaration(&self, _: &AnalysisAuthority) -> Result<Option<String>, AnalysisError> {
        Ok(Some(INTENT.into()))
    }

    async fn versions(
        &self,
        scope: &AnalysisAuthority,
    ) -> Result<Vec<ServingVersion>, AnalysisError> {
        Ok(vec![ServingVersion {
            target: AnalysisContractIdentity {
                scope: scope.clone(),
                name: "tetris.dropInterval".into(),
                digest: sha256_digest(b"interval"),
            },
            active_executable_digest: sha256_digest(b"default"),
        }])
    }

    async fn policy(&self, _: &AnalysisContractIdentity) -> Result<PolicySnapshot, AnalysisError> {
        panic!("no eligible target")
    }
}

#[async_trait]
impl CandidateAdmission for Management {
    async fn submit(&self, _: &SealedProposal) -> Result<AdmissionReceipt, AdmissionFailure> {
        panic!("no proposal without episodes")
    }
}

#[tokio::test]
async fn declared_intent_with_no_episodes_commits_abstention_on_the_first_attempt() {
    let root = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", root.path().join("empty.db").display());
    SqliteEvidenceStore::connect(&url)
        .await
        .unwrap()
        .close()
        .await;
    let scope = AnalysisAuthority::new("local".into(), "demo".into(), "test".into()).unwrap();
    let management = Arc::new(Management(scope.clone()));
    let evidence = SqliteEvidenceAnalysisStore::connect(
        &url,
        AuthorityScope::new("local".into(), "demo".into(), "test".into()).unwrap(),
        serde_json::from_str(r#"[{"legacy":{"signal":"log","instrumentationScope":"@flaggo/sdk","signalName":"flaggo.decision.received"}}]"#).unwrap(),
    ).await.unwrap();
    let worker = AnalysisCoordinator {
        discovery: management.clone(),
        workspaces: Arc::new(LocalWorkspaceProvider::new(root.path()).unwrap()),
        analyst: Arc::new(TetrisPlaygroundAgentProvider::default()),
        capabilities: Capabilities {
            catalog: management.clone(),
            admission: management,
            evidence: Arc::new(evidence),
            limits: EvidenceQueryLimits {
                max_rows: 100.try_into().unwrap(),
                max_bytes: 10000,
                timeout: Duration::from_secs(5),
            },
            clock: Arc::new(SystemClock),
            python: Arc::new(PythonConfig::default()),
        },
        config: CoordinatorConfig {
            schedule: Schedule {
                cadence: TimeDelta::hours(1),
                minimum_delay: TimeDelta::minutes(1),
                default_delay: TimeDelta::minutes(5),
                maximum_delay: TimeDelta::minutes(30),
            },
            run_budget: TimeDelta::minutes(1),
            max_attempts: 1.try_into().unwrap(),
        },
    };
    assert_eq!(
        worker.run_once().await.unwrap(),
        [Outcome::Ended(RunEnd::Concluded)]
    );
    let lease = worker.workspaces.claim(&scope).await.unwrap();
    let objective = lease.objective().await.unwrap().unwrap();
    assert_eq!(objective.origin, ObjectiveOrigin::Declared(INTENT.into()));
    let saved = lease.report(None).await.unwrap().unwrap();
    assert_eq!(
        saved.report.assessment.judgment,
        Judgment::InsufficientEvidence
    );
    assert!(lease.pending().await.unwrap().is_empty());
    lease.release().await.unwrap();
}
