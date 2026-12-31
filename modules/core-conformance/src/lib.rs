//! Outcome-oriented authority scenarios for adapter authors.
//! Each function requires fresh storage and two independently constructed clients.
//! These scoped local scenarios are not multi-host qualification.
use std::sync::Arc;

use async_trait::async_trait;
use flaggo_contract::{
    AnalysisCandidateSubmission, ApplicationObjective, ContractResourceId, DecisionContract,
    DecisionExecutableActivationRequest, strict_json,
};
use flaggo_contract_application::{ContractLifecycle, ServiceError};
use flaggo_executable_store::{
    CandidateAccessError, CandidateAuthorizer, CandidateOperation, ContractAuthority,
    ExecutableLifecycleState, ExecutableStoreError,
};
use serde_json::json;

pub mod admission;
pub mod canonical;
pub mod evidence;
pub mod evidence_policy;
pub mod policy;
pub mod runtime;
pub mod workspace;

pub const FIXTURE_REVISION: &str = "flaggo.authority-conformance/v4";

pub struct Allow;

#[async_trait]
impl CandidateAuthorizer for Allow {
    async fn authorize(
        &self,
        _: &ContractResourceId,
        _: CandidateOperation,
    ) -> Result<(), CandidateAccessError> {
        Ok(())
    }
}

#[async_trait]
pub trait AuthorityFixture {
    fn client(&self) -> Arc<dyn ContractAuthority>;
    fn independent_client(&self) -> Arc<dyn ContractAuthority>;
    /// Fail current publication after contract/artifact staging, at the commit boundary.
    async fn fail_publication(&self, enabled: bool);
}

pub fn contract() -> DecisionContract {
    strict_json::deserialize(include_bytes!(
        "../../../contracts/conformance/authored-decision-v5.json"
    ))
    .unwrap()
}

fn candidate(digest: &str, cycle: &str, value: u32) -> AnalysisCandidateSubmission {
    strict_json::deserialize(&serde_json::to_vec(&json!({
        "contractDigest": digest,
        "rules": [{"name": "learned", "when": {"expression": "true"}, "return": {"value": value}}],
        "provenance": {
            "workspaceId": format!("sha256:{}", "a".repeat(64)),
            "cycleId": cycle, "attemptId": "attempt-1",
            "analysisManifestDigest": format!("sha256:{}", "b".repeat(64))
        }
    })).unwrap()).unwrap()
}

pub async fn c07_namespace(fixture: &impl AuthorityFixture) {
    let first = ContractLifecycle::new(fixture.client());
    let second = ContractLifecycle::new(fixture.independent_client());
    let mut identities = std::collections::BTreeSet::new();
    let mut versions = Vec::new();
    for component in 0..4 {
        let mut contract = contract();
        match component {
            1 => contract.authority.tenant = Some("other-tenant".into()),
            2 => contract.authority.application = Some("other-application".into()),
            3 => contract.authority.environment = Some("other-environment".into()),
            _ => {}
        }
        let resource = ContractResourceId::try_from(&contract).unwrap();
        let version = first.deploy(&resource, &contract).await.unwrap().0;
        // A caller-chosen workspace/cycle cannot collide across resource scopes.
        first
            .submit(
                &crate::Allow,
                &resource,
                &version.contract_digest,
                candidate(&version.contract_digest, "shared-cycle", 400),
            )
            .await
            .unwrap();
        identities.insert(resource.resource_key().unwrap());
        versions.push((resource, version));
    }
    for (resource, expected) in &versions {
        assert_eq!(
            second.get(resource, None).await.unwrap().as_ref(),
            Some(expected)
        );
        assert_eq!(
            second
                .versions(resource, 100, None)
                .await
                .unwrap()
                .unwrap()
                .versions
                .len(),
            1
        );
        assert_eq!(
            second
                .catalog(&resource.scope, 100, None)
                .await
                .unwrap()
                .versions
                .len(),
            1
        );
        for (other, version) in &versions {
            if other != resource {
                assert!(
                    second
                        .get(resource, Some(&version.contract_digest))
                        .await
                        .unwrap()
                        .is_none()
                );
            }
        }
    }
    let mut cursor = None;
    let mut observed = std::collections::BTreeSet::new();
    loop {
        let page = fixture
            .independent_client()
            .list_pending(1, cursor.as_deref())
            .await
            .unwrap();
        for candidate in page.candidates {
            assert!(
                observed.insert(candidate.admission.resource.resource_key().unwrap()),
                "scan cannot repeat resources"
            );
        }
        match page.next_cursor {
            Some(next) => {
                assert!(cursor.as_ref().is_none_or(|previous| previous < &next));
                cursor = Some(next);
            }
            None => break,
        }
    }
    assert_eq!(
        observed, identities,
        "paging must not skip identical names in different scopes"
    );
}

