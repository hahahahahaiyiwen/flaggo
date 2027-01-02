use super::*;

pub(super) const OUTCOMES: &str = "SELECT observation_id, json_extract(payload_json, '$.result') AS result FROM observations WHERE signal_name = 'request.completed'";

#[derive(Clone, Copy)]
enum Step {
    Abstain,
    SkipInterpretation,
    Infer,
    InterpretDeclaration,
    UnsupportedChange,
    Propose,
    FollowUp,
}

#[async_trait]
impl Analyst for Step {
    async fn start_session(&self, _: &RunId) -> Result<Box<dyn AnalystSession>, AnalysisError> {
        Ok(Box::new(*self))
    }
}

#[async_trait]
impl AnalystSession for Step {
    async fn analyze(
        &mut self,
        turn: Turn,
        _: Arc<dyn WorkspaceFileSystem>,
        tools: Arc<dyn AnalystTools>,
    ) -> Result<RoundReport, AnalysisError> {
        let mut report = prediction();
        report.next = NextStep::Conclude;
        let assessment = &mut report.assessment;
        assessment.versions = turn.versions;
        assessment.expected_effect = "No policy change".into();
        let current = tools.objective().await?;
        let proposal = r1_manifest().proposal;
        assert_eq!(
            tools.describe().await?["sources"][0]["signalName"],
            "request.completed"
        );
        let data = tools.query(OUTCOMES).await?;
        let rows = data["rows"].as_array().unwrap();
        assessment.observation_refs = rows
            .iter()
            .map(|r| r["observation_id"]["value"].as_str().unwrap().into())
            .collect();
        assessment.measurements = rows
            .iter()
            .map(|r| r["result"]["value"].as_str().unwrap().into())
            .collect();
        match self {
            Step::Abstain => {
                assert!(current.is_none());
                assert!(rows.is_empty());
                tools.get_policy(&proposal.target).await?;
                assert!(tools.propose_executable(proposal).await.is_err());
                assessment.uncertainty = "Need completed requests linked to applied retries".into();
            }
            Step::SkipInterpretation => {
                if turn.declaration.is_none() {
                    assessment.judgment = Judgment::Retain;
                }
            }
            Step::Infer => {
                assert!(current.is_none());
                tools.get_policy(&additional("T1").serving.target).await?;
                tools.get_policy(&proposal.target).await?;
                let mut goal = interpretation();
                goal.observation_refs = assessment.observation_refs.clone();
                let inferred = tools.revise_objective(goal).await?;
                assert_eq!(inferred.origin, ObjectiveOrigin::Inferred);
                assessment.judgment = Judgment::Investigate;
                assessment.rationale =
                    "Retry bursts coincide with abandonment, but shorter timeouts also changed"
                        .into();
                assessment.uncertainty =
                    "Separate the timeout effect before changing retries".into();
            }
            Step::InterpretDeclaration => {
                assert!(current.is_none());
                tools.get_policy(&proposal.target).await?;
                assert!(tools.propose_executable(proposal).await.is_err());
                let mut goal = interpretation();
                goal.desired_outcome = "successful delivery".into();
                goal.direction = "increase".into();
                std::mem::swap(&mut goal.measures, &mut goal.guardrails);
                goal.rationale = "Count each logical request once, guarding abandonment".into();
                goal.observation_refs = assessment.observation_refs.clone();
                let declared = tools.revise_objective(goal).await?;
                assert_eq!(
                    declared.origin,
                    ObjectiveOrigin::Declared(turn.declaration.unwrap())
                );
                assessment.judgment = Judgment::Retain;
                assessment.rationale =
                    "More deliveries but also more abandonment; no trade-off specified".into();
                assessment.uncertainty = "Unknown effect of shorter timeouts".into();
            }
            Step::UnsupportedChange => {
                assessment.judgment = Judgment::ChangeWarranted;
                assessment.observation_refs.clear();
            }
            Step::Propose => {
                assert_eq!(current.unwrap().revision, 2);
                let r2 = version("R2", 1).serving.target;
                tools.get_policy(&r2).await?;
                assert!(tools.propose_executable(proposal.clone()).await.is_err());
                let policy = tools.get_policy(&proposal.target).await?;
                assert_eq!(policy.definition["attributes"], json!([]));
                assert_eq!(proposal.rules[0].when.expression.as_deref(), Some("true"));
                let receipt = tools.propose_executable(proposal).await?;
                assert_eq!(receipt.lifecycle_state, Lifecycle::Candidate);
                assessment.judgment = Judgment::ChangeWarranted;
                assessment.rationale = "A has retryable failures within the unchanged timeout; B uses a different binding".into();
                assessment.uncertainty = "Candidate not yet observed in use".into();
                assessment.expected_effect = format!(
                    "{}: more completed requests on A",
                    receipt.executable_digest
                );
            }
            Step::FollowUp => {
                let prior = tools.report(None).await?.unwrap().report.assessment;
                let policy = tools.get_policy(&proposal.target).await?;
                assert!(
                    prior
                        .expected_effect
                        .contains(&policy.serving.active_executable_digest)
                );
                assert_ne!(prior.versions[0].serving, policy.serving);
                assert_eq!(
                    assessment.measurements,
                    ["A: received 2, applied 1; completion unchanged"]
                );
                assessment.rationale =
                    "The new active rule was not applied; no attributable improvement".into();
                assessment.uncertainty = "Need requests that actually used two retries".into();
            }
        }
        Ok(report)
    }
}

