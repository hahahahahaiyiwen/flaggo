//! Public host composition with Management v5, SQLite, local Python and real leases.
use async_trait::async_trait;
use axum::{
    Json, Router,
    http::{StatusCode, Uri},
    routing::get,
};
use chrono::TimeDelta;
use flaggo_analysis_agent::{
    adaptive::{Analyst, AnalystSession, AnalystTools, Turn},
    copilot::CopilotInferenceConfig,
};
use flaggo_analysis_application::{
    CoordinatorConfig,
    contract_client::ContractServiceClient,
    runs::{ApplicationCatalog, Schedule},
};
use flaggo_analysis_domain::{
    AnalysisAuthority, AnalysisError,
    runs::{Assessment, Judgment, NextStep, RoundReport, RunId},
};
use flaggo_analysis_execution::local::PythonConfig;
use flaggo_analysis_workspace::{
    LocalWorkspaceProvider, WorkspaceFileSystem,
    runs::{ApplicationWorkspaces, RunSlot},
};
use flaggo_async_analysis::{
    config::{AnalysisServiceConfig, ApplicationGrant},
    service::run_analysis_service,
};
use flaggo_evidence_store::{
    AuthorityScope, EvidenceMaterializationCommit, EvidenceObservation, EvidenceObservationWrite,
    ForwardMaterializationKey, MaterializerVersions, ObservationOrigin, SqliteEvidenceStore,
    telemetry::TelemetryProjectionStore,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

fn scope(application: &str) -> AnalysisAuthority {
    AnalysisAuthority::new("local".into(), application.into(), "test".into()).unwrap()
}

fn r1() -> Value {
    serde_json::from_str::<Value>(include_str!(
        "../../../contracts/fixtures/management-v5/read-r1.json"
    ))
    .unwrap()["expected"]["body"]
        .clone()
}

async fn seed_receipts(database_url: &str) {
    use flaggo_analysis_workspace::sha256_digest;
    let store = SqliteEvidenceStore::connect(database_url).await.unwrap();
    let claim = store.replace_projection_claim(None).await.unwrap();
    let versions = MaterializerVersions {
        materializer: "2".into(),
        decoder: "1".into(),
        identity: "2".into(),
        projection: "2".into(),
        routing: "1".into(),
    };
    let now = chrono::Utc::now();
    let observation = EvidenceObservation {
        origin: ObservationOrigin::LegacyUnknown,
        observation_id: sha256_digest(b"receipt"),
        logical_source_id: sha256_digest(b"source"),
        content_digest: sha256_digest(b"{}"),
        payload_json: b"{}".to_vec(),
        authority: AuthorityScope::new("local".into(), "sender".into(), "test".into()).unwrap(),
        source: serde_json::from_value(json!({"signal":"log","instrumentationScope":"@flaggo/sdk",
            "signalName":"flaggo.decision.received"}))
        .unwrap(),
        observed_at_unix_nano: now.timestamp_nanos_opt().unwrap().try_into().unwrap(),
        observed_time_source: "log.time_unix_nano".into(),
        protocol_kind: Some("decision.received".into()),
        decision_id: Some("sent-1".into()),
        contract_name: Some("maxRetries".into()),
        contract_digest: Some(r1()["contractDigest"].as_str().unwrap().into()),
        service_version: Some("A".into()),
        versions: versions.clone(),
    };
    let second = EvidenceObservation {
        observation_id: sha256_digest(b"receipt-b"),
        logical_source_id: sha256_digest(b"source-b"),
        decision_id: Some("sent-2".into()),
        service_version: Some("B".into()),
        ..observation.clone()
    };
    store
        .commit(
            claim,
            None,
            now,
            EvidenceMaterializationCommit {
                key: ForwardMaterializationKey { versions },
                inbox_batch_id: 1,
                observations: vec![
                    EvidenceObservationWrite {
                        observation,
                        candidate_ordinal: 0,
                    },
                    EvidenceObservationWrite {
                        observation: second,
                        candidate_ordinal: 1,
                    },
                ],
                diagnostics: vec![],
            },
        )
        .await
        .unwrap();
    store.close().await;
}

async fn management(uri: Uri) -> Result<Json<Value>, StatusCode> {
    let path = uri
        .path()
        .strip_prefix("/v5/tenants/local/applications/")
        .ok_or(StatusCode::NOT_FOUND)?;
    let (app, operation) = path
        .split_once("/environments/test/")
        .ok_or(StatusCode::NOT_FOUND)?;
    let version = r1();
    let exact = format!(
        "decision-contracts/maxRetries/versions/{}",
        version["contractDigest"].as_str().unwrap()
    );
    let catalog: Value = serde_json::from_str(include_str!(
        "../../../contracts/fixtures/management-v5/catalog.json"
    ))
    .unwrap();
    let versions = &catalog["expected"]["body"]["versions"];
    Ok(Json(match operation {
        "objective" => json!({"declaration":null}),
        "decision-contract-catalog" if app == "other" => json!({"versions":[],"nextCursor":null}),
        "decision-contract-catalog" => match uri.query() {
            None => json!({"versions":[versions[0]],"nextCursor":"next+page"}),
            Some("cursor=next%2Bpage") => json!({"versions":[versions[1]],"nextCursor":null}),
            _ => return Err(StatusCode::BAD_REQUEST),
        },
        p if p == exact => version,
        p if p == format!("{exact}/executables") => json!({
            "contractName":"maxRetries","contractDigest":version["contractDigest"],
            "activeExecutable":{"contractDigest":version["contractDigest"],"lifecycleState":"active",
                "executableDigest":version["activeExecutableDigest"],
                "executable":{"contractDigest":version["contractDigest"],"kind":"rules","rules":[]}}
        }),
        _ => return Err(StatusCode::NOT_FOUND),
    }))
}

struct NoChange;

#[async_trait]
impl Analyst for NoChange {
    async fn start_session(&self, _: &RunId) -> Result<Box<dyn AnalystSession>, AnalysisError> {
        Ok(Box::new(Self))
    }
}

#[async_trait]
impl AnalystSession for NoChange {
    async fn analyze(
        &mut self,
        turn: Turn,
        files: Arc<dyn WorkspaceFileSystem>,
        tools: Arc<dyn AnalystTools>,
    ) -> Result<RoundReport, AnalysisError> {
        let scope = &turn.attempt.round.run.scope;
        assert!(turn.declaration.is_none());
        assert!(tools.report(None).await?.is_none());
        assert!(!files.exists("/workspace/analysis/note").await?);
        files
            .write_text("/workspace/analysis/note", &scope.application)
            .await?;
        assert_eq!(
            tools.describe().await?["authority"]["application"],
            scope.application
        );
        assert_eq!(
            tools
                .query("SELECT COUNT(*) AS n FROM observations")
                .await?["scope"]["authority"]["application"],
            scope.application
        );
        assert!(tools.query("DELETE FROM observations").await.is_err());
        if scope.application == "sender" {
            assert_eq!(turn.versions.len(), 2);
            let target = &turn.versions[1].serving.target;
            assert_eq!(target.digest, r1()["contractDigest"]);
            assert_eq!(tools.get_policy(target).await?.definition, r1()["contract"]);
            assert!(turn.versions[0].last_seen.is_none());
            assert!(turn.versions[1].active_at(turn.now));
            assert_eq!(turn.versions[1].observed_releases, ["A"]);
            assert!(turn.versions[1].observed_releases_truncated);
        } else {
            assert!(turn.versions.is_empty());
        }
        let cell = "assert 'n' not in globals()\nn = sql('SELECT COUNT(*) AS n FROM observations')['rows'][0]['n']\nprint(n)";
        let result = tools.run_python("first", cell).await?;
        let visible = if scope.application == "sender" { 2 } else { 0 };
        assert_eq!(
            result["output"].as_str().unwrap().trim(),
            visible.to_string()
        );
        assert_eq!(tools.run_python("first", cell).await?, result);
        assert!(tools.run_python("first", "n = 10").await.is_err());
        assert_eq!(
            tools.run_python("second", "print(n+1)").await?["output"]
                .as_str()
                .unwrap()
                .trim(),
            (visible + 1).to_string()
        );
        assert_eq!(
            tools.run_python("large", "print('x'*1024)").await?["truncated"],
            true
        );
        Ok(RoundReport {
            assessment: Assessment {
                judgment: Judgment::InsufficientEvidence,
                versions: turn.versions,
                observation_refs: vec![],
                measurements: vec![],
                rationale: "No observed outcome".into(),
                uncertainty: "Unknown exposure".into(),
                expected_effect: "None".into(),
            },
            next: NextStep::Conclude,
        })
    }
}

#[tokio::test]
async fn polls_even_silent_applications_and_isolates_evidence_and_history() {
    let root = tempfile::tempdir().unwrap();
    let database_url = format!("sqlite://{}", root.path().join("evidence.db").display());
    seed_receipts(&database_url).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().fallback(get(management)))
            .await
            .unwrap();
    });
    let client = ContractServiceClient::new(&base, Duration::from_secs(2), scope("other")).unwrap();
    assert!(client.versions(&scope("sender")).await.is_err());
    let config = AnalysisServiceConfig {
        applications: ["sender","other"].map(|app| ApplicationGrant {
            scope: scope(app), telemetry_grants: serde_json::from_value(json!([{"legacy":{
                "signal":"log","instrumentationScope":"@flaggo/sdk","signalName":"flaggo.decision.received"
            }}])).unwrap(),
        }).into(),
        database_url, contract_service_url: base, workspace_root: root.path().join("workspaces"),
        copilot_home: root.path().join("unused"), inference: CopilotInferenceConfig::GitHub { model: None, token: None },
        max_agents: 1.try_into().unwrap(), poll_interval: Duration::from_millis(50),
        query_max_rows: 1.try_into().unwrap(), query_max_bytes: 4096, query_timeout: Duration::from_secs(3),
        coordinator: CoordinatorConfig { run_budget: TimeDelta::minutes(2), max_attempts: 1.try_into().unwrap(),
            schedule: Schedule { cadence: TimeDelta::hours(1), minimum_delay: TimeDelta::seconds(1),
                default_delay: TimeDelta::seconds(2), maximum_delay: TimeDelta::minutes(1) }},
        python: PythonConfig { executable:"python".into(), timeout: Duration::from_secs(10), max_output_bytes:256 },
    };
    let workspaces = LocalWorkspaceProvider::new(&config.workspace_root).unwrap();
    let finished = async {
        for app in ["sender", "other"] {
            loop {
                tokio::time::sleep(Duration::from_millis(30)).await;
                let lease = match workspaces.claim(&scope(app)).await {
                    Err(AnalysisError::WorkspaceBusy(_)) => continue,
                    result => result.unwrap(),
                };
                let progress = lease.progress().await.unwrap();
                let done = matches!(progress.slot, RunSlot::Idle { last: Some(_) });
                if done {
                    let saved = lease.report(None).await.unwrap().expect("committed report");
                    assert_eq!(saved.attempt.round.run.scope, scope(app));
                    assert_eq!(
                        saved.report.assessment.judgment,
                        Judgment::InsufficientEvidence
                    );
                    assert!(lease.pending().await.unwrap().is_empty());
                }
                lease.release().await.unwrap();
                if done {
                    break;
                }
            }
        }
        Ok(())
    };
    tokio::time::timeout(
        Duration::from_secs(30),
        run_analysis_service(&config, Arc::new(NoChange), finished, async { Ok(()) }),
    )
    .await
    .unwrap()
    .unwrap();
    server.abort();
}
