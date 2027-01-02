use super::*;
use async_trait::async_trait;
use flaggo_analysis_agent::adaptive::{Analyst, AnalystSession, AnalystTools, Turn};
use flaggo_analysis_application::{
    AnalysisCoordinator, Capabilities, Clock, CoordinatorConfig, Outcome,
    contract_client::ContractServiceClient,
    runs::{ApplicationCatalog, ApplicationDiscovery},
};
use flaggo_analysis_domain::runs::PolicySnapshot;
use flaggo_analysis_execution::local::PythonConfig;
use flaggo_analysis_workspace::{LocalWorkspaceProvider, WorkspaceFileSystem};
use flaggo_evidence_store::{
    AuthorityScope, EvidenceQueryCapabilities, EvidenceQueryLimits, EvidenceQueryRequest,
    EvidenceQueryResult, EvidenceValue,
    telemetry::{Discovery, ExactTarget, ReadError, TelemetryAnalysisStore, TelemetryQueryScope},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[path = "analyst.rs"]
mod analyst;

struct World {
    now: Mutex<DateTime<Utc>>,
    declaration: Mutex<Option<String>>,
    outcomes: Mutex<Vec<(&'static str, &'static str)>>,
    catalog: Mutex<Vec<VersionObservation>>,
    attempts: Mutex<Vec<RoundAttempt>>,
    requests: Mutex<Vec<Value>>,
    fail_activity: AtomicBool,
    denied: AtomicBool,
}

impl World {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(hour(0)),
            declaration: Mutex::new(Some("deliver reliably".into())),
            outcomes: Mutex::new(vec![]),
            catalog: Mutex::new(vec![version("R1", 0), additional("T1")]),
            attempts: Mutex::new(vec![]),
            requests: Mutex::new(vec![]),
            fail_activity: AtomicBool::new(false),
            denied: AtomicBool::new(false),
        })
    }

    fn coordinator(self: &Arc<Self>, root: &tempfile::TempDir) -> AnalysisCoordinator {
        AnalysisCoordinator {
            discovery: self.clone(),
            workspaces: Arc::new(LocalWorkspaceProvider::new(root.path()).unwrap()),
            analyst: Arc::new(Script(self.clone())),
            capabilities: Capabilities {
                catalog: self.clone(),
                admission: self.clone(),
                evidence: self.clone(),
                limits: EvidenceQueryLimits {
                    max_rows: 100.try_into().unwrap(),
                    max_bytes: 10000,
                    timeout: Duration::from_secs(2),
                },
                python: Arc::new(PythonConfig::default()),
                clock: self.clone(),
            },
            config: CoordinatorConfig {
                schedule: schedule(),
                run_budget: TimeDelta::hours(48),
                max_attempts: 4.try_into().unwrap(),
            },
        }
    }
}

impl Clock for World {
    fn now(&self) -> DateTime<Utc> {
        *self.now.lock().unwrap()
    }
}

#[async_trait]
impl ApplicationDiscovery for World {
    async fn applications(&self) -> Result<Vec<AnalysisAuthority>, AnalysisError> {
        Ok(vec![scope(), scope()])
    }
}

#[async_trait]
impl ApplicationCatalog for World {
    async fn declaration(&self, _: &AnalysisAuthority) -> Result<Option<String>, AnalysisError> {
        Ok(self.declaration.lock().unwrap().clone())
    }
    async fn versions(&self, _: &AnalysisAuthority) -> Result<Vec<ServingVersion>, AnalysisError> {
        Ok(self
            .catalog
            .lock()
            .unwrap()
            .iter()
            .map(|v| v.serving.clone())
            .collect())
    }
    async fn policy(
        &self,
        target: &AnalysisContractIdentity,
    ) -> Result<PolicySnapshot, AnalysisError> {
        let serving = self
            .catalog
            .lock()
            .unwrap()
            .iter()
            .find(|v| &v.serving.target == target)
            .unwrap()
            .serving
            .clone();
        Ok(PolicySnapshot {
            serving,
            definition: if *target == version("R1", 0).serving.target {
                management!("read-r1")["expected"]["body"]["contract"].clone()
            } else {
                json!({"name":target.name})
            },
            rules: vec![],
        })
    }
}