async fn run_step(world: &Arc<World>, root: &tempfile::TempDir, step: Step) -> Outcome {
    let mut worker = world.coordinator(root);
    worker.analyst = Arc::new(step);
    worker.run_once().await.unwrap().remove(0)
}

#[tokio::test]
async fn absent_or_stale_intent_cannot_silently_authorize_a_conclusion() {
    let root = tempfile::tempdir().unwrap();
    let world = World::new();
    *world.declaration.lock().unwrap() = None;
    let done = Outcome::Ended(RunEnd::Concluded);
    assert_eq!(
        run_step(&world, &root, Step::SkipInterpretation).await,
        Outcome::Retry
    );
    assert_eq!(run_step(&world, &root, Step::Abstain).await, done);
    *world.now.lock().unwrap() = hour(1);
    *world.outcomes.lock().unwrap() = vec![(
        "trace-1",
        "A: more retries and disconnects after shorter timeouts",
    )];
    assert_eq!(run_step(&world, &root, Step::Infer).await, done);
    let worker = world.coordinator(&root);
    let lease = worker.workspaces.claim(&scope()).await.unwrap();
    let inferred = lease.objective().await.unwrap().unwrap();
    assert_eq!(inferred.origin, ObjectiveOrigin::Inferred);
    assert_eq!(inferred.interpretation.observation_refs, ["trace-1"]);
    lease.release().await.unwrap();

    for (at, intent) in [
        (2, "  Improve successful delivery, not retry volume.  "),
        (3, "Improve delivery for interactive callers"),
    ] {
        *world.now.lock().unwrap() = hour(at);
        *world.declaration.lock().unwrap() = Some(intent.into());
        assert_eq!(
            run_step(&world, &root, Step::SkipInterpretation).await,
            Outcome::Retry
        );
        assert_eq!(
            run_step(&world, &root, Step::InterpretDeclaration).await,
            done
        );
    }
    *world.now.lock().unwrap() = hour(4);
    *world.declaration.lock().unwrap() = None;
    world.outcomes.lock().unwrap().clear();
    assert_eq!(run_step(&world, &root, Step::Abstain).await, done);
    let lease = worker.workspaces.claim(&scope()).await.unwrap();
    assert_eq!(lease.objective().await.unwrap().unwrap().revision, 3);
    let last = lease.report(None).await.unwrap().unwrap();
    assert_eq!(
        last.report.assessment.judgment,
        Judgment::InsufficientEvidence
    );
    assert!(world.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unsupported_stored_inference_requires_revision_but_preserves_pending_seals() {
    let root = tempfile::tempdir().unwrap();
    let world = World::new();
    *world.declaration.lock().unwrap() = None;
    world.denied.store(true, Ordering::SeqCst);
    let worker = world.coordinator(&root);
    let lease = worker.workspaces.claim(&scope()).await.unwrap();
    let mut open = run();
    open.round.run.workspace_id = lease.claim().workspace_id.clone();
    lease.open(open.clone()).await.unwrap();
    let mut manifest = r1_manifest();
    manifest.original.round = open.round;
    manifest.queries.clear();
    manifest.objective_revision = 1;
    lease.reserve_attempt(&manifest.original).await.unwrap();
    let mut unsupported = interpretation();
    unsupported.measures.clear();
    unsupported.observation_refs.clear();
    let stored = WorkingObjective {
        revision: 1,
        origin: ObjectiveOrigin::Inferred,
        interpretation: unsupported,
    };
    lease
        .record_revision(&manifest.original, &stored)
        .await
        .unwrap();
    let pending = lease.seal(&manifest).await.unwrap();
    lease.release().await.unwrap();

    assert_eq!(
        run_step(&world, &root, Step::SkipInterpretation).await,
        Outcome::Retry
    );
    *world.outcomes.lock().unwrap() = vec![("trace-2", "A: disconnects during retries")];
    assert_eq!(
        run_step(&world, &root, Step::Infer).await,
        Outcome::Ended(RunEnd::Concluded)
    );
    let lease = worker.workspaces.claim(&scope()).await.unwrap();
    let revised = lease.objective().await.unwrap().unwrap();
    assert_eq!(revised.revision, 2);
    assert_eq!(revised.interpretation.observation_refs, ["trace-2"]);
    assert_eq!(lease.pending().await.unwrap(), [pending]);
    lease.release().await.unwrap();
}

struct Admit;

#[async_trait]
impl CandidateAdmission for Admit {
    async fn submit(&self, sealed: &SealedProposal) -> Result<AdmissionReceipt, AdmissionFailure> {
        assert_eq!(sealed.manifest().proposal, r1_manifest().proposal);
        assert_eq!(sealed.manifest().queries.len(), 1);
        assert_eq!(sealed.manifest().objective_revision, 2);
        Ok(serde_json::from_value(management!("admit-r1")["expected"]["body"].clone()).unwrap())
    }
}

#[tokio::test]
async fn rollout_prediction_requires_exact_inspection_and_later_application_evidence() {
    let root = tempfile::tempdir().unwrap();
    let world = World::new();
    *world.declaration.lock().unwrap() = None;
    *world.outcomes.lock().unwrap() =
        vec![("trace-1", "A: more retries, completions and disconnects")];
    let done = Outcome::Ended(RunEnd::Concluded);
    assert_eq!(run_step(&world, &root, Step::Infer).await, done);
    *world.now.lock().unwrap() = hour(1);
    *world.declaration.lock().unwrap() = Some("Improve successful delivery".into());
    assert_eq!(
        run_step(&world, &root, Step::InterpretDeclaration).await,
        done
    );
    *world.now.lock().unwrap() = hour(2);
    world.catalog.lock().unwrap().push(version("R2", 1));
    *world.outcomes.lock().unwrap() = vec![
        ("trace-2", "A: retryable failures before timeout"),
        ("trace-3", "B: no failures"),
    ];
    assert_eq!(
        run_step(&world, &root, Step::UnsupportedChange).await,
        Outcome::Retry
    );
    let mut worker = world.coordinator(&root);
    worker.analyst = Arc::new(Step::Propose);
    worker.capabilities.admission = Arc::new(Admit);
    assert_eq!(
        worker.run_once().await.unwrap(),
        [Outcome::Ended(RunEnd::Concluded)]
    );
    *world.now.lock().unwrap() = hour(3);
    world.catalog.lock().unwrap()[0]
        .serving
        .active_executable_digest = management!("admit-r1")["expected"]["body"]["executableDigest"]
        .as_str()
        .unwrap()
        .into();
    *world.outcomes.lock().unwrap() =
        vec![("trace-4", "A: received 2, applied 1; completion unchanged")];
    assert_eq!(run_step(&world, &root, Step::FollowUp).await, done);
    let lease = worker.workspaces.claim(&scope()).await.unwrap();
    let last = lease.report(None).await.unwrap().unwrap();
    assert_eq!(
        last.report.assessment.judgment,
        Judgment::InsufficientEvidence
    );
    let prior = lease.report(last.previous.as_ref()).await.unwrap().unwrap();
    assert_eq!(
        prior.report.assessment.observation_refs,
        ["trace-2", "trace-3"]
    );
}
