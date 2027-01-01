//! Shared analysis orchestration and capability composition, without local storage or execution.
pub mod capabilities;
pub mod contract_client;
pub mod coordinator;
pub mod observability;
pub mod runs;

pub use capabilities::Capabilities;
pub use coordinator::{AnalysisCoordinator, Clock, CoordinatorConfig, Outcome, SystemClock};
