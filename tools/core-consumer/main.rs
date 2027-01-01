use std::sync::Arc;

use flaggo_decision::{
    ActiveExecutable, ActiveExecutableReader, Cancellation, ContractVersion, ContractVersionReader,
    DecisionRuntime, ReadinessProbe, StoreReadError,
};
use flaggo_expression::ExecutableCompiler;
use flaggo_contract::ContractResourceId;
use flaggo_executable_store::{
    AnalysisCandidateAdmission, AnalysisCandidateResolutionCommand, AuthorityResult,
    CandidateActivationCommand, CandidateAuthorizer, ContractAuthority, StoredExecutable,
};

#[derive(Clone)]
struct Source {
    contract: Arc<ContractVersion>,
    executable: Arc<ActiveExecutable>,
}

impl ContractVersionReader for Source {
    async fn get_contract(&self, resource: &ContractResourceId, digest: &str, _: Cancellation) -> Result<Option<Arc<ContractVersion>>, StoreReadError> {
        Ok((*resource == ContractResourceId::try_from(&self.contract.contract).unwrap() && digest == self.contract.contract_digest).then(|| self.contract.clone()))
    }
}

impl ActiveExecutableReader for Source {
    async fn get_active(&self, digest: &str, _: Cancellation) -> Result<Option<Arc<ActiveExecutable>>, StoreReadError> {
        Ok((digest == self.contract.contract_digest).then(|| self.executable.clone()))
    }
}

impl ReadinessProbe for Source {
    async fn is_available(&self, _: Cancellation) -> Result<bool, StoreReadError> { Ok(true) }
}

