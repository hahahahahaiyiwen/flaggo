//! One lifetime lock and one atomically replaced checkpoint per application.
//! Immutable bytes are written before their references become visible.
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use flaggo_analysis_domain::{
    AnalysisAuthority, AnalysisError,
    runs::{CommittedReport, RoundAttempt, RoundReport, RunEnd, RunId, WorkingObjective},
};
use flaggo_contract::digests::is_sha256_digest;
use serde::{Deserialize, Serialize};

use super::{
    FileAccess, LocalWorkspaceFileSystem, LocalWorkspaceProvider, WorkspaceLock,
    ensure_regular_file, lock_claim, mutex_lock, read_json, workspace_error, write_bytes_atomic,
    write_json_atomic,
};
use crate::{WorkspaceFileSystem, application_workspace_id, runs::*, sha256_digest};

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    claim: ApplicationClaim,
    progress: RunProgress,
    finished: Vec<FinishedRun>,
    attempts: Vec<Reservation>,
    revisions: Vec<(RoundAttempt, WorkingObjective)>,
    reports: Vec<CommittedReport>,
    cells: BTreeMap<String, Cell>,
    proposals: BTreeMap<String, Submission>,
}

#[derive(Serialize, Deserialize)]
struct Reservation {
    attempt: RoundAttempt,
    epoch: u64,
    failure: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Cell {
    execution: CellExecution,
    result: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Submission {
    digest: String,
    outcome: Option<Outcome>,
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
enum Outcome {
    Admitted(AdmissionRecord),
    Rejected(String),
}

impl Checkpoint {
    fn current(&self) -> Option<&RoundAttempt> {
        let last = self.attempts.last()?;
        let RunSlot::Open(open) = &self.progress.slot else {
            return None;
        };
        (last.epoch == self.claim.epoch
            && last.failure.is_none()
            && last.attempt.round == open.round)
            .then_some(&last.attempt)
    }

    fn require_attempt(&self, attempt: &RoundAttempt) -> Result<(), AnalysisError> {
        if self.current() != Some(attempt) {
            return Err(AnalysisError::workspace(
                "not the current application attempt",
            ));
        }
        Ok(())
    }
}

pub(super) struct Session {
    root: PathBuf,
    claim: ApplicationClaim,
    lock: Mutex<Option<WorkspaceLock>>,
}

struct Lease {
    session: Arc<Session>,
    // Serialize checkpoint I/O, derived filesystem operations and revocation.
    io_gate: Arc<Mutex<()>>,
}

#[async_trait]
impl ApplicationWorkspaces for LocalWorkspaceProvider {
    async fn claim(
        &self,
        scope: &AnalysisAuthority,
    ) -> Result<Arc<dyn ApplicationLease>, AnalysisError> {
        let workspace_id = application_workspace_id(scope)?;
        let root = self
            .root
            .join("applications")
            .join(workspace_id.trim_start_matches("sha256:"));
        fs::create_dir_all(&root).map_err(workspace_error)?;
        let lock = lock_claim(&root, &workspace_id)?;
        let path = root.join("checkpoint.json");
        let mut state = if path.try_exists().map_err(workspace_error)? {
            let state: Checkpoint = read_json(&path)?;
            if state.claim.scope != *scope || state.claim.workspace_id != workspace_id {
                return Err(AnalysisError::workspace(
                    "application workspace binding mismatch",
                ));
            }
            state
        } else {
            Checkpoint {
                claim: ApplicationClaim {
                    scope: scope.clone(),
                    workspace_id,
                    epoch: 0,
                },
                progress: RunProgress {
                    slot: RunSlot::Idle { last: None },
                    latest_report: None,
                },
                finished: vec![],
                attempts: vec![],
                revisions: vec![],
                reports: vec![],
                cells: BTreeMap::new(),
                proposals: BTreeMap::new(),
            }
        };
        state.claim.epoch = state
            .claim
            .epoch
            .checked_add(1)
            .ok_or_else(|| AnalysisError::workspace("application claim epoch overflow"))?;
        fs::create_dir_all(root.join("files").join("analysis")).map_err(workspace_error)?;
        write_json_atomic(&path, &state)?;
        Ok(Arc::new(Lease {
            session: Arc::new(Session {
                root,
                claim: state.claim,
                lock: Mutex::new(Some(lock)),
            }),
            io_gate: Arc::new(Mutex::new(())),
        }))
    }
}

impl Session {
    fn load(&self) -> Result<Checkpoint, AnalysisError> {
        if mutex_lock(&self.lock)?.is_none() {
            return Err(AnalysisError::workspace("released application lease"));
        }
        let state: Checkpoint = read_json(&self.root.join("checkpoint.json"))?;
        self.claim.require_current(Some(&state.claim))?;
        Ok(state)
    }

    pub(super) fn require_attempt(&self, attempt: &RoundAttempt) -> Result<(), AnalysisError> {
        self.load()?.require_attempt(attempt)
    }

    fn artifact(&self, digest: &str) -> Result<Vec<u8>, AnalysisError> {
        if !is_sha256_digest(digest) {
            return Err(AnalysisError::workspace("invalid artifact digest"));
        }
        let path = self
            .root
            .join("artifacts")
            .join(digest.trim_start_matches("sha256:"));
        ensure_regular_file(&path)?;
        let bytes = fs::read(path).map_err(workspace_error)?;
        if sha256_digest(&bytes) != digest {
            return Err(AnalysisError::workspace("artifact integrity mismatch"));
        }
        Ok(bytes)
    }

    fn store(&self, bytes: &[u8]) -> Result<String, AnalysisError> {
        let digest = sha256_digest(bytes);
        let path = self
            .root
            .join("artifacts")
            .join(digest.trim_start_matches("sha256:"));
        if path.try_exists().map_err(workspace_error)? {
            self.artifact(&digest)?;
        } else {
            write_bytes_atomic(&path, bytes)?;
        }
        Ok(digest)
    }

    fn verify_inputs(
        &self,
        revisions: &[(RoundAttempt, WorkingObjective)],
        manifest: &ProposalManifest,
    ) -> Result<(), AnalysisError> {
        if !revisions
            .iter()
            .any(|(_, objective)| objective.revision == manifest.objective_revision)
        {
            return Err(AnalysisError::ProposalConflict(
                "unknown objective revision".into(),
            ));
        }
        for digest in manifest.artifacts() {
            self.artifact(digest)?;
        }
        Ok(())
    }

    fn restore(
        &self,
        revisions: &[(RoundAttempt, WorkingObjective)],
        id: &str,
        submission: &Submission,
    ) -> Result<SealedProposal, AnalysisError> {
        let bytes = self.artifact(&submission.digest)?;
        let seal = SealedProposal::restore(&self.claim, &bytes, &submission.digest)?;
        if seal.manifest().proposal_id != id {
            return Err(AnalysisError::ProposalConflict(
                "proposal ID mismatch".into(),
            ));
        }
        if let Some(Outcome::Admitted(record)) = &submission.outcome {
            seal.verify_record(record)?;
        } else if submission.outcome.is_none() {
            self.verify_inputs(revisions, seal.manifest())?;
        }
        Ok(seal)
    }
}

impl Lease {
    fn revoke(&self) -> Result<(), AnalysisError> {
        let _gate = mutex_lock(&self.io_gate)?;
        if let Some(mut lock) = mutex_lock(&self.session.lock)?.take() {
            lock.unlock()?;
        }
        Ok(())
    }

    fn read<T>(
        &self,
        f: impl FnOnce(&Checkpoint) -> Result<T, AnalysisError>,
    ) -> Result<T, AnalysisError> {
        let _gate = mutex_lock(&self.io_gate)?;
        f(&self.session.load()?)
    }

    fn update<T>(
        &self,
        f: impl FnOnce(&mut Checkpoint) -> Result<T, AnalysisError>,
    ) -> Result<T, AnalysisError> {
        let _gate = mutex_lock(&self.io_gate)?;
        let mut state = self.session.load()?;
        let result = f(&mut state)?;
        write_json_atomic(&self.session.root.join("checkpoint.json"), &state)?;
        Ok(result)
    }

    fn resolve(&self, seal: &SealedProposal, outcome: Outcome) -> Result<(), AnalysisError> {
        self.update(|state| {
            let id = &seal.manifest().proposal_id;
            let submission = state
                .proposals
                .get_mut(id)
                .ok_or_else(|| AnalysisError::ProposalConflict("unknown proposal".into()))?;
            if self.session.restore(&state.revisions, id, submission)? != *seal {
                return Err(AnalysisError::ProposalConflict(
                    "different sealed proposal".into(),
                ));
            }
            match &submission.outcome {
                Some(existing) if *existing == outcome => Ok(()),
                Some(_) => Err(AnalysisError::ProposalConflict(
                    "different proposal outcome".into(),
                )),
                None => {
                    submission.outcome = Some(outcome);
                    Ok(())
                }
            }
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Err(error) = self.revoke() {
            tracing::error!(%error, "Local application claim release failed");
        }
    }
}

#[async_trait]
impl ReportHistory for Lease {
    async fn report(
        &self,
        attempt: Option<&RoundAttempt>,
    ) -> Result<Option<CommittedReport>, AnalysisError> {
        self.read(|state| {
            let Some(key) = attempt.or(state.progress.latest_report.as_ref()) else {
                return Ok(None);
            };
            self.claim().require_run(&key.round.run)?;
            Ok(state
                .reports
                .iter()
                .rev()
                .find(|report| &report.attempt == key)
                .cloned())
        })
    }
}

#[async_trait]
impl ApplicationLease for Lease {
    fn claim(&self) -> &ApplicationClaim {
        &self.session.claim
    }

    async fn release(&self) -> Result<(), AnalysisError> {
        self.revoke()
    }

    async fn progress(&self) -> Result<RunProgress, AnalysisError> {
        self.read(|state| Ok(state.progress.clone()))
    }

    async fn open(&self, run: OpenRun) -> Result<(), AnalysisError> {
        self.update(|state| {
            if state.finished.iter().any(|old| old.run == run.round.run) {
                return Err(AnalysisError::workspace("run already finished"));
            }
            if let RunSlot::Idle { last: Some(last) } = &state.progress.slot {
                state.finished.push(last.clone());
            }
            state.progress.open(self.claim(), run)
        })
    }

    async fn reserve_attempt(&self, attempt: &RoundAttempt) -> Result<OpenRun, AnalysisError> {
        self.update(|state| {
            if state.current().is_some() || state.attempts.iter().any(|a| &a.attempt == attempt) {
                return Err(AnalysisError::workspace("attempt already reserved"));
            }
            let open = state.progress.reserve_attempt(attempt)?;
            state.attempts.push(Reservation {
                attempt: attempt.clone(),
                epoch: self.claim().epoch,
                failure: None,
            });
            Ok(open)
        })
    }

    async fn record_failure(
        &self,
        attempt: &RoundAttempt,
        reason: &str,
    ) -> Result<(), AnalysisError> {
        self.update(|state| {
            state.require_attempt(attempt)?;
            state.attempts.last_mut().unwrap().failure = Some(reason.to_owned());
            Ok(())
        })
    }

    async fn filesystem(
        &self,
        attempt: &RoundAttempt,
    ) -> Result<Arc<dyn WorkspaceFileSystem>, AnalysisError> {
        self.read(|state| state.require_attempt(attempt))?;
        Ok(Arc::new(LocalWorkspaceFileSystem {
            root: self.session.root.join("files"),
            access: FileAccess::Application {
                session: self.session.clone(),
                attempt: attempt.clone(),
            },
            io_gate: self.io_gate.clone(),
        }))
    }

    async fn put_artifact(
        &self,
        attempt: &RoundAttempt,
        bytes: &[u8],
    ) -> Result<String, AnalysisError> {
        let _gate = mutex_lock(&self.io_gate)?;
        self.session.require_attempt(attempt)?;
        self.session.store(bytes)
    }

    async fn read_artifact(&self, digest: &str) -> Result<Vec<u8>, AnalysisError> {
        self.read(|_| self.session.artifact(digest))
    }

    async fn reserve_cell(&self, cell: &CellExecution) -> Result<CellReservation, AnalysisError> {
        self.update(|state| {
            self.session.artifact(&cell.source_digest)?;
            if let Some(saved) = state.cells.get(&cell.execution_id) {
                if saved.execution != *cell {
                    return Err(AnalysisError::workspace("conflicting execution ID"));
                }
                return match &saved.result {
                    Some(digest) => {
                        self.session.artifact(digest)?;
                        Ok(CellReservation::Completed {
                            result_digest: digest.clone(),
                        })
                    }
                    None => Ok(CellReservation::Uncertain),
                };
            }
            state.require_attempt(&cell.attempt)?;
            if cell.execution_id.trim().is_empty() {
                return Err(AnalysisError::workspace("empty execution ID"));
            }
            state.cells.insert(
                cell.execution_id.clone(),
                Cell {
                    execution: cell.clone(),
                    result: None,
                },
            );
            Ok(CellReservation::Granted)
        })
    }

    async fn complete_cell(
        &self,
        cell: &CellExecution,
        result_digest: &str,
    ) -> Result<(), AnalysisError> {
        self.update(|state| {
            state.require_attempt(&cell.attempt)?;
            let saved = state
                .cells
                .get_mut(&cell.execution_id)
                .ok_or_else(|| AnalysisError::workspace("unknown execution"))?;
            if saved.execution != *cell
                || saved.result.as_deref().is_some_and(|d| d != result_digest)
            {
                return Err(AnalysisError::workspace("conflicting execution result"));
            }
            self.session.artifact(&cell.source_digest)?;
            self.session.artifact(result_digest)?;
            saved.result = Some(result_digest.into());
            Ok(())
        })
    }

    async fn objective(&self) -> Result<Option<WorkingObjective>, AnalysisError> {
        self.read(|state| {
            Ok(state
                .revisions
                .last()
                .map(|(_, objective)| objective.clone()))
        })
    }

    async fn record_revision(
        &self,
        attempt: &RoundAttempt,
        objective: &WorkingObjective,
    ) -> Result<(), AnalysisError> {
        self.update(|state| {
            state.require_attempt(attempt)?;
            let previous = state
                .revisions
                .last()
                .map_or(0, |(_, value)| value.revision);
            if previous.checked_add(1) != Some(objective.revision) {
                return Err(AnalysisError::workspace("nonsequential objective revision"));
            }
            state.revisions.push((attempt.clone(), objective.clone()));
            Ok(())
        })
    }

    async fn commit_round(
        &self,
        attempt: &RoundAttempt,
        report: &RoundReport,
        transition: RoundTransition,
        completed_at: DateTime<Utc>,
    ) -> Result<(), AnalysisError> {
        self.update(|state| {
            state.require_attempt(attempt)?;
            let committed = state.progress.commit_round(
                attempt.clone(),
                report.clone(),
                transition,
                completed_at,
            )?;
            state.reports.push(committed);
            Ok(())
        })
    }

    async fn end_without_report(
        &self,
        run: &RunId,
        reason: RunEnd,
        at: DateTime<Utc>,
    ) -> Result<(), AnalysisError> {
        self.update(|state| {
            if reason == RunEnd::Concluded {
                return Err(AnalysisError::workspace("conclusion requires a report"));
            }
            state.progress.end(run, reason, at)
        })
    }

    async fn seal(&self, manifest: &ProposalManifest) -> Result<SealedProposal, AnalysisError> {
        self.update(|state| {
            state.require_attempt(&manifest.original)?;
            let bytes = serde_json::to_vec(manifest).map_err(workspace_error)?;
            let seal = SealedProposal::from_manifest(&bytes)?;
            if let Some(saved) = state.proposals.get(&manifest.proposal_id) {
                let prior = self
                    .session
                    .restore(&state.revisions, &manifest.proposal_id, saved)?;
                if prior != seal {
                    return Err(AnalysisError::ProposalConflict(
                        "proposal ID already sealed".into(),
                    ));
                }
                return Ok(prior);
            }
            self.session.verify_inputs(&state.revisions, manifest)?;
            let digest = self.session.store(&bytes)?;
            state.proposals.insert(
                manifest.proposal_id.clone(),
                Submission {
                    digest,
                    outcome: None,
                },
            );
            Ok(seal)
        })
    }

    async fn pending(&self) -> Result<Vec<SealedProposal>, AnalysisError> {
        self.read(|state| {
            state
                .proposals
                .iter()
                .filter(|(_, saved)| saved.outcome.is_none())
                .map(|(id, saved)| self.session.restore(&state.revisions, id, saved))
                .collect()
        })
    }

    async fn admission(&self, proposal_id: &str) -> Result<Option<AdmissionRecord>, AnalysisError> {
        self.read(|state| {
            let Some(saved) = state.proposals.get(proposal_id) else {
                return Ok(None);
            };
            self.session.restore(&state.revisions, proposal_id, saved)?;
            Ok(match &saved.outcome {
                Some(Outcome::Admitted(record)) => Some(record.clone()),
                _ => None,
            })
        })
    }

    async fn record_receipt(
        &self,
        seal: &SealedProposal,
        record: &AdmissionRecord,
    ) -> Result<(), AnalysisError> {
        seal.verify_record(record)?;
        self.resolve(seal, Outcome::Admitted(record.clone()))
    }

    async fn record_rejection(
        &self,
        seal: &SealedProposal,
        reason: &str,
    ) -> Result<(), AnalysisError> {
        self.resolve(seal, Outcome::Rejected(reason.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;
    use flaggo_analysis_domain::{
        AnalysisContractIdentity,
        runs::{
            Interpretation, Measure, RoundId, ServingVersion, TargetedProposal, VersionObservation,
        },
    };

    async fn start(
        directory: &tempfile::TempDir,
    ) -> (Arc<dyn ApplicationLease>, RoundAttempt, PathBuf) {
        let provider = LocalWorkspaceProvider::new(directory.path()).unwrap();
        let scope = AnalysisAuthority::new("tenant".into(), "app".into(), "prod".into()).unwrap();
        let lease = provider.claim(&scope).await.unwrap();
        let workspace_id = lease.claim().workspace_id.clone();
        let root = directory
            .path()
            .join("applications")
            .join(workspace_id.trim_start_matches("sha256:"));
        let round = RoundId {
            run: RunId {
                scope,
                workspace_id,
                run_id: "one".into(),
            },
            number: 1.try_into().unwrap(),
        };
        let start = DateTime::UNIX_EPOCH;
        lease
            .open(OpenRun {
                round: round.clone(),
                observation_started_at: None,
                ready_at: start,
                deadline: start + TimeDelta::hours(1),
                remaining_attempts: 2,
            })
            .await
            .unwrap();
        let attempt = RoundAttempt {
            round,
            attempt_id: "original".into(),
        };
        lease.reserve_attempt(&attempt).await.unwrap();
        (lease, attempt, root)
    }

    #[tokio::test]
    async fn attempt_cannot_replace_the_analysis_directory_or_prevent_reclaim() {
        let directory = tempfile::tempdir().unwrap();
        let (lease, attempt, _) = start(&directory).await;
        let files = lease.filesystem(&attempt).await.unwrap();
        let analysis = "/workspace/analysis";
        let note = "/workspace/analysis/note";
        files.write_text(note, "keep").await.unwrap();
        assert!(
            files
                .remove("/workspace/analysis/.", true, false)
                .await
                .is_err()
        );
        assert!(files.rename(analysis, "/workspace/handoffs").await.is_err());
        assert!(files.write_text(analysis, "replacement").await.is_err());
        assert!(files.rename(note, analysis).await.is_err());
        files
            .rename(note, "/workspace/analysis/saved")
            .await
            .unwrap();
        lease.release().await.unwrap();

        let next = LocalWorkspaceProvider::new(directory.path())
            .unwrap()
            .claim(&attempt.round.run.scope)
            .await
            .unwrap();
        let retry = RoundAttempt {
            attempt_id: "retry".into(),
            ..attempt
        };
        next.reserve_attempt(&retry).await.unwrap();
        let files = next.filesystem(&retry).await.unwrap();
        assert_eq!(
            files.read_text("/workspace/analysis/saved").await.unwrap(),
            "keep"
        );
    }

    #[tokio::test]
    async fn corrupt_rejected_manifest_does_not_block_another_pending_seal() {
        let directory = tempfile::tempdir().unwrap();
        let (lease, attempt, root) = start(&directory).await;
        let objective = WorkingObjective::revise(
            None,
            Ok(None),
            Interpretation {
                beneficiary: "sender".into(),
                desired_outcome: "delivery".into(),
                direction: "increase".into(),
                horizon: "1h".into(),
                measures: vec![Measure {
                    population: "sender requests".into(),
                    quantity: "successful deliveries".into(),
                    unit: "count".into(),
                    denominator: None,
                    window: "last hour".into(),
                }],
                guardrails: vec![],
                assumptions: vec![],
                unknowns: vec![],
                observation_refs: vec!["trace-1".into()],
                rationale: "retries".into(),
            },
        )
        .unwrap();
        lease.record_revision(&attempt, &objective).await.unwrap();
        let proposal = |id: &str| {
            let target = AnalysisContractIdentity {
                scope: lease.claim().scope.clone(),
                name: "maxRetries".into(),
                digest: sha256_digest(id.as_bytes()),
            };
            ProposalManifest {
                original: attempt.clone(),
                proposal_id: id.into(),
                proposal: TargetedProposal {
                    target: target.clone(),
                    rules: serde_json::from_value(serde_json::json!([
                        {"name":"retry", "when":{"expression":"true"}, "return":{"value":2}}
                    ]))
                    .unwrap(),
                },
                objective_revision: objective.revision,
                versions: vec![VersionObservation {
                    serving: ServingVersion {
                        target,
                        active_executable_digest: sha256_digest(b"active"),
                    },
                    last_seen: Some(DateTime::UNIX_EPOCH),
                    observed_releases: vec![],
                    observed_releases_truncated: false,
                }],
                queries: vec![],
                artifact_digests: vec![],
            }
        };
        let rejected = lease.seal(&proposal("p1")).await.unwrap();
        lease.record_rejection(&rejected, "invalid").await.unwrap();
        let pending = lease.seal(&proposal("p2")).await.unwrap();
        let bytes = serde_json::to_vec(&pending.request()).unwrap();
        lease.release().await.unwrap();

        let corrupt = |seal: &SealedProposal| {
            fs::write(
                root.join("artifacts")
                    .join(seal.digest().trim_start_matches("sha256:")),
                b"corrupt",
            )
            .unwrap();
        };
        corrupt(&rejected);
        let next = LocalWorkspaceProvider::new(directory.path())
            .unwrap()
            .claim(&attempt.round.run.scope)
            .await
            .unwrap();
        let recovered = next.pending().await.unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].target(), pending.target());
        assert_eq!(serde_json::to_vec(&recovered[0].request()).unwrap(), bytes);
        assert!(next.admission("p1").await.is_err());
        corrupt(&pending);
        assert!(next.pending().await.is_err());
    }

    #[tokio::test]
    async fn disk_epoch_and_content_are_rechecked_inside_live_operations() {
        let directory = tempfile::tempdir().unwrap();
        let (lease, attempt, root) = start(&directory).await;
        let scope = attempt.round.run.scope.clone();
        let files = lease.filesystem(&attempt).await.unwrap();
        let cell = CellExecution {
            attempt: attempt.clone(),
            execution_id: "python".into(),
            source_digest: lease.put_artifact(&attempt, b"print(1)").await.unwrap(),
        };
        lease.reserve_cell(&cell).await.unwrap();
        let result = lease.put_artifact(&attempt, b"1").await.unwrap();
        lease.complete_cell(&cell, &result).await.unwrap();

        let checkpoint = root.join("checkpoint.json");
        let mut state: Checkpoint = read_json(&checkpoint).unwrap();
        state.claim.epoch += 1;
        write_json_atomic(&checkpoint, &state).unwrap();
        assert!(
            files
                .write_text("/workspace/analysis/stale", "late")
                .await
                .is_err()
        );
        assert!(lease.record_failure(&attempt, "late").await.is_err());
        drop(lease);

        fs::write(
            root.join("artifacts")
                .join(result.trim_start_matches("sha256:")),
            b"2",
        )
        .unwrap();
        let recovered = LocalWorkspaceProvider::new(directory.path())
            .unwrap()
            .claim(&scope)
            .await
            .unwrap();
        assert!(recovered.read_artifact(&result).await.is_err());
        assert!(recovered.reserve_cell(&cell).await.is_err());
        assert!(
            matches!(recovered.progress().await.unwrap().slot, RunSlot::Open(open) if open.remaining_attempts == 1)
        );
    }
}