pub async fn c03_publication(fixture: &impl AuthorityFixture) {
    let first = ContractLifecycle::new(fixture.client());
    let second = ContractLifecycle::new(fixture.independent_client());
    let contract = contract();
    let resource = ContractResourceId::try_from(&contract).unwrap();
    let (a, b) = tokio::join!(
        first.deploy(&resource, &contract),
        second.deploy(&resource, &contract),
    );
    let (a, created_a) = a.unwrap();
    let (b, created_b) = b.unwrap();
    assert_ne!(created_a, created_b, "exactly one same-version insertion");
    assert_eq!(a, b, "retry preserves acceptance identity and activation");
    let active = fixture
        .independent_client()
        .get_active_executable(&a.contract_digest)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.executable_digest, a.active_executable_digest);
    assert_eq!(active.state, ExecutableLifecycleState::Active);

    let mut newer = contract.clone();
    newer.result.default = json!(600).into();
    let newer = second.deploy(&resource, &newer).await.unwrap().0;
    assert_eq!(
        first
            .get(&resource, None)
            .await
            .unwrap()
            .unwrap()
            .contract_digest,
        newer.contract_digest
    );
    let redeployed = first.deploy(&resource, &contract).await.unwrap();
    assert!(!redeployed.1);
    assert_eq!(second.get(&resource, None).await.unwrap().unwrap(), a);

    let mut other_owner = contract.clone();
    other_owner.authority.tenant = Some("different-tenant".into());
    assert!(matches!(
        second.deploy(&resource, &other_owner).await,
        Err(ServiceError::ResourceMismatch)
    ));
    let other_resource = ContractResourceId::try_from(&other_owner).unwrap();
    let other = second
        .deploy(&other_resource, &other_owner)
        .await
        .unwrap()
        .0;
    assert_ne!(other.contract_digest, a.contract_digest);
    assert_eq!(first.get(&resource, None).await.unwrap().unwrap(), a);
    assert!(
        first
            .get(&other_resource, Some(&a.contract_digest))
            .await
            .unwrap()
            .is_none()
    );
    let declared = ApplicationObjective {
        declaration: Some("  Improve completion  ".into()),
    };
    assert_eq!(
        first.objective(&resource.scope).await.unwrap().declaration,
        None
    );
    first
        .replace_objective(&resource.scope, declared.clone())
        .await
        .unwrap();
    assert_eq!(second.objective(&resource.scope).await.unwrap(), declared);
    assert_eq!(
        second
            .objective(&other_resource.scope)
            .await
            .unwrap()
            .declaration,
        None
    );
    let catalog = first.catalog(&resource.scope, 100, None).await.unwrap();
    assert_eq!(catalog.versions.len(), 2);
    for accepted in [&a, &newer] {
        assert!(
            catalog
                .versions
                .iter()
                .any(|entry| entry.name == resource.name
                    && entry.contract_digest == accepted.contract_digest
                    && entry.active_executable_digest == accepted.active_executable_digest)
        );
    }
    second
        .replace_objective(&resource.scope, ApplicationObjective { declaration: None })
        .await
        .unwrap();
    assert_eq!(
        first.objective(&resource.scope).await.unwrap().declaration,
        None
    );
    assert_eq!(first.get(&resource, None).await.unwrap().unwrap(), a);
    assert_eq!(
        second
            .catalog(&other_resource.scope, 100, None)
            .await
            .unwrap()
            .versions
            .len(),
        1
    );

    let mut one = contract.clone();
    one.name = "another".into();
    let mut two = one.clone();
    two.result.default = json!(700).into();
    let other_name = ContractResourceId::try_from(&one).unwrap();
    let (left, right) = tokio::join!(
        first.deploy(&other_name, &one),
        second.deploy(&other_name, &two),
    );
    let mut expected = [left.unwrap().0, right.unwrap().0, a, newer];
    expected.sort_by(|a, b| (&a.name, &a.contract_digest).cmp(&(&b.name, &b.contract_digest)));
    let page = first.catalog(&resource.scope, 2, None).await.unwrap();
    let cursor = page.next_cursor.as_deref().unwrap();
    let rest = second
        .catalog(&resource.scope, 2, Some(cursor))
        .await
        .unwrap();
    assert!(rest.next_cursor.is_none());
    let entries = page.versions.iter().chain(&rest.versions);
    assert!(
        entries
            .map(|v| (&v.name, &v.contract_digest, &v.active_executable_digest))
            .eq(expected.iter().map(|v| (
                &v.name,
                &v.contract_digest,
                &v.active_executable_digest
            )))
    );
}

