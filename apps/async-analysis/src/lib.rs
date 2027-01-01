pub mod config;
pub use flaggo_analysis_application::{contract_client, coordinator, observability};
pub mod service;

pub use coordinator::{AnalysisCoordinator, Clock, CoordinatorConfig, Outcome, SystemClock};