#[tokio::main]
async fn main() {
    flaggo_core_conformance::canonical::c01_canonical();
    flaggo_core_conformance::policy::c03_c05_policy();
    flaggo_core_conformance::policy::persisted_artifact_integrity();
    flaggo_core_conformance::policy::persisted_contract_integrity();
    flaggo_core_conformance::evidence_policy::c09_projection_policy();
    let contract = flaggo_core_conformance::contract();
    let resource = ContractResourceId::try_from(&contract).unwrap();
    let digest = flaggo_contract::digests::contract_digest(&contract, Some(&flaggo_expression::ExpressionCompiler::default())).unwrap();
    assert_eq!(digest, "sha256:d77bb21738f73840a5e45635468a361287b2b1b0abe4d975f311de23192131cf");
    let compiled = ExecutableCompiler::default().compile(&contract, &flaggo_contract::DecisionExecutable {
        contract_digest: digest.clone(), kind: "rules".into(), rules: vec![],
    }).unwrap();
    let expected = flaggo_decision::evaluate(&contract, &compiled.compiled_executable, &flaggo_core_conformance::runtime::input(), None).unwrap();
    let source = Source {
        contract: Arc::new(ContractVersion { contract_digest: digest.clone(), contract }),
        executable: Arc::new(ActiveExecutable {
            executable_digest: compiled.executable_digest,
            executable: compiled.executable,
            checked_executable: compiled.checked_executable,
        }),
    };
    let security: Arc<dyn flaggo_service_hosting::RequestSecurity> = Arc::new(flaggo_service_hosting::TrustedLocal);
    let principal = flaggo_service_hosting::Principal { subject: "consumer".into() };
    let admission: Result<flaggo_service_hosting::RequestAdmission, flaggo_service_hosting::RequestAdmissionError> =
        security.admit_authorized(&principal, &resource.scope, Some(&resource.name), flaggo_service_hosting::Operation::Evaluate).await;
    assert_eq!(admission, Ok(flaggo_service_hosting::RequestAdmission::Accepted));
    assert_eq!(security.admit_authorized_otlp(&principal, &[]).await, Ok(flaggo_service_hosting::RequestAdmission::Accepted));
    assert_eq!(security.admit_authorized_otlp(&principal, &[resource.scope.clone()]).await, Ok(flaggo_service_hosting::RequestAdmission::Accepted));
    let _router = flaggo_decision_http::router(source.clone(), source.clone(), security);
    // Compile the management composition without linking any local application or SQLite adapter.
    let _management = |authority: Arc<dyn ContractAuthority>| {
        flaggo_contract_application::router(flaggo_contract_application::ContractLifecycle::new(authority), Arc::new(flaggo_service_hosting::TrustedLocal))
    };
    // Type-check the v5 write and paging contracts without running a storage adapter.
    let _sealed_target = |submission: flaggo_contract::AnalysisCandidateSubmission| submission.contract_digest;
    let _candidate_writes = async |
        authority: &dyn ContractAuthority,
        actor: &dyn CandidateAuthorizer,
        executable: &StoredExecutable,
        admission: &AnalysisCandidateAdmission,
        activation: &CandidateActivationCommand,
        resolution: &AnalysisCandidateResolutionCommand,
    | -> AuthorityResult<()> {
        authority.admit_candidate(actor, executable, admission).await?;
        authority.activate_candidate(actor, activation).await?;
        let page = authority.list_pending(1, None).await?;
        authority.list_pending(1, page.next_cursor.as_deref()).await?;
        authority.resolve(actor, resolution).await?;
        Ok(())
    };
    let _workspace_contract = |lease: Arc<dyn flaggo_analysis_workspace::runs::ApplicationLease>| {
        lease.claim().workspace_id.clone()
    };
    let _analysis_composition = |
        catalog: Arc<dyn flaggo_analysis_application::runs::ApplicationCatalog>,
        admission: Arc<dyn flaggo_analysis_application::runs::CandidateAdmission>,
        evidence: Arc<dyn flaggo_evidence_store::telemetry::TelemetryAnalysisStore>,
        python: Arc<dyn flaggo_analysis_execution::PythonRuntime>,
        limits: flaggo_evidence_store::EvidenceQueryLimits,
    | {
        flaggo_analysis_application::Capabilities {
            catalog, admission, evidence, limits, python,
            clock: Arc::new(flaggo_analysis_application::SystemClock),
        }
    };
    let _evidence_contract = |store: Arc<dyn flaggo_evidence_store::EvidenceStore>| store;
    let _project = flaggo_evidence_materialization::project_batch;
    let _inbox_contract = |inbox: Arc<dyn flaggo_raw_otlp_inbox::RawOtlpInbox>| inbox;
    let _capacity_error = |resource: flaggo_raw_otlp_inbox::InboxCapacityResource| {
        flaggo_raw_otlp_inbox::RawOtlpInboxError::ResourceCapacityExceeded {
            resource, retained: 1, incoming: 1, maximum: 1,
        }
    };
    for resource in [flaggo_raw_otlp_inbox::InboxCapacityResource::Rows, flaggo_raw_otlp_inbox::InboxCapacityResource::MetadataBytes] {
        assert!(matches!(_capacity_error(resource), flaggo_raw_otlp_inbox::RawOtlpInboxError::ResourceCapacityExceeded { .. }));
    }
    let _ingestion = |inbox: Arc<dyn flaggo_raw_otlp_inbox::RawOtlpInbox>| {
        flaggo_otlp_http::router_with_private_health(inbox, Default::default(), Arc::new(flaggo_service_hosting::TrustedLocal))
    };
    let cell = flaggo_evidence_store::EvidenceValue::Int64 { value: i64::MAX };
    let wire = serde_json::to_string(&cell).unwrap();
    assert_eq!(wire, r#"{"kind":"int64","value":"9223372036854775807"}"#);
    assert_eq!(serde_json::from_str::<flaggo_evidence_store::EvidenceValue>(&wire).unwrap(), cell);
    let input = flaggo_contract::strict_json::deserialize(br#"{"attributes":{
        "_random":0.5,"board_pressure":0.2,"current_level":1,
        "recent_placement_time_ms":500,"recovery_failures":0,"session_id":"consumer"
    }}"#).unwrap();
    let runtime = DecisionRuntime::new(source.clone(), source);
    flaggo_core_conformance::runtime::assert_exact_decision(&runtime, &resource, &digest, &expected).await;
    let decision = runtime.decide(&resource, &digest, &input, None).await.unwrap();
    assert_eq!(serde_json::to_value(&decision).unwrap()["result"], 500);
    println!("{}", serde_json::json!({
        "authorityPolicy": flaggo_executable_store::policy::AUTHORITY_POLICY_CAPABILITY,
        "policyFixtures": flaggo_core_conformance::policy::POLICY_FIXTURE_REVISION,
        "conformanceFixtures": flaggo_core_conformance::FIXTURE_REVISION,
    }));
}
