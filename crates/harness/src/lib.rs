//! Agent harness on the host: deployment, model bindings, cache budget, outbox, and the
//! start/pause lifecycle. Records are typed. Fleet-field facts stay in multiplet-spec.
pub mod doc;
pub mod errors;
pub mod system;
#[path = "spec_bridge.rs"]
pub mod spec;
pub mod runtime_inputs;
pub mod modelbackend;
pub mod model_cache;
pub mod host;
pub mod outbox;
pub mod apps;
pub mod harness;
pub mod http_client;
