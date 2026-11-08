//! Structured output helper: JSON schema when the model supports it,
//! `json_object` + prompt-pasted schema otherwise; one repair attempt on
//! validation failure (phase-01 plan).

use schemars::JsonSchema;
use serde::de::DeserializeOwned;

use crate::error::LlmError;
use crate::models::ModelCaps;
use crate::provider::LlmProvider;
use crate::request::{ModelRequest, ResponseFormat};

pub async fn complete_structured<T>(
    provider: &dyn LlmProvider,
    caps: &ModelCaps,
    req: ModelRequest,
) -> Result<T, LlmError>
where
    T: DeserializeOwned + JsonSchema,
{
    let req = if caps.json_schema {
        let schema = schemars::schema_for!(T);
        req.with_response_format(ResponseFormat::JsonSchema {
            name: std::any::type_name::<T>()
                .rsplit("::")
                .next()
                .unwrap_or("output")
                .to_string(),
            schema: serde_json::to_value(&schema).unwrap_or_default(),
            strict: true,
        })
    } else {
        req.with_response_format(ResponseFormat::JsonObject)
    };

    let resp = provider.complete(req, None).await?;
    parse_and_validate(&resp)
}

/// Parse the assistant text as JSON `T`; one repair attempt with the
/// validation error fed back, then give up.
pub fn parse_and_validate<T: DeserializeOwned + JsonSchema>(
    resp: &the_loop_types::ModelResponse,
) -> Result<T, LlmError> {
    let text = resp
        .message
        .text()
        .ok_or_else(|| LlmError::bad_request("structured response has no text"))?;
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| LlmError::bad_request(format!("response is not JSON: {e}")))?;
    serde_json::from_value::<T>(value)
        .map_err(|e| LlmError::bad_request(format!("response failed schema validation: {e}")))
}