#[async_trait]
impl TelemetryAnalysisStore for World {
    fn query_capabilities(&self) -> EvidenceQueryCapabilities {
        EvidenceQueryCapabilities {
            profile: "test",
            result_format: flaggo_evidence_store::telemetry::RESULT_FORMAT,
            value_format: flaggo_evidence_store::EVIDENCE_VALUE_FORMAT,
            dialect: "sqlite",
            statements: &[],
            relations: &[],
            features: &[],
            functions: &[],
            semantics: &[],
        }
    }
    async fn discover(
        &self,
        _: &TelemetryQueryScope,
        _: EvidenceQueryLimits,
    ) -> Result<Discovery, ReadError> {
        Ok(Discovery {
            sources: vec![
                serde_json::from_value(rollout()["reads"]["sources"]["request.completed"].clone())
                    .unwrap(),
            ],
            truncated: false,
        })
    }
    async fn query(
        &self,
        filter: &TelemetryQueryScope,
        request: EvidenceQueryRequest,
    ) -> Result<EvidenceQueryResult, ReadError> {
        assert_eq!(filter.authority.application, scope().application);
        let mut rows = Vec::new();
        let mut truncated = false;
        if let Some(exact) = &filter.target {
            let catalog = self.catalog.lock().unwrap();
            let version = catalog
                .iter()
                .find(|v| v.serving.target.digest == exact.contract_digest)
                .unwrap();
            let limit = request.limits.max_rows.get() as usize;
            truncated = version.observed_releases.len() > limit;
            for release in version.observed_releases.iter().take(limit) {
                rows.push(std::collections::BTreeMap::from([(
                    "service_version".into(),
                    EvidenceValue::Text {
                        value: release.clone(),
                    },
                )]));
            }
        } else if request.sql == analyst::OUTCOMES {
            for (id, result) in self.outcomes.lock().unwrap().iter() {
                let text = |s: &str| EvidenceValue::Text { value: s.into() };
                rows.push(std::collections::BTreeMap::from([
                    ("observation_id".into(), text(id)),
                    ("result".into(), text(result)),
                ]));
            }
        }
        Ok(EvidenceQueryResult {
            profile: request.profile,
            normalized_sql: request.sql,
            columns: vec![],
            rows,
            observation_ids: vec![],
            result_bytes: 0,
            truncated,
        })
    }
    async fn last_seen_unix_nano(
        &self,
        _: &AuthorityScope,
        exact: &ExactTarget,
        _: EvidenceQueryLimits,
    ) -> Result<Option<u64>, ReadError> {
        if self.fail_activity.load(Ordering::SeqCst) {
            return Err(ReadError::Denied);
        }
        Ok(self
            .catalog
            .lock()
            .unwrap()
            .iter()
            .find(|v| v.serving.target.digest == exact.contract_digest)
            .and_then(|v| v.last_seen)
            .map(|seen| seen.timestamp_nanos_opt().unwrap() as u64))
    }
}

#[async_trait]
impl CandidateAdmission for World {
    async fn submit(&self, sealed: &SealedProposal) -> Result<AdmissionReceipt, AdmissionFailure> {
        assert_eq!(sealed.target(), &version("R1", 0).serving.target);
        let mut calls = self.requests.lock().unwrap();
        calls.push(serde_json::to_value(sealed.request()).unwrap());
        if calls.len() == 1 {
            return Err(AdmissionFailure::Uncertain("lost reply".into()));
        }
        if self.denied.load(Ordering::SeqCst) {
            return Err(AdmissionFailure::Denied);
        }
        Ok(serde_json::from_value(management!("replay-r1")["expected"]["body"].clone()).unwrap())
    }
}

