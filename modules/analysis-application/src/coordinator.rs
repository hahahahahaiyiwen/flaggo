use chrono::{DateTime, TimeDelta, Utc};
use flaggo_analysis_agent::adaptive::{Analyst, Turn};
use flaggo_analysis_domain::{
    AnalysisAuthority, AnalysisError,
    runs::{RoundAttempt, RoundId, RunEnd, RunId},
};
use flaggo_analysis_workspace::runs::{
    ApplicationLease, ApplicationWorkspaces, OpenRun, RoundTransition, RunSlot,
};
use std::{collections::HashSet, num::NonZeroU32, sync::Arc};
use tokio::sync::watch;
use tracing::Instrument;
use uuid::Uuid;

use crate::{
    Capabilities, observability,
    runs::{ApplicationDiscovery, RunPlan, Schedule},
};

pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

#[derive(Clone)]
pub struct CoordinatorConfig {
    pub schedule: Schedule,
    pub run_budget: TimeDelta,
    pub max_attempts: NonZeroU32,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Outcome {
    Busy,
    Waiting(DateTime<Utc>),
    Ended(RunEnd),
    Retry,
}

pub struct AnalysisCoordinator {
    pub discovery: Arc<dyn ApplicationDiscovery>,
    pub workspaces: Arc<dyn ApplicationWorkspaces>,
    pub analyst: Arc<dyn Analyst>,
    pub capabilities: Capabilities,
    pub config: CoordinatorConfig,
}

impl AnalysisCoordinator {
    pub async fn run_once(&self) -> Result<Vec<Outcome>, AnalysisError> {
        let (_sender, stop) = watch::channel(false);
        self.run_once_until(stop).await
    }

    /// Give every distinct authorized application one turn, even if a peer is unavailable.
    pub async fn run_once_until(
        &self,
        mut stop: watch::Receiver<bool>,
    ) -> Result<Vec<Outcome>, AnalysisError> {
        self.config.schedule.validate()?;
        if self.config.run_budget <= TimeDelta::zero() {
            return Err(AnalysisError::InvalidState("nonpositive run budget".into()));
        }
        let mut seen = HashSet::new();
        let mut outcomes = Vec::new();
        let mut failure = None;
        for scope in self.discovery.applications().await? {
            if *stop.borrow() {
                break;
            }
            if !seen.insert(scope.clone()) {
                continue;
            }
            let span = tracing::info_span!(target: observability::INSTRUMENTATION_SCOPE,
                "flaggo.analysis.application", flaggo.tenant = %scope.tenant,
                flaggo.application = %scope.application, flaggo.environment = %scope.environment);
            let started = std::time::Instant::now();
            async {
                let result = self.process(&scope, &mut stop).await;
                observability::application(&scope, &result, started.elapsed());
                match result {
                    Ok(outcome) => outcomes.push(outcome),
                    Err(error) => {
                        failure.get_or_insert(error);
                    }
                }
            }
            .instrument(span)
            .await;
        }
        failure.map_or(Ok(outcomes), Err)
    }

