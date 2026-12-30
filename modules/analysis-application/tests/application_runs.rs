//! Deterministic staged scenarios. No local workspace, model or running service.

use chrono::{DateTime, TimeDelta, Utc};
use flaggo_analysis_application::runs::{
    AdmissionFailure, CandidateAdmission, RunPlan, Schedule, can_target, reconcile,
};
use flaggo_analysis_domain::{
    AnalysisAuthority, AnalysisContractIdentity, AnalysisError,
    runs::{
        AdmissionReceipt, Assessment, Interpretation, Judgment, Lifecycle, Measure, NextStep,
        ObjectiveOrigin, RoundAttempt, RoundId, RoundReport, RunEnd, RunId, ServingVersion,
        TargetedProposal, VersionObservation, WorkingObjective,
    },
};
use flaggo_analysis_workspace::runs::{
    ApplicationClaim, FinishedRun, OpenRun, ProposalManifest, RoundTransition, RunProgress,
    RunSlot, SealedProposal,
};
use serde_json::{Value, json};
use std::{collections::VecDeque, sync::Mutex};

macro_rules! management {
    ($case:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../contracts/fixtures/management-v5/",
            $case,
            ".json"
        )))
        .unwrap()
    };
}

fn rollout() -> Value {
    serde_json::from_str(include_str!(
        "../../../contracts/fixtures/telemetry-v2/application.json"
    ))
    .unwrap()
}

fn scope() -> AnalysisAuthority {
    serde_json::from_value(rollout()["authority"].clone()).unwrap()
}

