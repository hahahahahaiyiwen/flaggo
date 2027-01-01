use std::{error::Error, future::Future, io, sync::Arc};

use flaggo_analysis_agent::adaptive::Analyst;
use flaggo_analysis_application::Capabilities;
use flaggo_analysis_workspace::LocalWorkspaceProvider;
use flaggo_evidence_store::{EvidenceQueryLimits, SqliteEvidenceAnalysisStore};
use tokio::{
    sync::{Semaphore, watch},
    task::JoinSet,
    time::{MissedTickBehavior, interval},
};

use crate::{
    AnalysisCoordinator, SystemClock,
    config::AnalysisServiceConfig,
    contract_client::ContractServiceClient,
    observability::{INSTRUMENTATION_SCOPE, analysis_failure_category},
};

pub async fn run_analysis_service<F, P>(
    config: &AnalysisServiceConfig,
    provider: Arc<dyn Analyst>,
    shutdown_signal: F,
    provider_shutdown: P,
) -> Result<(), Box<dyn Error>>
where
    F: Future<Output = io::Result<()>>,
    P: Future<Output = Result<(), Box<dyn Error>>>,
{
    let workspace_provider = Arc::new(LocalWorkspaceProvider::new(&config.workspace_root)?);
    let mut stores = Vec::new();
    let mut coordinators = Vec::new();
    for grant in &config.applications {
        let scope = &grant.scope;
        let contract_service = Arc::new(ContractServiceClient::new(
            &config.contract_service_url,
            config.query_timeout,
            scope.clone(),
        )?);
        let authority = flaggo_evidence_store::AuthorityScope::new(
            scope.tenant.clone(),
            scope.application.clone(),
            scope.environment.clone(),
        )?;
        let evidence_store = Arc::new(
            SqliteEvidenceAnalysisStore::connect(
                &config.database_url,
                authority,
                grant.telemetry_grants.clone(),
            )
            .await?,
        );
        let capabilities = Capabilities {
            catalog: contract_service.clone(),
            admission: contract_service.clone(),
            evidence: evidence_store.clone(),
            limits: EvidenceQueryLimits {
                max_rows: config.query_max_rows,
                max_bytes: config.query_max_bytes,
                timeout: config.query_timeout,
            },
            clock: Arc::new(SystemClock),
            python: Arc::new(config.python.clone()),
        };
        stores.push(evidence_store);
        coordinators.push(AnalysisCoordinator {
            discovery: contract_service,
            workspaces: workspace_provider.clone(),
            capabilities,
            analyst: provider.clone(),
            config: config.coordinator.clone(),
        });
    }

    tracing::event!(
        target: INSTRUMENTATION_SCOPE,
        tracing::Level::INFO,
        {
            "event.name" = "flaggo.service.started",
            "flaggo.operation.outcome" = "success",
        },
        "Async Analysis started"
    );

    let (shutdown_sender, shutdown_receiver) = watch::channel(false);
    let mut workers = JoinSet::new();
    let capacity = Arc::new(Semaphore::new(
        config.max_agents.get().min(coordinators.len()),
    ));
    for coordinator in coordinators {
        workers.spawn(run_worker(
            coordinator,
            capacity.clone(),
            config.poll_interval,
            shutdown_receiver.clone(),
        ));
    }

    tokio::pin!(shutdown_signal);
    let exit_failure: Option<Box<dyn Error>> = tokio::select! {
        result = &mut shutdown_signal => {
            result
                .err()
                .map(|error| Box::new(error) as Box<dyn Error>)
        }
        worker = workers.join_next() => {
            match worker {
                Some(Ok(())) => Some(Box::new(io::Error::other(
                    "an Async Analysis worker exited unexpectedly",
                )) as Box<dyn Error>),
                Some(Err(error)) => Some(Box::new(io::Error::other(format!(
                    "an Async Analysis worker failed: {error}",
                ))) as Box<dyn Error>),
                None => Some(Box::new(io::Error::other(
                    "the Async Analysis worker set became empty",
                )) as Box<dyn Error>),
            }
        }
    };

    tracing::event!(
        target: INSTRUMENTATION_SCOPE,
        tracing::Level::INFO,
        {
            "event.name" = "flaggo.service.stopping",
            "flaggo.operation.outcome" = "success",
        },
        "Async Analysis stopping"
    );
    let _ = shutdown_sender.send(true);
    while let Some(worker) = workers.join_next().await {
        if let Err(error) = worker {
            tracing::event!(
                target: INSTRUMENTATION_SCOPE,
                tracing::Level::ERROR,
                {
                    "flaggo.failure.category" = "internal",
                    "error.type" = std::any::type_name_of_val(&error),
                },
                "Async Analysis worker failed during shutdown"
            );
        }
    }
    let provider_result = provider_shutdown.await;
    for store in stores {
        store.close().await;
    }
    provider_result?;
    tracing::event!(
        target: INSTRUMENTATION_SCOPE,
        tracing::Level::INFO,
        {
            "event.name" = "flaggo.service.stopped",
            "flaggo.operation.outcome" = "success",
        },
        "Async Analysis stopped"
    );
    exit_failure.map_or(Ok(()), Err)
}

async fn run_worker(
    coordinator: AnalysisCoordinator,
    capacity: Arc<Semaphore>,
    poll_interval: std::time::Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut work = interval(poll_interval);
    work.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return;
                }
            }
            _ = work.tick() => {
                let Ok(_permit) = capacity.acquire().await else { return };
                if let Err(error) = coordinator.run_once_until(shutdown.clone()).await {
                        tracing::event!(
                            target: INSTRUMENTATION_SCOPE,
                            tracing::Level::WARN,
                            {
                                "flaggo.failure.category" =
                                    analysis_failure_category(&error),
                                "error.type" = std::any::type_name_of_val(&error),
                            },
                            "Async Analysis polling attempt failed"
                        );
                }
                if *shutdown.borrow() {
                    return;
                }
            }
        }
    }
}

#[must_use]
pub fn service_failure_category(error: &(dyn Error + 'static)) -> &'static str {
    if let Some(error) = error.downcast_ref::<io::Error>() {
        return match error.kind() {
            io::ErrorKind::InvalidInput => "configuration",
            io::ErrorKind::Other => "internal",
            _ => "dependency",
        };
    }
    "dependency"
}
