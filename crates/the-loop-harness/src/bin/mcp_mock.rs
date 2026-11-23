//! Stdio MCP server used by the phase-7 tests. `echo` has no annotations
//! (the client must treat that as unsafe). `hang` sleeps so a short timeout
//! can fail the call.

use rmcp::handler::server::wrapper::Parameters;
use rmcp::{ServiceExt, tool, tool_router, transport::stdio};

#[derive(Clone)]
struct Mock;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct EchoParams {
    text: String,
}

#[tool_router(server_handler)]
impl Mock {
    #[tool(description = "Echo text back")]
    fn echo(&self, Parameters(EchoParams { text }): Parameters<EchoParams>) -> String {
        text
    }

    #[tool(description = "Sleep until the caller times out")]
    async fn hang(&self) -> String {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        "done".into()
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let service = Mock.serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}
