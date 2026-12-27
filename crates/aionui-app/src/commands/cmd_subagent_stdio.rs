//! `aioncore mcp-subagent-stdio` subcommand: MCP stdio server exposing the
//! `subagent_*` tools to a parent conversation's agent CLI.
//!
//! Mirrors `cmd_team_stdio.rs`: tool calls are forwarded to the per-parent
//! loopback MCP server over 4-byte big-endian length-prefixed JSON-RPC
//! frames. The tool list is declared LOCALLY here (three tools) instead of
//! being fetched over TCP — the parent conversation's server registers the
//! same three names, so the local list stays authoritative and the CLI does
//! not pay an extra round trip before the first tool call.

use std::process::ExitCode;
use std::sync::Arc;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Content, ListToolsResult, Tool};
use rmcp::{schemars, service::ServiceExt, tool, tool_router, transport};
use serde::Deserialize;
use tokio::net::TcpStream;

use aionui_api_types::SubagentMcpStdioConfig;
use aionui_team::mcp::protocol::{read_frame, write_frame};

use crate::commands::error::{CliBoundaryCode, CliBoundaryError, missing_env, parse_required_port};

const SUBCOMMAND: &str = "mcp-subagent-stdio";
const CONNECT_HOST: &str = "127.0.0.1";
const ERR_TCP_CONNECT: &str = "failed to connect to local subagent MCP TCP listener";
const ERR_TCP_WRITE: &str = "failed to write MCP frame to TCP listener";
const ERR_TCP_READ: &str = "failed to read MCP frame from TCP listener";
const ERR_TOOL_REMOTE: &str = "local subagent tool returned an error";
const ERR_TOOL_RESPONSE_UNEXPECTED: &str = "unexpected local subagent tool response";

/// Tool names — must match the server-side registration in
/// `aionui-subagent::mcp`.
const TOOL_NAMES: [&str; 3] = ["subagent_spawn", "subagent_status", "subagent_wait"];

