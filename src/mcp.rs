//! The app's MCP server: offers the tools in `tools.rs` to Claude Code (or
//! any MCP client) over streamable HTTP.
//!
//! It listens on `127.0.0.1` only. The tools themselves, and their rules
//! for reads and writes, are shared with the chat in the query panel.

use rmcp::model::{CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};

use crate::tools::{self, Caller, ToolError};

pub use crate::tools::{Shared, WindowCommand, WindowState};

/// Serves the tools at `http://127.0.0.1:<port>/mcp` until the process ends.
pub async fn serve(shared: Shared, port: u16) -> Result<(), crate::Error> {
    let service: StreamableHttpService<Explorer, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(Explorer { shared: shared.clone() }),
        Default::default(),
        StreamableHttpServerConfig::default(),
    );
    let router = axum::Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| format!("could not listen on 127.0.0.1:{port}: {e}"))?;
    tracing::info!(port, "MCP server listening on http://127.0.0.1:{port}/mcp");
    axum::serve(listener, router).await?;
    Ok(())
}

/// One MCP session's view of the app.
#[derive(Clone)]
pub struct Explorer {
    shared: Shared,
}

fn as_mcp_tool(spec: tools::ToolSpec) -> Tool {
    Tool::new(spec.name, spec.description, spec.input_schema)
}

impl ServerHandler for Explorer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(tools::INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(tools::specs().into_iter().map(as_mcp_tool).collect()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        tools::specs().into_iter().find(|s| s.name == name).map(as_mcp_tool)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let arguments = request.arguments.map(serde_json::Value::Object).unwrap_or_default();
        match tools::call(&self.shared, Caller::ClaudeCode, &request.name, arguments).await {
            Ok(output) => {
                let content = vec![ContentBlock::text(output.text)];
                Ok(CallToolResponse::Complete(if output.is_error {
                    CallToolResult::error(content)
                } else {
                    CallToolResult::success(content)
                }))
            }
            Err(ToolError::InvalidParams(m)) => Err(McpError::invalid_params(m, None)),
            Err(ToolError::Internal(m)) => Err(McpError::internal_error(m, None)),
        }
    }
}