struct Script(Arc<World>);

#[async_trait]
impl Analyst for Script {
    async fn start_session(&self, _: &RunId) -> Result<Box<dyn AnalystSession>, AnalysisError> {
        Ok(Box::new(Self(self.0.clone())))
    }
}

#[async_trait]
impl AnalystSession for Script {
    async fn analyze(
        &mut self,
        turn: Turn,
        _: Arc<dyn WorkspaceFileSystem>,
        tools: Arc<dyn AnalystTools>,
    ) -> Result<RoundReport, AnalysisError> {
        let world = &self.0;
        world.attempts.lock().unwrap().push(turn.attempt.clone());
        assert_eq!(turn.declaration.as_deref(), Some("deliver reliably"));
        let proposal = r1_manifest().proposal;
        let mut foreign = proposal.clone();
        foreign.target.scope.tenant = "foreign".into();
        assert!(tools.get_policy(&foreign.target).await.is_err());
        assert!(tools.propose_executable(foreign).await.is_err());
        let mut report = prediction();
        report.assessment.versions = turn.versions.clone();
        if world.now() == hour(0) {
            assert_eq!(turn.versions.len(), 2);
            tools.revise_objective(interpretation()).await?;
            {
                let mut catalog = world.catalog.lock().unwrap();
                catalog[1].observed_releases.push("B".into());
                catalog.extend([version("R2", 0), additional("C1")]);
            }
            let refreshed = tools.list_decisions().await?;
            assert_eq!(refreshed.len(), 4);
            assert_eq!(refreshed[1].observed_releases, ["A"]);
            assert!(refreshed[1].observed_releases_truncated);
            assert_eq!(
                tools.get_policy(&proposal.target).await?.serving.target,
                proposal.target
            );
            world.fail_activity.store(true, Ordering::SeqCst);
            assert!(tools.list_decisions().await.is_err());
            assert!(matches!(
                tools.propose_executable(proposal.clone()).await,
                Err(AnalysisError::Evidence(_))
            ));
            world.fail_activity.store(false, Ordering::SeqCst);
            tools.query("SELECT signal_name FROM observations").await?;
            assert!(tools.propose_executable(proposal).await.is_err());
            report.next = NextStep::Observe {
                delay: None,
                expected_evidence: "outcomes".into(),
            };
        } else {
            assert!(tools.report(None).await?.is_some());
            tools.get_policy(&proposal.target).await?;
            if world.now() == hour(24) {
                assert_eq!(turn.actual_wait, Some(TimeDelta::hours(24)));
                assert!(!turn.versions[0].active_at(turn.now));
                assert!(turn.versions[1..].iter().all(|v| v.active_at(turn.now)));
                assert!(tools.propose_executable(proposal).await.is_err());
            } else {
                tools.propose_executable(proposal).await?;
            }
            report.next = NextStep::Conclude;
        }
        Ok(report)
    }
}

fn additional(alias: &str) -> VersionObservation {
    let mut v = version("R1", 0);
    let corpus = rollout();
    v.serving.target.name = corpus["targets"][alias]["contractName"]
        .as_str()
        .unwrap()
        .into();
    v.serving.target.digest = corpus["targets"][alias]["contractDigest"]
        .as_str()
        .unwrap()
        .into();
    v
}