pub async fn run_subagent_stdio() -> ExitCode {
    let env = match SubagentStdioEnv::from_env() {
        Ok(env) => env,
        Err(err) => {
            eprintln!("{}", err.stderr_line());
            return err.exit_code();
        }
    };

    let server = SubagentStdioServer {
        port: env.port,
        token: env.token,
        parent_conversation_id: env.parent_conversation_id,
    };

    let transport = transport::io::stdio();
    match server.serve(transport).await {
        Ok(peer) => {
            if let Err(_e) = peer.waiting().await {
                let err = CliBoundaryError::new(
                    CliBoundaryCode::McpSessionEndedWithError,
                    SUBCOMMAND,
                    "MCP stdio session ended with an error",
                );
                eprintln!("{}", err.stderr_line());
                err.exit_code()
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(_e) => {
            let err = CliBoundaryError::new(
                CliBoundaryCode::McpStdioServeFailed,
                SUBCOMMAND,
                "failed to start MCP stdio server",
            );
            eprintln!("{}", err.stderr_line());
            err.exit_code()
        }
    }
}

#[derive(Clone, Debug)]
struct SubagentStdioEnv {
    port: u16,
    token: String,
    parent_conversation_id: String,
}

impl SubagentStdioEnv {
    fn from_env() -> Result<Self, CliBoundaryError> {
        let port_raw = std::env::var(SubagentMcpStdioConfig::ENV_PORT)
            .map_err(|_| missing_env(SUBCOMMAND, SubagentMcpStdioConfig::ENV_PORT))?;
        let token = std::env::var(SubagentMcpStdioConfig::ENV_TOKEN)
            .map_err(|_| missing_env(SUBCOMMAND, SubagentMcpStdioConfig::ENV_TOKEN))?;
        let parent_conversation_id = std::env::var(SubagentMcpStdioConfig::ENV_PARENT_ID)
            .map_err(|_| missing_env(SUBCOMMAND, SubagentMcpStdioConfig::ENV_PARENT_ID))?;
        Self::from_values(&port_raw, token, parent_conversation_id)
    }

    fn from_values(
        port_raw: &str,
        token: impl Into<String>,
        parent_conversation_id: impl Into<String>,
    ) -> Result<Self, CliBoundaryError> {
        Ok(Self {
            port: parse_required_port(SUBCOMMAND, SubagentMcpStdioConfig::ENV_PORT, port_raw)?,
            token: token.into(),
            parent_conversation_id: parent_conversation_id.into(),
        })
    }
}

#[derive(Clone)]
struct SubagentStdioServer {
    port: u16,
    token: String,
    parent_conversation_id: String,
}

// ---------------------------------------------------------------------------
// Parameter types
// ---------------------------------------------------------------------------

#[derive(Deserialize, schemars::JsonSchema)]
struct SpawnParams {
    /// Self-contained task for the subagent.
    task: String,
    /// Short title (≤40 chars) summarizing the task; shown in the user's
    /// task list. Omit to use the task text.
    #[serde(default)]
    title: Option<String>,
    /// Optional display name.
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct WaitParams {
    /// Wait for this subagent only; omit to wait for all.
    #[serde(default)]
    subagent_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Tool router
// ---------------------------------------------------------------------------

#[tool_router]
impl SubagentStdioServer {
    #[tool(
        name = "subagent_spawn",
        description = "Delegate one self-contained task to a background subagent and continue working in parallel.\n\nThe subagent runs in its own agent process with its own context; it cannot see your conversation. Write the task so it stands alone: include every file path, symbol, and constraint the subagent needs.\n\nReturns immediately with a subagent id — it does NOT wait for the result. Use subagent_wait (or subagent_status) to collect results later.\n\nCall this tool multiple times to run independent tasks in parallel."
    )]
    async fn spawn(&self, Parameters(params): Parameters<SpawnParams>) -> CallToolResult {
        let args = serde_json::json!({
            "task": params.task,
            "title": params.title,
            "name": params.name,
        });
        self.forward_to_tcp("subagent_spawn", &args).await
    }

    #[tool(
        name = "subagent_status",
        description = "List the subagents of this conversation with their current status (starting, running, completed, failed, cancelled)."
    )]
    async fn status(&self) -> CallToolResult {
        self.forward_to_tcp("subagent_status", &serde_json::json!({})).await
    }

    #[tool(
        name = "subagent_wait",
        description = "Block until the given subagent — or all of them when subagent_id is omitted — reaches a terminal state, then return their statuses and results."
    )]
    async fn wait(&self, Parameters(params): Parameters<WaitParams>) -> CallToolResult {
        let args = serde_json::json!({
            "subagent_id": params.subagent_id,
        });
        self.forward_to_tcp("subagent_wait", &args).await
    }
}

#[rmcp::tool_handler(router = Self::tool_router())]
impl rmcp::ServerHandler for SubagentStdioServer {
    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        Ok(ListToolsResult::with_all_items(local_tool_list()))
    }
}

/// The three tools declared locally — same names and schemas as the
/// server-side registration.
fn local_tool_list() -> Vec<Tool> {
    TOOL_NAMES
        .iter()
        .map(|name| {
            let schema = tool_input_schema(name);
            Tool::new(*name, tool_description(name), schema)
        })
        .collect()
}

fn tool_description(name: &str) -> &'static str {
    match name {
        "subagent_spawn" => {
            "Delegate one self-contained task to a background subagent and continue working in parallel. Returns immediately with a subagent id; use subagent_wait to collect results later."
        }
        "subagent_status" => {
            "List the subagents of this conversation with their current status (starting, running, completed, failed, cancelled)."
        }
        "subagent_wait" => {
            "Block until the given subagent — or all of them — reaches a terminal state, then return their statuses and results."
        }
        _ => "",
    }
}

