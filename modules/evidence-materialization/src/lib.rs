mod builtin;
mod candidate;
mod decoder;
mod materializer;
mod projector;

pub use decoder::{DecodedBatch, DecoderDiagnostic, decode_batch};
pub use materializer::{
    EvidenceMaterializer, MaterializerError, MaterializerHealth, MaterializerRunResult,
};
pub use projector::project_batch;

pub const MATERIALIZER_VERSION: &str = "4";
pub const DECODER_VERSION: &str = "6";
pub const IDENTITY_VERSION: &str = "7";
pub const PROJECTION_VERSION: &str = "5";
pub const ROUTING_VERSION: &str = "2";
