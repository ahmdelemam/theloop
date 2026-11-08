//! Provider-agnostic LLM layer.
//!
//! The harness talks to models exclusively through [`LlmProvider`]; adapters
//! translate canonical types to provider wire formats and back. Default
//! adapter: [`adapters::CommandCodeProvider`] (OpenAI-compatible gateway).

pub mod adapters;
pub mod config;
pub mod error;
pub mod factory;
pub mod models;
pub mod provider;
pub mod request;
pub mod retry;
pub mod structured;
pub mod wire;

pub use config::{CommandCodeConfig, LlmConfig, OpenAiCompatConfig};
pub use error::{LlmError, LlmErrorKind};
pub use factory::build_provider;
pub use models::{ModelCaps, ModelEntry, ModelInfo, ModelRegistry, PricePerMtok, Roles};
pub use provider::{DeltaSink, LlmProvider};
pub use request::{ModelRequest, ReasoningEffort, ResponseFormat, ToolChoice, ToolSpecWire};
pub use the_loop_types::{ContentBlock, Message, ModelResponse, StopReason, Usage};

pub use adapters::mock::MockLlmProvider;