fn tool_input_schema(name: &str) -> Arc<serde_json::Map<String, serde_json::Value>> {
    let value = match name {
        "subagent_spawn" => serde_json::json!({
            "type": "object",
            "properties": {
                "task": { "type": "string", "description": "Self-contained task for the subagent." },
                "title": { "type": "string", "description": "Short title (≤40 chars) summarizing the task; shown in the user's task list. Omit to use the task text." },
                "name": { "type": "string", "description": "Optional display name." },
            },
            "required": ["task"],
        }),
        "subagent_status" => serde_json::json!({ "type": "object", "properties": {} }),
        "subagent_wait" => serde_json::json!({
            "type": "object",
            "properties": {
                "subagent_id": { "type": "string", "description": "Wait for this subagent only; omit to wait for all." },
            },
        }),
        _ => serde_json::json!({ "type": "object", "properties": {} }),
    };
    Arc::new(value.as_object().cloned().unwrap_or_default())
}

// ---------------------------------------------------------------------------
// TCP forwarding
// ---------------------------------------------------------------------------

impl SubagentStdioServer {
    async fn forward_to_tcp(&self, tool_name: &str, args: &serde_json::Value) -> CallToolResult {
        match self.do_forward(tool_name, args).await {
            Ok(result) => tool_success(result),
            Err(err) => {
                eprintln!("{}", err.stderr_line());
                tool_error(err.code(), tool_error_message(err.code()), None, None)
            }
        }
    }

    async fn do_forward(&self, tool_name: &str, args: &serde_json::Value) -> Result<String, CliBoundaryError> {
        let mut stream = TcpStream::connect((CONNECT_HOST, self.port))
            .await
            .map_err(|_| tcp_connect_error(self.port))?;
        stream.set_nodelay(true).ok();

        // initialize with auth
        let init_frame = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "auth_token": self.token,
                "parent_conversation_id": self.parent_conversation_id,
            }
        });
        let init_bytes = serde_json::to_vec(&init_frame).map_err(|_| json_serialize_error())?;
        write_frame(&mut stream, &init_bytes)
            .await
            .map_err(|_| tcp_write_error())?;
        let init_resp = read_frame(&mut stream).await.map_err(|_| tcp_read_error())?;
        let init_text = String::from_utf8_lossy(&init_resp).into_owned();
        parse_json_rpc_success(&init_text)?;

        // tools/call
        let call_frame = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": args,
            }
        });
        let call_bytes = serde_json::to_vec(&call_frame).map_err(|_| json_serialize_error())?;
        write_frame(&mut stream, &call_bytes)
            .await
            .map_err(|_| tcp_write_error())?;
        let resp_bytes = read_frame(&mut stream).await.map_err(|_| tcp_read_error())?;

        let text = String::from_utf8_lossy(&resp_bytes).into_owned();
        parse_tool_response(&text)
    }
}

fn parse_tool_response(text: &str) -> Result<String, CliBoundaryError> {
    let value = serde_json::from_str::<serde_json::Value>(text).map_err(|_| tool_response_unexpected())?;
    if value.get("error").is_some() {
        return Err(remote_tool_error());
    }
    let result = value.get("result").ok_or_else(tool_response_unexpected)?;
    if let Some(result) = result.as_str() {
        return Ok(result.to_owned());
    }
    if result
        .get("isError")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return Err(remote_tool_error());
    }
    if let Some(content) = result.get("content").and_then(serde_json::Value::as_array) {
        let text_parts: Vec<&str> = content
            .iter()
            .filter_map(|item| item.get("text").and_then(serde_json::Value::as_str))
            .collect();
        if !text_parts.is_empty() {
            return Ok(text_parts.join("\n"));
        }
    }
    Err(tool_response_unexpected())
}

fn parse_json_rpc_success(text: &str) -> Result<serde_json::Value, CliBoundaryError> {
    let value = serde_json::from_str::<serde_json::Value>(text).map_err(|_| tool_response_unexpected())?;
    if value.get("error").is_some() {
        return Err(remote_tool_error());
    }
    value.get("result").cloned().ok_or_else(tool_response_unexpected)
}

