use crate::Outcome;
use flaggo_analysis_domain::{AnalysisAuthority, AnalysisError, runs::RunEnd};
use opentelemetry::{
    KeyValue,
    metrics::{Counter, Histogram},
};
use std::{sync::OnceLock, time::Duration};

pub const INSTRUMENTATION_SCOPE: &str = "flaggo.async-analysis";
pub const SERVICE_NAME: &str = "flaggo-async-analysis";

pub(crate) fn application(
    scope: &AnalysisAuthority,
    result: &Result<Outcome, AnalysisError>,
    elapsed: Duration,
) {
    let outcome = match result {
        Ok(Outcome::Busy) => "busy",
        Ok(Outcome::Waiting(_)) => "waiting",
        Ok(Outcome::Retry) => "retry",
        Ok(Outcome::Ended(RunEnd::Concluded)) => "concluded",
        Ok(Outcome::Ended(RunEnd::Interrupted)) => "interrupted",
        Ok(Outcome::Ended(RunEnd::BudgetExhausted)) => "budget_exhausted",
        Err(_) => "failure",
    };
    static METRICS: OnceLock<(Counter<u64>, Histogram<f64>)> = OnceLock::new();
    let (count, duration) = METRICS.get_or_init(|| {
        let meter = flaggo_service_observability::ServiceObservability::meter(
            INSTRUMENTATION_SCOPE,
            env!("CARGO_PKG_VERSION"),
        );
        (
            meter
                .u64_counter("flaggo.analysis.application.polls")
                .build(),
            meter
                .f64_histogram("flaggo.analysis.application.duration")
                .with_unit("s")
                .build(),
        )
    });
    let attributes = [KeyValue::new("flaggo.operation.outcome", outcome)];
    count.add(1, &attributes);
    duration.record(elapsed.as_secs_f64(), &attributes);
    tracing::info!(target: INSTRUMENTATION_SCOPE, {"event.name" = "flaggo.analysis.application.polled",
        flaggo.tenant = %scope.tenant, flaggo.application = %scope.application,
        flaggo.environment = %scope.environment, flaggo.operation.outcome = outcome}, "Application analysis poll");
}

pub fn analysis_failure_category(error: &AnalysisError) -> &'static str {
    match error {
        AnalysisError::WorkspaceBusy(_) | AnalysisError::ProposalConflict(_) => "conflict",
        AnalysisError::LimitExceeded(_) => "validation",
        AnalysisError::InvalidState(_) => "integrity",
        _ => "dependency",
    }
}