pub async fn c03_atomic_failure(fixture: &impl AuthorityFixture) {
    let lifecycle = ContractLifecycle::new(fixture.client());
    let contract = contract();
    let resource = ContractResourceId::try_from(&contract).unwrap();
    let digest = lifecycle
        .validate(&resource, &contract)
        .await
        .unwrap()
        .contract_digest
        .unwrap();
    fixture.fail_publication(true).await;
    assert!(lifecycle.deploy(&resource, &contract).await.is_err());
    let reader = fixture.independent_client();
    assert!(
        reader
            .get_contract(&resource, &digest)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        reader
            .get_current_contract(&resource)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        reader
            .get_active_executable(&digest)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        reader
            .list_executables(&digest, 200, None, true)
            .await
            .unwrap()
            .executables
            .is_empty()
    );
    fixture.fail_publication(false).await;
    let mut other_owner = contract.clone();
    other_owner.authority.tenant = Some("different-tenant".into());
    let other_resource = ContractResourceId::try_from(&other_owner).unwrap();
    assert!(
        lifecycle
            .deploy(&other_resource, &other_owner)
            .await
            .unwrap()
            .1,
        "failed publication must not reserve a name"
    );
}

pub async fn c04_admission(fixture: &impl AuthorityFixture) {
    let first = ContractLifecycle::new(fixture.client());
    let second = ContractLifecycle::new(fixture.independent_client());
    let contract = contract();
    let resource = ContractResourceId::try_from(&contract).unwrap();
    let version = first.deploy(&resource, &contract).await.unwrap().0;
    let digest = &version.contract_digest;
    let (a, b) = tokio::join!(
        first.submit(
            &crate::Allow,
            &resource,
            digest,
            candidate(digest, "same-cycle", 400)
        ),
        second.submit(
            &crate::Allow,
            &resource,
            digest,
            candidate(digest, "same-cycle", 400)
        ),
    );
    let (a, created_a) = a.unwrap();
    let (b, created_b) = b.unwrap();
    assert_ne!(created_a, created_b);
    assert_eq!(a.executable_digest, b.executable_digest);
    assert_eq!(a.created_at, b.created_at);
    let before = fixture
        .client()
        .list_executables(digest, 200, None, true)
        .await
        .unwrap()
        .executables
        .len();
    assert!(
        second
            .submit(
                &crate::Allow,
                &resource,
                digest,
                candidate(digest, "same-cycle", 450)
            )
            .await
            .is_err()
    );
    assert_eq!(
        fixture
            .client()
            .list_executables(digest, 200, None, true)
            .await
            .unwrap()
            .executables
            .len(),
        before
    );
    let mut newer = contract.clone();
    newer.result.default = json!(600).into();
    let r2 = second.deploy(&resource, &newer).await.unwrap().0;
    let (retry, created) = first
        .submit(
            &Allow,
            &resource,
            digest,
            candidate(digest, "same-cycle", 400),
        )
        .await
        .unwrap();
    assert!(!created);
    assert_eq!(retry.created_at, a.created_at);
    assert_eq!(retry.executable_digest, a.executable_digest);
    assert!(
        first
            .submit(
                &Allow,
                &resource,
                digest,
                candidate(digest, "new-cycle", 450)
            )
            .await
            .unwrap()
            .1
    );
    assert!(matches!(
        first
            .submit(
                &Allow,
                &resource,
                &r2.contract_digest,
                candidate(digest, "same-cycle", 400)
            )
            .await,
        Err(ServiceError::ResourceMismatch)
    ));
    let mut other = contract.clone();
    other.name = "timeout".into();
    let other_resource = ContractResourceId::try_from(&other).unwrap();
    let t1 = second.deploy(&other_resource, &other).await.unwrap().0;
    for (target, version) in [(&resource, &r2), (&other_resource, &t1)] {
        let digest = &version.contract_digest;
        assert!(matches!(
            first
                .submit(&Allow, target, digest, candidate(digest, "same-cycle", 400))
                .await,
            Err(ServiceError::ExecutableStore(
                ExecutableStoreError::AdmissionConflict { .. }
            ))
        ));
        assert!(
            fixture
                .client()
                .list_executables(digest, 10, None, false)
                .await
                .unwrap()
                .executables
                .is_empty()
        );
    }
}

