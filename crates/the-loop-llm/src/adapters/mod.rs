//! Provider adapters.

pub mod cassette;
pub mod commandcode;
pub mod mock;
pub mod openai_compat;

pub use commandcode::CommandCodeProvider;
pub use mock::MockLlmProvider;
pub use openai_compat::OpenAiCompatibleProvider;