    async fn process(
        &self,
        scope: &AnalysisAuthority,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<Outcome, AnalysisError> {
        scope
            .validate()
            .map_err(|e| AnalysisError::InvalidState(e.to_string()))?;
        let lease = match self.workspaces.claim(scope).await {
            Err(AnalysisError::WorkspaceBusy(_)) => return Ok(Outcome::Busy),
            other => other?,
        };
        let result = if lease.claim().scope == *scope {
            self.advance(&lease, stop).await
        } else {
            Err(AnalysisError::workspace("foreign application claim"))
        };
        lease.release().await?;
        result
    }

    async fn advance(
        &self,
        lease: &Arc<dyn ApplicationLease>,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<Outcome, AnalysisError> {
        let scope = &lease.claim().scope;
        let caps = &self.capabilities;
        caps.recover(lease.as_ref()).await?;
        let schedule = &self.config.schedule;
        let slot = lease.progress().await?.slot;
        let now = caps.clock.now();
        let open = match (schedule.plan(&slot, now)?, slot) {
            (RunPlan::WaitUntil(at), _) => return Ok(Outcome::Waiting(at)),
            (RunPlan::End(reason), RunSlot::Open(open)) => {
                lease
                    .end_without_report(&open.round.run, reason, now)
                    .await?;
                return Ok(Outcome::Ended(reason));
            }
            (RunPlan::Resume, RunSlot::Open(open)) => open,
            (RunPlan::Start, RunSlot::Idle { .. }) => {
                let open =
                    OpenRun {
                        round: RoundId {
                            run: RunId {
                                scope: scope.clone(),
                                workspace_id: lease.claim().workspace_id.clone(),
                                run_id: Uuid::new_v4().to_string(),
                            },
                            number: NonZeroU32::MIN,
                        },
                        ready_at: now,
                        observation_started_at: None,
                        deadline: now.checked_add_signed(self.config.run_budget).ok_or_else(
                            || AnalysisError::InvalidState("run deadline overflow".into()),
                        )?,
                        remaining_attempts: self.config.max_attempts.get(),
                    };
                lease.open(open.clone()).await?;
                open
            }
            _ => {
                return Err(AnalysisError::InvalidState(
                    "inconsistent schedule plan".into(),
                ));
            }
        };
        let budget = (open.deadline - now)
            .to_std()
            .map_err(|e| AnalysisError::InvalidState(e.to_string()))?;
        let reason = tokio::select! {
            biased;
            _ = async { let _ = stop.wait_for(|stopping| *stopping).await; } => RunEnd::Interrupted,
            _ = tokio::time::sleep(budget) => RunEnd::BudgetExhausted,
            result = self.round(lease, &open) => return result,
        };
        let at = if reason == RunEnd::Interrupted {
            caps.clock.now()
        } else {
            open.deadline
        };
        lease
            .end_without_report(&open.round.run, reason, at)
            .await?;
        Ok(Outcome::Ended(reason))
    }

    async fn round(
        &self,
        lease: &Arc<dyn ApplicationLease>,
        open: &OpenRun,
    ) -> Result<Outcome, AnalysisError> {
        let run = &open.round.run;
        let scope = &run.scope;
        let caps = &self.capabilities;
        let schedule = &self.config.schedule;
        // A failed refresh is neither an absent declaration nor a silent version.
        let declaration = caps.catalog.declaration(scope).await?;
        let versions = caps.observations(scope).await?;
        let now = caps.clock.now();
        if now >= open.deadline {
            lease
                .end_without_report(run, RunEnd::BudgetExhausted, now)
                .await?;
            return Ok(Outcome::Ended(RunEnd::BudgetExhausted));
        }
        let attempt = RoundAttempt {
            round: open.round.clone(),
            attempt_id: Uuid::new_v4().to_string(),
        };
        let charged = lease.reserve_attempt(&attempt).await?;
        let turn = Turn {
            attempt: attempt.clone(),
            declaration,
            versions,
            now,
            remaining: open.deadline - now,
            remaining_attempts: charged.remaining_attempts,
            actual_wait: open.actual_wait(now),
            minimum_delay: schedule.minimum_delay,
            maximum_delay: schedule.maximum_delay,
            default_delay: schedule.default_delay,
        };
        let span = tracing::info_span!(target: observability::INSTRUMENTATION_SCOPE,
            "flaggo.analysis.round", flaggo.analysis.run.id = %run.run_id,
            flaggo.analysis.round = open.round.number.get(), flaggo.analysis.attempt.id = %attempt.attempt_id);
        let tools = caps.tools(lease.clone(), &turn);
        let invoke = async {
            let files = lease.filesystem(&attempt).await?;
            let mut session = self.analyst.start_session(run).await?;
            let mut report = session.analyze(turn, files, tools.clone()).await?;
            tools.validate_assessment(&report.assessment).await?;
            if let Some(versions) = tools.take_refreshed_versions().await {
                report.assessment.versions = versions;
            }
            let at = caps.clock.now();
            let transition = schedule.after_round(&charged, &report.next, at)?;
            Ok::<_, AnalysisError>((report, transition, at))
        };
        match invoke.instrument(span).await {
            Ok((report, transition, at)) => {
                lease
                    .commit_round(&attempt, &report, transition.clone(), at)
                    .await?;
                Ok(match transition {
                    RoundTransition::WaitUntil(at) => Outcome::Waiting(at),
                    RoundTransition::End(reason) => Outcome::Ended(reason),
                })
            }
            Err(error) => {
                lease
                    .record_failure(&attempt, observability::analysis_failure_category(&error))
                    .await?;
                let now = caps.clock.now();
                if charged.remaining_attempts == 0 || now >= charged.deadline {
                    lease
                        .end_without_report(run, RunEnd::BudgetExhausted, now)
                        .await?;
                    return Ok(Outcome::Ended(RunEnd::BudgetExhausted));
                }
                tracing::warn!(target: observability::INSTRUMENTATION_SCOPE, {flaggo.failure.category = observability::analysis_failure_category(&error)}, "Round attempt failed");
                Ok(Outcome::Retry)
            }
        }
    }
}
