//! Run with a fresh store. Each client must independently open the same storage.
use std::sync::Arc;

use chrono::{DateTime, TimeDelta};
use flaggo_analysis_domain::{
    AnalysisAuthority, AnalysisContractIdentity, AnalysisError,
    runs::{
        AdmissionReceipt, Assessment, Interpretation, Judgment, Measure, NextStep, RoundAttempt,
        RoundId, RoundReport, RunEnd, RunId, ServingVersion, TargetedProposal, VersionObservation,
        WorkingObjective,
    },
};
use flaggo_analysis_workspace::{
    runs::{
        ApplicationClaim, ApplicationWorkspaces, CellExecution, CellReservation, OpenRun,
        ProposalManifest, RoundTransition, RunSlot, SavedQuery,
    },
    sha256_digest,
};

pub trait ApplicationFixture {
    fn client(&self) -> Arc<dyn ApplicationWorkspaces>;
}

fn scope() -> AnalysisAuthority {
    AnalysisAuthority::new("local".into(), "sender".into(), "test".into()).unwrap()
}

fn run(claim: &ApplicationClaim, id: &str) -> OpenRun {
    OpenRun {
        round: RoundId {
            run: RunId {
                scope: claim.scope.clone(),
                workspace_id: claim.workspace_id.clone(),
                run_id: id.into(),
            },
            number: 1.try_into().unwrap(),
        },
        observation_started_at: None,
        ready_at: DateTime::UNIX_EPOCH,
        deadline: DateTime::UNIX_EPOCH + TimeDelta::hours(2),
        remaining_attempts: 2,
    }
}

fn attempt(run: &OpenRun, id: &str) -> RoundAttempt {
    RoundAttempt {
        round: run.round.clone(),
        attempt_id: id.into(),
    }
}

pub async fn fenced_attempts(fixture: &impl ApplicationFixture) {
    let first = fixture.client().claim(&scope()).await.unwrap();
    assert!(matches!(
        fixture.client().claim(&scope()).await,
        Err(AnalysisError::WorkspaceBusy(_))
    ));
    let open = run(first.claim(), "run");
    first.open(open.clone()).await.unwrap();
    let original = attempt(&open, "lost");
    let charged = first.reserve_attempt(&original).await.unwrap();
    assert_eq!(charged.remaining_attempts, 1);
    let files = first.filesystem(&original).await.unwrap();
    let path = "/workspace/analysis/notes";
    files.write_text(path, "retain").await.unwrap();
    let source = first.put_artifact(&original, b"print(1)").await.unwrap();
    let cell = CellExecution {
        attempt: original.clone(),
        execution_id: "python".into(),
        source_digest: source.clone(),
    };
    assert_eq!(
        first.reserve_cell(&cell).await.unwrap(),
        CellReservation::Granted
    );
    let done = CellExecution {
        execution_id: "done".into(),
        ..cell.clone()
    };
    first.reserve_cell(&done).await.unwrap();
    let result = first.put_artifact(&original, b"1").await.unwrap();
    first.complete_cell(&done, &result).await.unwrap();
    assert!(first.complete_cell(&done, &source).await.is_err());
    let claim = first.claim().clone();
    drop(first);

    let next = fixture.client().claim(&scope()).await.unwrap();
    assert!(next.claim().epoch > claim.epoch);
    assert_eq!(next.progress().await.unwrap().slot, RunSlot::Open(charged));
    assert!(files.write_text(path, "stale").await.is_err());
    assert!(next.reserve_attempt(&original).await.is_err());
    assert!(next.filesystem(&original).await.is_err());
    assert_eq!(
        next.reserve_cell(&cell).await.unwrap(),
        CellReservation::Uncertain
    );
    assert!(next.complete_cell(&cell, &result).await.is_err());
    assert_eq!(
        next.reserve_cell(&done).await.unwrap(),
        CellReservation::Completed {
            result_digest: result.clone()
        }
    );
    assert_eq!(next.read_artifact(&result).await.unwrap(), b"1");
    let retry = attempt(&open, "retry");
    assert_eq!(
        next.reserve_attempt(&retry)
            .await
            .unwrap()
            .remaining_attempts,
        0
    );
    assert!(
        next.reserve_cell(&CellExecution {
            attempt: retry.clone(),
            ..cell
        })
        .await
        .is_err()
    );
    let fresh = next.filesystem(&retry).await.unwrap();
    assert_eq!(fresh.read_text(path).await.unwrap(), "retain");
    next.record_failure(&retry, "interrupted").await.unwrap();
    assert!(fresh.write_text(path, "late").await.is_err());
    assert!(
        next.reserve_attempt(&attempt(&open, "extra"))
            .await
            .is_err()
    );
    next.end_without_report(&open.round.run, RunEnd::BudgetExhausted, open.ready_at)
        .await
        .unwrap();
    next.release().await.unwrap();
    let replacement = fixture.client().claim(&scope()).await.unwrap();
    assert!(next.open(run(next.claim(), "stale")).await.is_err());
    assert!(
        matches!(replacement.progress().await.unwrap().slot, RunSlot::Idle { last: Some(last) } if last.reason == RunEnd::BudgetExhausted)
    );
}