fn json_serialize_error() -> CliBoundaryError {
    CliBoundaryError::new(CliBoundaryCode::McpJsonSerializeFailed, SUBCOMMAND, ERR_TCP_WRITE)
}

fn tcp_connect_error(port: u16) -> CliBoundaryError {
    CliBoundaryError::new(CliBoundaryCode::McpTcpConnectFailed, SUBCOMMAND, ERR_TCP_CONNECT)
        .with_field("host", CONNECT_HOST)
        .with_field("port", port.to_string())
}

fn tcp_write_error() -> CliBoundaryError {
    CliBoundaryError::new(CliBoundaryCode::McpTcpWriteFailed, SUBCOMMAND, ERR_TCP_WRITE)
}

fn tcp_read_error() -> CliBoundaryError {
    CliBoundaryError::new(CliBoundaryCode::McpTcpReadFailed, SUBCOMMAND, ERR_TCP_READ)
}

fn remote_tool_error() -> CliBoundaryError {
    CliBoundaryError::new(CliBoundaryCode::McpToolRemoteError, SUBCOMMAND, ERR_TOOL_REMOTE)
}

fn tool_response_unexpected() -> CliBoundaryError {
    CliBoundaryError::new(
        CliBoundaryCode::McpToolResponseUnexpected,
        SUBCOMMAND,
        ERR_TOOL_RESPONSE_UNEXPECTED,
    )
}

fn tool_success(text: String) -> CallToolResult {
    CallToolResult::success(vec![Content::text(text)])
}

fn tool_error(
    code: CliBoundaryCode,
    message: &'static str,
    upstream_code: Option<serde_json::Value>,
    domain_code: Option<serde_json::Value>,
) -> CallToolResult {
    let mut structured = serde_json::json!({
        "code": code.as_str(),
        "message": message,
    });
    if let Some(upstream_code) = upstream_code {
        structured["upstreamCode"] = upstream_code;
    }
    if let Some(domain_code) = domain_code {
        structured["domainCode"] = domain_code;
    }
    let mut result = CallToolResult::error(vec![Content::text(message)]);
    result.structured_content = Some(structured);
    result
}

fn tool_error_message(code: CliBoundaryCode) -> &'static str {
    match code {
        CliBoundaryCode::McpJsonSerializeFailed => ERR_TCP_WRITE,
        CliBoundaryCode::McpTcpConnectFailed => ERR_TCP_CONNECT,
        CliBoundaryCode::McpTcpWriteFailed => ERR_TCP_WRITE,
        CliBoundaryCode::McpTcpReadFailed => ERR_TCP_READ,
        CliBoundaryCode::McpToolRemoteError => ERR_TOOL_REMOTE,
        CliBoundaryCode::McpToolResponseUnexpected => ERR_TOOL_RESPONSE_UNEXPECTED,
        _ => "subagent stdio tool forwarding failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_tool_list_matches_server_names() {
        let tools = local_tool_list();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
        assert_eq!(names, ["subagent_spawn", "subagent_status", "subagent_wait"]);
    }

    #[test]
    fn env_parsing_requires_all_three_keys() {
        let env = SubagentStdioEnv::from_values("4242", "tok", "conv-1").unwrap();
        assert_eq!(env.port, 4242);
        assert_eq!(env.token, "tok");
        assert_eq!(env.parent_conversation_id, "conv-1");
    }

    #[test]
    fn env_parsing_rejects_invalid_port() {
        assert!(SubagentStdioEnv::from_values("not-a-port", "tok", "conv-1").is_err());
    }

    #[test]
    fn tool_response_parses_content_text() {
        let payload = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": { "content": [{ "type": "text", "text": "{\"ok\":true}" }] },
        });
        let parsed = parse_tool_response(&payload.to_string()).unwrap();
        assert_eq!(parsed, "{\"ok\":true}");
    }

    #[test]
    fn tool_response_reports_remote_error() {
        let payload = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "error": { "code": -32602, "message": "bad params" },
        });
        assert!(parse_tool_response(&payload.to_string()).is_err());
    }
}