pub async fn c05_activation(fixture: &impl AuthorityFixture) {
    let first = ContractLifecycle::new(fixture.client());
    let second = ContractLifecycle::new(fixture.independent_client());
    let contract = contract();
    let resource = ContractResourceId::try_from(&contract).unwrap();
    let version = first.deploy(&resource, &contract).await.unwrap().0;
    let digest = &version.contract_digest;
    let a = first
        .submit(
            &crate::Allow,
            &resource,
            digest,
            candidate(digest, "cycle-a", 400),
        )
        .await
        .unwrap()
        .0;
    let b = second
        .submit(
            &crate::Allow,
            &resource,
            digest,
            candidate(digest, "cycle-b", 450),
        )
        .await
        .unwrap()
        .0;
    let active = fixture
        .client()
        .get_active_executable(digest)
        .await
        .unwrap()
        .unwrap();
    let request = || DecisionExecutableActivationRequest {
        expected_candidate_state_version: 0,
        expected_active_executable_digest: active.executable_digest.clone(),
        expected_active_state_version: active.state_version,
    };
    let (a_result, b_result) = tokio::join!(
        first.activate(
            &crate::Allow,
            &resource,
            digest,
            &a.executable_digest,
            request()
        ),
        second.activate(
            &crate::Allow,
            &resource,
            digest,
            &b.executable_digest,
            request()
        ),
    );
    assert_ne!(a_result.is_ok(), b_result.is_ok(), "one activation wins");
    let winner = a_result.or(b_result).unwrap();
    let observed = fixture
        .independent_client()
        .get_active_executable(digest)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        observed.executable_digest,
        winner.executable.executable_digest
    );
    assert!(observed.state_version > active.state_version);
    let redeployed = first.deploy(&resource, &contract).await.unwrap().0;
    assert_eq!(
        redeployed.active_executable_digest, observed.executable_digest,
        "redeploy must not reset serving state"
    );
    assert_eq!(redeployed.accepted_at, version.accepted_at);
    assert_eq!(
        second
            .catalog(&resource.scope, 1, None)
            .await
            .unwrap()
            .versions[0]
            .active_executable_digest,
        observed.executable_digest
    );
}