fn hour(n: i64) -> DateTime<Utc> {
    let epoch = rollout()["activity"]["epochUnixNano"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    DateTime::from_timestamp_nanos(epoch) + TimeDelta::hours(n)
}

fn run() -> OpenRun {
    OpenRun {
        round: RoundId {
            run: RunId {
                scope: scope(),
                workspace_id:
                    management!("admit-r1")["request"]["body"]["provenance"]["workspaceId"]
                        .as_str()
                        .unwrap()
                        .into(),
                run_id: "run-1".into(),
            },
            number: 1.try_into().unwrap(),
        },
        ready_at: hour(0),
        deadline: hour(2),
        remaining_attempts: 3,
    }
}

fn version(alias: &str, seen: i64) -> VersionObservation {
    let corpus = rollout();
    let target = &corpus["targets"][alias];
    let catalog = management!("catalog");
    let entry = catalog["expected"]["body"]["versions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["contractDigest"] == target["contractDigest"])
        .unwrap();
    VersionObservation {
        serving: ServingVersion {
            target: AnalysisContractIdentity {
                scope: scope(),
                name: entry["name"].as_str().unwrap().into(),
                digest: entry["contractDigest"].as_str().unwrap().into(),
            },
            active_executable_digest: entry["activeExecutableDigest"].as_str().unwrap().into(),
        },
        last_seen: Some(hour(seen)),
        observed_releases: corpus["releases"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, targets)| targets.as_array().unwrap().contains(&json!(alias)))
            .map(|(release, _)| release.clone())
            .collect(),
    }
}

fn schedule() -> Schedule {
    Schedule {
        cadence: TimeDelta::hours(1),
        minimum_delay: TimeDelta::minutes(1),
        default_delay: TimeDelta::minutes(5),
        maximum_delay: TimeDelta::minutes(30),
    }
}

#[test]
fn observation_wait_resumes_the_same_run_and_cannot_spend_the_next_runs_budget() {
    let policy = schedule();
    let mut open = run();
    let observe = |delay| NextStep::Observe {
        delay,
        expected_evidence: "Completion windows for the next cohort have closed".into(),
    };
    for (delay, minutes) in [(None, 5), (Some(TimeDelta::minutes(12)), 12)] {
        let at = hour(0) + TimeDelta::minutes(minutes);
        assert_eq!(
            policy.after_round(&open, &observe(delay), hour(0)).unwrap(),
            RoundTransition::WaitUntil(at)
        );
        open.ready_at = at;
        let slot = RunSlot::Open(open.clone());
        assert_eq!(policy.plan(&slot, hour(0)).unwrap(), RunPlan::WaitUntil(at));
        assert_eq!(policy.plan(&slot, at).unwrap(), RunPlan::Resume);
    }
    for minutes in [0, 31] {
        assert!(
            policy
                .after_round(&open, &observe(Some(TimeDelta::minutes(minutes))), hour(0))
                .is_err()
        );
    }
    assert_eq!(
        policy
            .after_round(&open, &NextStep::Conclude, hour(1))
            .unwrap(),
        RoundTransition::End(RunEnd::Concluded)
    );
    assert_eq!(
        policy
            .after_round(&open, &observe(None), open.deadline - policy.default_delay)
            .unwrap(),
        RoundTransition::End(RunEnd::BudgetExhausted)
    );
    open.remaining_attempts = 0;
    assert_eq!(
        policy.plan(&RunSlot::Open(open.clone()), hour(1)).unwrap(),
        RunPlan::End(RunEnd::BudgetExhausted)
    );
    let idle = RunSlot::Idle {
        last: Some(FinishedRun {
            run: open.round.run,
            reason: RunEnd::Concluded,
            at: hour(1),
        }),
    };
    assert_eq!(
        policy.plan(&idle, hour(1)).unwrap(),
        RunPlan::WaitUntil(hour(2))
    );
    assert_eq!(policy.plan(&idle, hour(2)).unwrap(), RunPlan::Start);
}

#[test]
fn successful_intent_reads_establish_or_revise_the_objective_but_failed_reads_do_not() {
    let measure = |quantity: &str, unit: &str| Measure {
        population: "interactive logical requests".into(),
        quantity: quantity.into(),
        unit: unit.into(),
        denominator: Some("eligible requests past their completion deadline".into()),
        window: "last complete hour, grouped by release".into(),
    };
    let inference = Interpretation {
        beneficiary: "interactive callers".into(),
        desired_outcome: "abandonment".into(),
        direction: "decrease".into(),
        horizon: "request lifetime".into(),
        measures: vec![measure("abandoned", "fraction")],
        guardrails: vec![measure("successful", "fraction")],
        assumptions: vec!["a disconnect represents abandonment".into()],
        unknowns: vec!["whether retries caused disconnects".into()],
        observation_refs: vec!["trace-study-1".into()],
        rationale: "Disconnects coincide with retry bursts".into(),
    };
    let absent = serde_json::from_value(
        management!("objective-absent")["expected"]["body"]["declaration"].clone(),
    )
    .unwrap();
    let inferred = WorkingObjective::revise(None, Ok(absent), inference.clone()).unwrap();
    assert_eq!(inferred.origin, ObjectiveOrigin::Inferred);
    let declaration = management!("objective-read")["expected"]["body"]["declaration"]
        .as_str()
        .unwrap()
        .to_owned();
    let declared = WorkingObjective::revise(
        Some(&inferred),
        Ok(Some(declaration.clone())),
        Interpretation {
            desired_outcome: "completion".into(),
            direction: "increase".into(),
            measures: vec![measure("successful", "fraction")],
            guardrails: vec![measure("downstream attempts", "attempts/request")],
            rationale: "Count each logical request once".into(),
            ..inference.clone()
        },
    )
    .unwrap();
    assert_eq!(declared.origin, ObjectiveOrigin::Declared(declaration));
    assert_eq!(declared.revision, 2);
    let failed = Err(AnalysisError::Contract("objective read denied".into()));
    assert!(WorkingObjective::revise(Some(&declared), failed, inference.clone()).is_err());
    let cleared = WorkingObjective::revise(Some(&declared), Ok(None), inference).unwrap();
    assert_eq!(cleared.origin, ObjectiveOrigin::Inferred);
    assert_eq!(cleared.revision, 3);
}

#[test]
fn only_new_proposals_pause_until_a_quiet_version_returns() {
    let mut r1 = version("R1", 0);
    let r2 = version("R2", 23);
    let target = r1.serving.target.clone();
    let eligible = |versions: &[VersionObservation], at| {
        can_target(&scope(), &target, Ok(versions), at).unwrap()
    };
    assert!(eligible(std::slice::from_ref(&r1), hour(0)));
    assert!(eligible(&[r1.clone(), r2.clone()], hour(23)));
    assert!(!eligible(&[r1.clone(), r2.clone()], hour(24)));
    assert!(!eligible(std::slice::from_ref(&r2), hour(24)));
    assert!(!eligible(std::slice::from_ref(&r1), hour(-1)));
    r1.last_seen = None;
    assert!(!eligible(std::slice::from_ref(&r1), hour(0)));
    assert!(
        can_target(
            &scope(),
            &target,
            Err(AnalysisError::Evidence("timeout".into())),
            hour(24)
        )
        .is_err()
    );
    r1.last_seen = Some(hour(25));
    assert!(eligible(&[r1.clone(), r2.clone()], hour(25)));
}

fn prediction() -> RoundReport {
    RoundReport {
        assessment: Assessment {
            judgment: Judgment::InsufficientEvidence,
            versions: vec![version("R1", 0)],
            observation_refs: vec!["query-1".into()],
            measurements: vec!["no linked outcomes".into()],
            rationale: "Receipt is not use".into(),
            uncertainty: "Unknown whether the application applied R1".into(),
            expected_effect: "Fewer retries may lower abandonment on A".into(),
        },
        next: NextStep::Observe {
            delay: None,
            expected_evidence: "Linked outcomes".into(),
        },
    }
}

#[test]
fn a_catalog_change_mid_round_is_context_not_a_restart() {
    let open = run();
    let attempt = RoundAttempt {
        round: open.round.clone(),
        attempt_id: "attempt-1".into(),
    };
    let mut progress = RunProgress {
        slot: RunSlot::Open(open.clone()),
        latest_report: None,
    };
    let mut report = prediction();
    report.assessment.versions.push(version("R2", 1));
    let transition = schedule()
        .after_round(&open, &report.next, hour(1))
        .unwrap();
    progress
        .commit_round(attempt.clone(), report.clone(), transition, hour(1))
        .unwrap();
    let RunSlot::Open(next) = progress.slot else {
        panic!("unexpected termination")
    };
    assert_eq!(next.round.run, attempt.round.run);
    assert_eq!(next.deadline, open.deadline);
    assert_eq!(progress.latest_report, Some((attempt, report)));
}

#[test]
fn a_fresh_run_recovers_the_prediction_after_each_terminal_path() {
    let policy = schedule();
    let first = run();
    let claim = ApplicationClaim {
        scope: scope(),
        workspace_id: first.round.run.workspace_id.clone(),
        epoch: 1,
    };
    for reason in [
        RunEnd::Concluded,
        RunEnd::BudgetExhausted,
        RunEnd::Interrupted,
    ] {
        let mut progress = RunProgress {
            slot: RunSlot::Idle { last: None },
            latest_report: None,
        };
        progress.open(&claim, first.clone()).unwrap();
        assert!(progress.open(&claim, first.clone()).is_err());
        let attempt = RoundAttempt {
            round: first.round.clone(),
            attempt_id: "attempt-1".into(),
        };
        let mut report = prediction();
        if reason == RunEnd::Concluded {
            report.next = NextStep::Conclude;
            report.assessment.judgment = Judgment::Retain;
        }
        let transition = policy.after_round(&first, &report.next, hour(0)).unwrap();
        progress
            .commit_round(attempt.clone(), report.clone(), transition, hour(0))
            .unwrap();
        if reason != RunEnd::Concluded {
            let RunSlot::Open(next) = &progress.slot else {
                panic!("expected another round")
            };
            assert_eq!(next.round.run, first.round.run);
            assert_eq!(next.round.number.get(), 2);
            assert_eq!(
                policy.plan(&progress.slot, next.ready_at).unwrap(),
                RunPlan::Resume
            );
            assert!(
                progress
                    .commit_round(
                        attempt.clone(),
                        report.clone(),
                        RoundTransition::End(RunEnd::Concluded),
                        hour(1)
                    )
                    .is_err()
            );
            if reason == RunEnd::BudgetExhausted {
                assert_eq!(
                    policy.plan(&progress.slot, first.deadline).unwrap(),
                    RunPlan::End(reason)
                );
            }
            let at = if reason == RunEnd::Interrupted {
                hour(1)
            } else {
                first.deadline
            };
            progress.end(&first.round.run, reason, at).unwrap();
        }

        let checkpoint = serde_json::to_vec(&progress).unwrap();
        let mut recovered: RunProgress = serde_json::from_slice(&checkpoint).unwrap();
        let RunSlot::Idle { last: Some(last) } = &recovered.slot else {
            panic!("expected finished run")
        };
        assert_eq!(last.reason, reason);
        assert_eq!(
            policy.plan(&recovered.slot, hour(3)).unwrap(),
            RunPlan::Start
        );
        let replacement = ApplicationClaim {
            epoch: 2,
            ..claim.clone()
        };
        let mut fresh = run();
        assert!(recovered.open(&replacement, fresh.clone()).is_err());
        fresh.round.run.run_id = "run-2".into();
        fresh.ready_at = hour(3);
        fresh.deadline = hour(5);
        recovered.open(&replacement, fresh).unwrap();
        let (source, prior) = recovered.latest_report.unwrap();
        assert_eq!(source, attempt);
        assert_eq!(prior, report);
        let catalog = [version("R2", 3), version("R1", 0)];
        assert_eq!(prior.assessment.versions, catalog[1..]);
        assert!(
            can_target(
                &scope(),
                &prior.assessment.versions[0].serving.target,
                Ok(&catalog),
                hour(3)
            )
            .unwrap()
        );
    }
}

struct ScriptedAdmission {
    expected: Value,
    responses: Mutex<VecDeque<Result<AdmissionReceipt, AdmissionFailure>>>,
}

#[async_trait::async_trait]
impl CandidateAdmission for ScriptedAdmission {
    async fn submit(&self, sealed: &SealedProposal) -> Result<AdmissionReceipt, AdmissionFailure> {
        assert_eq!(sealed.target(), &version("R1", 0).serving.target);
        assert_eq!(
            serde_json::to_value(sealed.request()).unwrap(),
            self.expected
        );
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected resubmission")
    }
}

#[tokio::test]
async fn a_new_owner_can_only_reconcile_the_original_r1_submission() {
    let fixture = management!("admit-r1");
    let body = &fixture["request"]["body"];
    let r1 = version("R1", 0);
    let original = RoundAttempt {
        round: run().round,
        attempt_id: "attempt-1".into(),
    };
    let old = ApplicationClaim {
        scope: scope(),
        workspace_id: original.round.run.workspace_id.clone(),
        epoch: 1,
    };
    let current = ApplicationClaim {
        epoch: 2,
        ..old.clone()
    };
    assert!(old.require_current(Some(&current)).is_err());
    assert!(current.require_current(None).is_err());
    current.require_current(Some(&current)).unwrap();
    let mut manifest = ProposalManifest {
        original,
        proposal_id: "cycle-7".into(),
        proposal: TargetedProposal {
            target: r1.serving.target.clone(),
            rules: serde_json::from_value(body["rules"].clone()).unwrap(),
        },
        objective_revision: 2,
        versions: vec![r1],
        queries: vec![flaggo_analysis_workspace::runs::SavedQuery {
            queried_at: hour(0),
            dataset_digest: flaggo_analysis_workspace::sha256_digest(b"query-1 results"),
        }],
        artifact_digests: vec![],
    };
    let bytes = serde_json::to_vec(&manifest).unwrap();
    let sealed = SealedProposal::from_manifest(&bytes).unwrap();
    let digest = sealed.request().provenance.analysis_manifest_digest;
    let mut expected = management!("replay-r1")["request"]["body"].clone();
    expected["provenance"]["analysisManifestDigest"] = json!(digest);
    let receipt: AdmissionReceipt =
        serde_json::from_value(management!("replay-r1")["expected"]["body"].clone()).unwrap();
    let admission = ScriptedAdmission {
        expected,
        responses: Mutex::new(VecDeque::from([
            Err(AdmissionFailure::Uncertain("lost acknowledgement".into())),
            Err(AdmissionFailure::Denied),
            Ok(receipt),
        ])),
    };
    assert!(matches!(
        reconcile(&admission, &sealed, None).await,
        Err(AdmissionFailure::Uncertain(_))
    ));
    let restored = SealedProposal::restore(&current, &bytes, &digest).unwrap();
    let catalog = [version("R1", 0), version("R2", 23)];
    assert!(!can_target(&scope(), restored.target(), Ok(&catalog), hour(24)).unwrap());
    assert!(matches!(
        reconcile(&admission, &restored, None).await,
        Err(AdmissionFailure::Denied)
    ));
    let record = reconcile(&admission, &restored, None).await.unwrap();
    assert_eq!(record.receipt.lifecycle_state, Lifecycle::Active);
    assert!(!record.receipt.created);
    assert_eq!(
        reconcile(&admission, &restored, Some(record.clone()))
            .await
            .unwrap(),
        record
    );
    let mut wrong = record;
    wrong.manifest_digest = "different proposal for R1".into();
    assert!(matches!(
        reconcile(&admission, &restored, Some(wrong)).await,
        Err(AdmissionFailure::Conflict(_))
    ));
    let other: AdmissionReceipt =
        serde_json::from_value(management!("admit-r2")["expected"]["body"].clone()).unwrap();
    assert!(restored.bind_receipt(other).is_err());
    let mut foreign = current.clone();
    foreign.scope.environment = "prod".into();
    assert!(SealedProposal::restore(&foreign, &bytes, &digest).is_err());
    manifest.proposal.target = version("R2", 1).serving.target;
    assert!(SealedProposal::from_manifest(&serde_json::to_vec(&manifest).unwrap()).is_err());
    manifest.versions.push(version("R2", 1));
    assert!(
        SealedProposal::restore(&current, &serde_json::to_vec(&manifest).unwrap(), &digest)
            .is_err()
    );
}