#[tokio::test]
async fn rollout_wait_restart_dormancy_and_return_keep_original_provenance() {
    let root = tempfile::tempdir().unwrap();
    let world = World::new();
    let mut first = world.coordinator(&root);
    first.capabilities.limits.max_rows = 1.try_into().unwrap();
    let lease = first.workspaces.claim(&scope()).await.unwrap();
    assert_eq!(first.run_once().await.unwrap(), [Outcome::Busy]);
    lease.release().await.unwrap();
    assert!(matches!(
        first.run_once().await.unwrap().as_slice(),
        [Outcome::Waiting(_)]
    ));
    drop(first);
    world.denied.store(true, Ordering::SeqCst);
    let next = world.coordinator(&root);
    assert!(matches!(
        next.run_once().await.unwrap().as_slice(),
        [Outcome::Waiting(_)]
    ));
    assert_eq!(world.attempts.lock().unwrap().len(), 1);
    let lease = next.workspaces.claim(&scope()).await.unwrap();
    let seals = lease.pending().await.unwrap();
    assert_eq!(seals.len(), 1);
    let manifest = seals[0].manifest();
    assert_eq!(manifest.versions.len(), 4);
    assert!(manifest.versions[1].observed_releases_truncated);
    assert!(!manifest.versions[0].observed_releases_truncated);
    let committed = lease.report(None).await.unwrap().unwrap();
    assert_eq!(committed.report.assessment.versions, manifest.versions);
    assert_eq!(manifest.queries.len(), 1);
    assert_eq!(manifest.original, world.attempts.lock().unwrap()[0]);
    assert_eq!(manifest.proposal.target, version("R1", 0).serving.target);
    lease.release().await.unwrap();
    world.denied.store(false, Ordering::SeqCst);
    for version in &mut world.catalog.lock().unwrap()[1..] {
        version.last_seen = Some(hour(23));
    }
    *world.now.lock().unwrap() = hour(24);
    assert_eq!(
        next.run_once().await.unwrap(),
        [Outcome::Ended(RunEnd::Concluded)]
    );
    {
        let calls = world.requests.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls.iter().all(|call| call == &calls[0]));
    }
    assert!(matches!(
        next.run_once().await.unwrap().as_slice(),
        [Outcome::Waiting(_)]
    ));
    *world.now.lock().unwrap() = hour(24) + schedule().cadence;
    world.catalog.lock().unwrap()[0].last_seen = Some(world.now());
    assert_eq!(
        next.run_once().await.unwrap(),
        [Outcome::Ended(RunEnd::Concluded)]
    );
    let attempts = world.attempts.lock().unwrap();
    assert_eq!(attempts[0].round.run, attempts[1].round.run);
    assert_ne!(attempts[1].round.run, attempts[2].round.run);
    assert_eq!(world.requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn persistent_admission_conflict_does_not_block_other_seals_or_scheduling() {
    use axum::{Json, Router, http::StatusCode, routing::post};
    let root = tempfile::tempdir().unwrap();
    let world = World::new();
    let mut worker = world.coordinator(&root);
    let lease = worker.workspaces.claim(&scope()).await.unwrap();
    let mut open = run();
    open.round.run.workspace_id = lease.claim().workspace_id.clone();
    lease.open(open.clone()).await.unwrap();
    let mut manifest = r1_manifest();
    manifest.original.round = open.round;
    lease.reserve_attempt(&manifest.original).await.unwrap();
    let objective = WorkingObjective::revise(None, Ok(None), interpretation()).unwrap();
    lease
        .record_revision(&manifest.original, &objective)
        .await
        .unwrap();
    manifest.objective_revision = objective.revision;
    manifest.queries.clear();
    manifest.versions.push(version("R2", 0));
    manifest.proposal_id = "second".into();
    let r1 = lease.seal(&manifest).await.unwrap();
    manifest.proposal_id = "first".into();
    manifest.proposal.target = version("R2", 0).serving.target;
    let r2 = lease.seal(&manifest).await.unwrap();
    lease.release().await.unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let requests = calls.clone();
    let handler = move |Json(body): Json<Value>| async move {
        requests.lock().unwrap().push(body.clone());
        if body["provenance"]["cycleId"] == "first" {
            (
                StatusCode::CONFLICT,
                Json(json!({"type":"https://flaggo.dev/problems/candidate-admission-conflict"})),
            )
        } else {
            (
                StatusCode::OK,
                Json(management!("replay-r1")["expected"]["body"].clone()),
            )
        }
    };
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().fallback(post(handler)))
            .await
            .unwrap();
    });
    worker.capabilities.admission =
        Arc::new(ContractServiceClient::new(&base, Duration::from_secs(5), scope()).unwrap());
    *world.now.lock().unwrap() = hour(2);
    assert_eq!(
        worker.run_once().await.unwrap(),
        [Outcome::Ended(RunEnd::BudgetExhausted)]
    );
    *world.now.lock().unwrap() = hour(3);
    worker.analyst = Arc::new(FailingAnalyst);
    assert_eq!(worker.run_once().await.unwrap(), [Outcome::Retry]);
    server.abort();
    let lease = worker.workspaces.claim(&scope()).await.unwrap();
    assert_eq!(
        lease
            .admission("second")
            .await
            .unwrap()
            .unwrap()
            .manifest_digest,
        r1.digest()
    );
    assert_eq!(
        *calls.lock().unwrap(),
        [
            json!(r2.request()),
            json!(r1.request()),
            json!(r2.request())
        ]
    );
    assert_eq!(lease.pending().await.unwrap(), [r2]);
    lease.release().await.unwrap();
}