pub async fn c05_exact_targets(fixture: &impl AuthorityFixture) {
    use flaggo_executable_store::{
        AnalysisCandidateResolutionAction as Action, AnalysisCandidateResolutionCommand,
        AnalysisCandidateResolutionOutcome as Outcome, AuthorityError,
    };
    let authority = fixture.client();
    let reader = fixture.independent_client();
    let service = ContractLifecycle::new(authority.clone());
    let mut definition = contract();
    let resource = ContractResourceId::try_from(&definition).unwrap();
    let r1 = service.deploy(&resource, &definition).await.unwrap().0;
    definition.result.default = json!(600).into();
    let r2 = service.deploy(&resource, &definition).await.unwrap().0;
    let submit = async |digest: &str, cycle: &str, value| {
        service
            .submit(&Allow, &resource, digest, candidate(digest, cycle, value))
            .await
            .unwrap()
            .0
    };
    let older = submit(&r1.contract_digest, "r1", 400).await;
    submit(&r2.contract_digest, "r2-backlog", 450).await;
    submit(&r2.contract_digest, "r2", 500).await;
    let first = reader.list_pending(1, None).await.unwrap();
    let second = reader
        .list_pending(1, Some(first.next_cursor.as_deref().unwrap()))
        .await
        .unwrap();
    assert!(second.next_cursor.is_none());
    let mut targets = first
        .candidates
        .into_iter()
        .chain(second.candidates)
        .map(|snapshot| {
            (
                snapshot.admission.contract_digest.clone(),
                AnalysisCandidateResolutionCommand {
                    admission: snapshot.admission,
                    expected_candidate_state_version: snapshot.candidate_state_version,
                    expected_active_executable: snapshot.active_executable,
                    action: Action::Activate,
                },
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let one = targets.remove(&r1.contract_digest).unwrap();
    let mut two = targets.remove(&r2.contract_digest).unwrap();
    two.action = Action::Reject;
    let rejected = authority.resolve(&Allow, &two).await.unwrap();
    assert_eq!(rejected.outcome, Outcome::Rejected);
    assert_eq!(rejected.superseded_candidate_count, 1);
    assert_eq!(
        reader
            .get_active_executable(&r2.contract_digest)
            .await
            .unwrap()
            .unwrap()
            .executable_digest,
        r2.active_executable_digest
    );
    let newer = submit(&r2.contract_digest, "r2-next", 550).await;
    let pending = reader.list_pending(10, None).await.unwrap();
    assert_eq!(pending.candidates.len(), 2);
    let selected = pending
        .candidates
        .into_iter()
        .find(|s| s.admission.contract_digest == r2.contract_digest)
        .unwrap();
    two.admission = selected.admission;
    two.action = Action::Activate;
    assert_eq!(
        authority.resolve(&Allow, &two).await.unwrap().outcome,
        Outcome::Activated
    );
    assert_eq!(
        reader
            .get_active_executable(&r1.contract_digest)
            .await
            .unwrap()
            .unwrap()
            .executable_digest,
        r1.active_executable_digest
    );

    struct Revoked;
    #[async_trait]
    impl CandidateAuthorizer for Revoked {
        async fn authorize(
            &self,
            _: &ContractResourceId,
            operation: CandidateOperation,
        ) -> Result<(), CandidateAccessError> {
            assert_eq!(operation, CandidateOperation::Activate);
            Err(CandidateAccessError::Forbidden)
        }
    }
    assert!(matches!(
        authority.resolve(&Revoked, &one).await,
        Err(AuthorityError::Executable(ExecutableStoreError::Access(
            CandidateAccessError::Forbidden
        )))
    ));
    assert_eq!(
        reader
            .get_active_executable(&r1.contract_digest)
            .await
            .unwrap()
            .unwrap()
            .executable_digest,
        r1.active_executable_digest
    );
    assert_eq!(
        authority.resolve(&Allow, &one).await.unwrap().outcome,
        Outcome::Activated
    );
    for result in [&older, &newer] {
        assert_eq!(
            reader
                .get_active_executable(&result.contract_digest)
                .await
                .unwrap()
                .unwrap()
                .executable_digest,
            result.executable_digest
        );
    }

    definition.name = "timeout".into();
    let shared = ContractResourceId::try_from(&definition).unwrap();
    let t1 = service.deploy(&shared, &definition).await.unwrap().0;
    let digest = &t1.contract_digest;
    let admitted = service
        .submit(&Allow, &shared, digest, candidate(digest, "shared", 350))
        .await
        .unwrap()
        .0;
    flaggo_contract_application::worker::ActivationWorker::new(service.clone(), Arc::new(Allow))
        .run_once()
        .await
        .unwrap();
    let release_b = service.deploy(&shared, &definition).await.unwrap().0;
    assert_eq!(release_b.contract_digest, *digest);
    for client in [authority, reader] {
        assert_eq!(
            client
                .get_active_executable(digest)
                .await
                .unwrap()
                .unwrap()
                .executable_digest,
            admitted.executable_digest
        );
    }
}