fn objective() -> WorkingObjective {
    WorkingObjective::revise(
        None,
        Ok(None),
        Interpretation {
            beneficiary: "sender".into(),
            desired_outcome: "reliable delivery".into(),
            direction: "increase".into(),
            horizon: "1h".into(),
            measures: vec![Measure {
                population: "sender requests".into(),
                quantity: "successful deliveries".into(),
                unit: "fraction".into(),
                denominator: Some("completed requests".into()),
                window: "last hour".into(),
            }],
            guardrails: vec![],
            assumptions: vec!["comparable load".into()],
            unknowns: vec!["missing receipts".into()],
            observation_refs: vec!["trace-1".into()],
            rationale: "observed retries".into(),
        },
    )
    .unwrap()
}

pub async fn rollout_recovery(fixture: &impl ApplicationFixture) {
    let first = fixture.client().claim(&scope()).await.unwrap();
    let open = run(first.claim(), "rollout");
    first.open(open.clone()).await.unwrap();
    let original = attempt(&open, "attempt-1");
    first.reserve_attempt(&original).await.unwrap();
    first
        .record_revision(&original, &objective())
        .await
        .unwrap();
    let dataset = first
        .put_artifact(&original, b"observations")
        .await
        .unwrap();
    let case: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../contracts/fixtures/management-v5/admit-r1.json"
    ))
    .unwrap();
    let receipt: AdmissionReceipt =
        serde_json::from_value(case["expected"]["body"].clone()).unwrap();
    let r1 = VersionObservation {
        serving: ServingVersion {
            target: AnalysisContractIdentity {
                scope: scope(),
                name: receipt.contract_name.clone(),
                digest: receipt.contract_digest.clone(),
            },
            active_executable_digest: sha256_digest(b"original"),
        },
        last_seen: Some(open.ready_at),
        observed_releases: vec!["A".into()],
        observed_releases_truncated: false,
    };
    let mut manifest = ProposalManifest {
        original: original.clone(),
        proposal_id: "p1".into(),
        proposal: TargetedProposal {
            target: r1.serving.target.clone(),
            rules: serde_json::from_value(case["request"]["body"]["rules"].clone()).unwrap(),
        },
        objective_revision: 2,
        versions: vec![r1.clone()],
        queries: vec![SavedQuery {
            queried_at: open.ready_at,
            dataset_digest: dataset.clone(),
        }],
        artifact_digests: vec![],
    };
    assert!(first.seal(&manifest).await.is_err());
    manifest.objective_revision = 1;
    manifest.artifact_digests.push(sha256_digest(b"missing"));
    assert!(first.seal(&manifest).await.is_err());
    manifest.artifact_digests.clear();
    manifest.queries[0].dataset_digest = sha256_digest(b"missing");
    assert!(first.seal(&manifest).await.is_err());
    manifest.queries[0].dataset_digest = dataset.clone();
    let seal = first.seal(&manifest).await.unwrap();
    assert_eq!(first.seal(&manifest).await.unwrap(), seal);
    let request = serde_json::to_vec(&seal.request()).unwrap();
    let mut r2 = r1.clone();
    r2.serving.target.digest = sha256_digest(b"R2");
    r2.serving.active_executable_digest = sha256_digest(b"activated");
    r2.observed_releases = vec!["B".into()];
    manifest.versions.push(r2.clone());
    manifest.proposal.target = r2.serving.target.clone();
    assert!(first.seal(&manifest).await.is_err());
    manifest.proposal_id = "p2".into();
    let other = first.seal(&manifest).await.unwrap();
    first.record_rejection(&other, "invalid").await.unwrap();
    assert!(first.record_rejection(&other, "different").await.is_err());
    assert_eq!(first.pending().await.unwrap(), std::slice::from_ref(&seal));
    let mut report = RoundReport {
        assessment: Assessment {
            judgment: Judgment::Investigate,
            versions: manifest.versions.clone(),
            observation_refs: vec![dataset.clone()],
            measurements: vec![],
            rationale: "rollout".into(),
            uncertainty: "exposure".into(),
            expected_effect: "fewer retries".into(),
        },
        next: NextStep::Observe {
            delay: None,
            expected_evidence: "receipts".into(),
        },
    };
    let due = open.ready_at + TimeDelta::hours(1);
    let mut foreign = report.clone();
    foreign.assessment.versions[0].serving.target.scope.tenant = "foreign".into();
    assert!(
        first
            .commit_round(
                &original,
                &foreign,
                RoundTransition::WaitUntil(due),
                open.ready_at
            )
            .await
            .is_err()
    );
    assert!(first.report(None).await.unwrap().is_none());
    first
        .commit_round(
            &original,
            &report,
            RoundTransition::WaitUntil(due),
            open.ready_at,
        )
        .await
        .unwrap();
    let checkpoint = first.progress().await.unwrap();
    first.release().await.unwrap();
    let second = fixture.client().claim(&scope()).await.unwrap();
    assert_eq!(second.progress().await.unwrap(), checkpoint);
    assert_eq!(second.objective().await.unwrap(), Some(objective()));
    let RunSlot::Open(wait) = checkpoint.slot else {
        panic!("lost open run")
    };
    assert_eq!(wait.ready_at, due);
    assert_eq!(wait.observation_started_at, Some(open.ready_at));
    assert_eq!(wait.round.number.get(), 2);
    let later = attempt(&wait, "attempt-2");
    second.reserve_attempt(&later).await.unwrap();
    assert!(
        second
            .record_revision(&original, &objective())
            .await
            .is_err()
    );
    let revised = WorkingObjective::revise(
        Some(&objective()),
        Ok(Some("Improve delivery".into())),
        objective().interpretation,
    )
    .unwrap();
    second.record_revision(&later, &revised).await.unwrap();
    let prior = second.report(None).await.unwrap().unwrap();
    assert_eq!(prior.report, report);
    report.next = NextStep::Conclude;
    report.assessment.versions = vec![r2.clone()];
    second
        .commit_round(
            &later,
            &report,
            RoundTransition::End(RunEnd::Concluded),
            due,
        )
        .await
        .unwrap();
    drop(second);

    let current = fixture.client().claim(&scope()).await.unwrap();
    let next = run(current.claim(), "next");
    current.open(next.clone()).await.unwrap();
    assert_eq!(current.objective().await.unwrap(), Some(revised));
    assert_eq!(
        current.report(None).await.unwrap().unwrap().previous,
        Some(original.clone())
    );
    assert_eq!(current.report(Some(&original)).await.unwrap(), Some(prior));
    let new_attempt = attempt(&next, "new");
    assert!(current.report(Some(&new_attempt)).await.unwrap().is_none());
    current.reserve_attempt(&new_attempt).await.unwrap();
    current
        .commit_round(
            &new_attempt,
            &report,
            RoundTransition::End(RunEnd::Concluded),
            next.ready_at,
        )
        .await
        .unwrap();
    assert_eq!(
        current.report(None).await.unwrap().unwrap().previous,
        Some(later)
    );
    let pending = current.pending().await.unwrap();
    assert_eq!(pending.len(), 1);
    let recovered = &pending[0];
    assert_eq!(serde_json::to_vec(&recovered.request()).unwrap(), request);
    assert_eq!(recovered.target(), &r1.serving.target);
    assert_eq!(recovered.manifest().objective_revision, 1);
    let mut record = recovered.bind_receipt(receipt).unwrap();
    assert!(first.record_receipt(&seal, &record).await.is_err());
    let mut wrong = record.clone();
    wrong.receipt.contract_digest = r2.serving.target.digest;
    assert!(current.record_receipt(recovered, &wrong).await.is_err());
    assert_eq!(current.pending().await.unwrap(), pending);
    current.record_receipt(recovered, &record).await.unwrap();
    current.record_receipt(recovered, &record).await.unwrap();
    assert!(
        current
            .record_rejection(recovered, "refused")
            .await
            .is_err()
    );
    record.receipt.created = false;
    assert!(current.record_receipt(recovered, &record).await.is_err());
    drop(current);
    let restored = fixture.client().claim(&scope()).await.unwrap();
    assert!(restored.pending().await.unwrap().is_empty());
    assert!(
        restored
            .admission("p1")
            .await
            .unwrap()
            .unwrap()
            .receipt
            .created
    );

    for other in [
        AnalysisAuthority {
            tenant: "another".into(),
            ..scope()
        },
        AnalysisAuthority {
            application: "another".into(),
            ..scope()
        },
        AnalysisAuthority {
            environment: "prod".into(),
            ..scope()
        },
    ] {
        let separate = fixture.client().claim(&other).await.unwrap();
        assert_ne!(separate.claim().workspace_id, restored.claim().workspace_id);
        assert!(separate.report(Some(&original)).await.is_err());
        assert!(separate.report(None).await.unwrap().is_none());
        assert!(separate.objective().await.unwrap().is_none());
        assert!(separate.read_artifact(&dataset).await.is_err());
        assert!(separate.admission("p1").await.unwrap().is_none());
        assert!(
            separate
                .record_rejection(recovered, "foreign")
                .await
                .is_err()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flaggo_analysis_workspace::LocalWorkspaceProvider;

    struct Local(tempfile::TempDir);
    impl ApplicationFixture for Local {
        fn client(&self) -> Arc<dyn ApplicationWorkspaces> {
            Arc::new(LocalWorkspaceProvider::new(self.0.path()).unwrap())
        }
    }

    #[tokio::test]
    async fn local_attempts() {
        fenced_attempts(&Local(tempfile::tempdir().unwrap())).await;
    }

    #[tokio::test]
    async fn local_rollout() {
        rollout_recovery(&Local(tempfile::tempdir().unwrap())).await;
    }
}