struct FailingAnalyst;

#[async_trait]
impl Analyst for FailingAnalyst {
    async fn start_session(&self, _: &RunId) -> Result<Box<dyn AnalystSession>, AnalysisError> {
        Err(AnalysisError::Agent("session unavailable".into()))
    }
}

#[tokio::test]
async fn failed_refresh_does_not_consume_an_attempt_but_provider_failures_survive_restart() {
    let root = tempfile::tempdir().unwrap();
    let world = World::new();
    let mut worker = world.coordinator(&root);
    worker.config.max_attempts = 2.try_into().unwrap();
    world.fail_activity.store(true, Ordering::SeqCst);
    assert!(matches!(
        worker.run_once().await,
        Err(AnalysisError::Evidence(_))
    ));
    assert!(world.attempts.lock().unwrap().is_empty());
    world.fail_activity.store(false, Ordering::SeqCst);
    worker.analyst = Arc::new(FailingAnalyst);
    assert_eq!(worker.run_once().await.unwrap(), [Outcome::Retry]);
    let lease = worker.workspaces.claim(&scope()).await.unwrap();
    let RunSlot::Open(open) = lease.progress().await.unwrap().slot else {
        panic!("open run")
    };
    assert_eq!(open.remaining_attempts, 1);
    lease.release().await.unwrap();
    let mut restarted = world.coordinator(&root);
    restarted.analyst = Arc::new(FailingAnalyst);
    assert_eq!(
        restarted.run_once().await.unwrap(),
        [Outcome::Ended(RunEnd::BudgetExhausted)]
    );
    let lease = restarted.workspaces.claim(&scope()).await.unwrap();
    let RunSlot::Idle { last: Some(last) } = lease.progress().await.unwrap().slot else {
        panic!("terminal run")
    };
    assert_eq!(last.run, open.round.run);
    assert!(lease.report(None).await.unwrap().is_none());
    lease.release().await.unwrap();
}

struct Interrupt(tokio::sync::watch::Sender<bool>);

#[async_trait]
impl Analyst for Interrupt {
    async fn start_session(&self, _: &RunId) -> Result<Box<dyn AnalystSession>, AnalysisError> {
        self.0.send(true).unwrap();
        std::future::pending().await
    }
}

#[tokio::test]
async fn explicit_stop_interrupts_the_open_run_without_fabricating_a_report() {
    let root = tempfile::tempdir().unwrap();
    let world = World::new();
    let mut worker = world.coordinator(&root);
    let (stop, rx) = tokio::sync::watch::channel(false);
    worker.analyst = Arc::new(Interrupt(stop));
    assert_eq!(
        worker.run_once_until(rx).await.unwrap(),
        [Outcome::Ended(RunEnd::Interrupted)]
    );
    assert_eq!(
        worker.run_once().await.unwrap(),
        [Outcome::Waiting(hour(0) + schedule().cadence)]
    );
}
