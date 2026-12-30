//! Per-parent MCP server exposing the `subagent_*` tool surface to the
//! parent conversation's agent CLI (via the `aioncore mcp-subagent-stdio`
//! bridge).
//!
//! Wire protocol mirrors `aionui-team::mcp` (4-byte big-endian length-prefixed
//! JSON-RPC frames on a loopback TCP listener, token-authenticated `initialize`
//! handshake) with two deliberate fixes over the team server:
//! - the reader loops until the frame is complete (no 64 KiB single-read cap);
//! - the auth token compares in constant time.

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use aionui_api_types::SubagentMcpStdioConfig;

use crate::error::SubagentError;
use crate::service::SubagentService;

pub mod protocol {
    // Re-exported frame helpers with the same wire shape as the team MCP
    // protocol; kept local so the subagent server has no aionui-team dependency.
    use serde::{Deserialize, Serialize};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct JsonRpcRequest {
        pub jsonrpc: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub id: Option<u64>,
        pub method: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub params: Option<serde_json::Value>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct JsonRpcResponse {
        pub jsonrpc: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub id: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub result: Option<serde_json::Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub error: Option<JsonRpcError>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct JsonRpcError {
        pub code: i64,
        pub message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub data: Option<serde_json::Value>,
    }

    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;

    pub const PROTOCOL_VERSION: &str = "2024-11-05";
    pub const SERVER_NAME: &str = "aionui-subagent-mcp";
    pub const SERVER_VERSION: &str = "1.0.0";

    impl JsonRpcResponse {
        pub fn success(id: Option<u64>, result: serde_json::Value) -> Self {
            Self {
                jsonrpc: "2.0".into(),
                id,
                result: Some(result),
                error: None,
            }
        }

        pub fn error(id: Option<u64>, code: i64, message: impl Into<String>) -> Self {
            Self {
                jsonrpc: "2.0".into(),
                id,
                result: None,
                error: Some(JsonRpcError {
                    code,
                    message: message.into(),
                    data: None,
                }),
            }
        }
    }

    /// Read one 4-byte-big-endian-length-prefixed JSON frame.
    ///
    /// Unlike a single fixed-buffer read, this loops until exactly `len` bytes
    /// arrive, so frames larger than one TCP segment (long tasks, big rosters)
    /// are handled correctly.
    pub async fn read_frame(stream: &mut tokio::net::TcpStream) -> std::io::Result<Option<JsonRpcRequest>> {
        let mut len_bytes = [0u8; 4];
        if !read_exact_or_eof(stream, &mut len_bytes).await? {
            return Ok(None);
        }
        let len = u32::from_be_bytes(len_bytes) as usize;
        if len > 16 * 1024 * 1024 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "frame too large"));
        }
        let mut buf = vec![0u8; len];
        if !read_exact_or_eof(stream, &mut buf).await? {
            return Ok(None);
        }
        serde_json::from_slice(&buf)
            .map(Some)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    async fn read_exact_or_eof(stream: &mut tokio::net::TcpStream, buf: &mut [u8]) -> std::io::Result<bool> {
        let mut filled = 0;
        while filled < buf.len() {
            let read = stream.read(&mut buf[filled..]).await?;
            if read == 0 {
                if filled == 0 {
                    return Ok(false); // clean EOF before any bytes
                }
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated frame",
                ));
            }
            filled += read;
        }
        Ok(true)
    }

    /// Read one 4-byte-big-endian-length-prefixed JSON frame as a RESPONSE.
    ///
    /// Test/bridge-side counterpart of [`read_frame`]; same length-prefix
    /// framing, same completeness guarantee.
    #[cfg(test)]
    pub(crate) async fn read_response(stream: &mut tokio::net::TcpStream) -> std::io::Result<Option<JsonRpcResponse>> {
        let mut len_bytes = [0u8; 4];
        if !read_exact_or_eof(stream, &mut len_bytes).await? {
            return Ok(None);
        }
        let len = u32::from_be_bytes(len_bytes) as usize;
        if len > 16 * 1024 * 1024 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "frame too large"));
        }
        let mut buf = vec![0u8; len];
        if !read_exact_or_eof(stream, &mut buf).await? {
            return Ok(None);
        }
        serde_json::from_slice(&buf)
            .map(Some)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    /// Write one length-prefixed JSON frame.
    pub async fn write_frame(stream: &mut tokio::net::TcpStream, value: &JsonRpcResponse) -> std::io::Result<()> {
        let body = serde_json::to_vec(value).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let mut frame = Vec::with_capacity(4 + body.len());
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        stream.write_all(&frame).await
    }
}

/// Loopback MCP server for one parent conversation.
#[derive(Clone)]
pub struct SubagentMcpServer {
    pub addr: SocketAddr,
    pub auth_token: String,
    shutdown_tx: watch::Sender<bool>,
}

impl SubagentMcpServer {
    /// Bind a loopback listener and start accepting.
    pub async fn start(service: Arc<SubagentService>, parent_conversation_id: String) -> Result<Self, SubagentError> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| SubagentError::internal(format!("failed to bind subagent MCP listener: {e}")))?;
        let addr = listener
            .local_addr()
            .map_err(|e| SubagentError::internal(format!("failed to get local addr: {e}")))?;

        let auth_token = aionui_common::generate_id();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        tokio::spawn(accept_loop(
            listener,
            service,
            parent_conversation_id.clone(),
            auth_token.clone(),
            shutdown_rx,
        ));

        info!(
            port = addr.port(),
            parent_conversation_id = %parent_conversation_id,
            "subagent MCP server started"
        );

        Ok(Self {
            addr,
            auth_token,
            shutdown_tx,
        })
    }

    /// Stdio config to persist into the parent conversation's extra.
    pub fn stdio_config(&self, parent_conversation_id: &str, binary_path: &str) -> SubagentMcpStdioConfig {
        SubagentMcpStdioConfig {
            parent_conversation_id: parent_conversation_id.to_owned(),
            port: self.addr.port(),
            token: self.auth_token.clone(),
            binary_path: binary_path.to_owned(),
        }
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

async fn accept_loop(
    listener: TcpListener,
    service: Arc<SubagentService>,
    parent_conversation_id: String,
    auth_token: String,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer)) => {
                        let service = service.clone();
                        let parent = parent_conversation_id.clone();
                        let token = auth_token.clone();
                        tokio::spawn(async move {
                            if let Err(err) = handle_connection(stream, service, parent, token).await {
                                debug!(peer = %peer, error = %err, "subagent MCP connection closed");
                            }
                        });
                    }
                    Err(err) => {
                        warn!(error = %err, "subagent MCP accept failed");
                    }
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    debug!("subagent MCP server shutting down");
                    return;
                }
            }
        }
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    service: Arc<SubagentService>,
    parent_conversation_id: String,
    auth_token: String,
) -> std::io::Result<()> {
    // First frame must be `initialize` with the auth token.
    let Some(request) = protocol::read_frame(&mut stream).await? else {
        return Ok(());
    };
    if request.method != "initialize" {
        let response =
            protocol::JsonRpcResponse::error(request.id, protocol::INVALID_REQUEST, "expected 'initialize' first");
        return protocol::write_frame(&mut stream, &response).await;
    }
    let token = request
        .params
        .as_ref()
        .and_then(|p| p.get("auth_token"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !constant_time_eq(token.as_bytes(), auth_token.as_bytes()) {
        let response = protocol::JsonRpcResponse::error(
            request.id,
            protocol::INVALID_REQUEST,
            "authentication failed: invalid auth_token",
        );
        return protocol::write_frame(&mut stream, &response).await;
    }
    let init = protocol::JsonRpcResponse::success(
        request.id,
        serde_json::json!({
            "protocolVersion": protocol::PROTOCOL_VERSION,
            "serverInfo": { "name": protocol::SERVER_NAME, "version": protocol::SERVER_VERSION },
            "capabilities": { "tools": {} },
        }),
    );
    protocol::write_frame(&mut stream, &init).await?;

    // Then serve tools/list and tools/call until the peer closes.
    while let Some(request) = protocol::read_frame(&mut stream).await? {
        let response = match request.method.as_str() {
            "notifications/initialized" => protocol::JsonRpcResponse::success(request.id, serde_json::json!({})),
            "tools/list" => tools_list_response(request.id),
            "tools/call" => handle_tool_call(&request, &service, &parent_conversation_id).await,
            other => protocol::JsonRpcResponse::error(
                request.id,
                protocol::METHOD_NOT_FOUND,
                format!("unknown method: {other}"),
            ),
        };
        protocol::write_frame(&mut stream, &response).await?;
    }
    Ok(())
}

/// Tool names must stay within the wire-level 64-char bound
/// (`mcp__<server>__<tool>`), see the api-types regression test.
const TOOL_NAMES: [&str; 3] = ["subagent_spawn", "subagent_status", "subagent_wait"];

fn tools_list_response(id: Option<u64>) -> protocol::JsonRpcResponse {
    let tools = TOOL_NAMES
        .iter()
        .map(|name| {
            serde_json::json!({
                "name": name,
                "description": tool_description(name),
                "inputSchema": tool_input_schema(name),
            })
        })
        .collect::<Vec<_>>();
    protocol::JsonRpcResponse::success(id, serde_json::json!({ "tools": tools }))
}

fn tool_description(name: &str) -> &'static str {
    match name {
        "subagent_spawn" => {
            "Delegate one self-contained piece of work to a background subagent and continue immediately. \
             Use it whenever the request contains two or more independent parts (several files or modules, \
             research plus implementation, several parallel questions) — delegating them is usually better \
             than doing everything yourself. \
             Arguments: `task` (required) is a self-contained brief with the goal, every piece of context or \
             path the subagent needs and the acceptance criteria (the subagent sees nothing else); \
             `title` (optional) is a short human-readable summary of at most 40 characters in the user's \
             language, shown in the user's task list; `name` (optional) is a display name. \
             The call returns a subagent id right away — call `subagent_wait` to collect the results. \
             Do not re-do delegated work yourself, and do not spawn further subagents for work that is \
             already delegated: delegate once, then collect."
        }
        "subagent_status" => {
            "List this conversation's subagents with their current status. Use it to check on delegated work; \
             prefer `subagent_wait` when you only want to wait for the results."
        }
        "subagent_wait" => {
            "Block until the given subagent (or every subagent when `subagent_id` is omitted) reaches a \
             terminal state, then return the roster with the results. Call this after spawning instead of \
             polling or finishing the delegated work yourself. \
             Once the roster shows every subagent in a terminal state, the delegation is complete: write \
             the final answer by consolidating the subagents' results and end your turn — do not continue \
             with more tool calls, verification work of your own, or new subagents."
        }
        _ => "",
    }
}

fn tool_input_schema(name: &str) -> serde_json::Value {
    match name {
        "subagent_spawn" => serde_json::json!({
            "type": "object",
            "properties": {
                "task": { "type": "string", "description": "Self-contained brief for the subagent: the goal, every context/path it needs, and the acceptance criteria. It sees nothing else." },
                "title": { "type": "string", "description": "Short title (≤40 chars, in the user's language) summarizing the task; shown in the user's task list. Omit to use the task text." },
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
    }
}

async fn handle_tool_call(
    request: &protocol::JsonRpcRequest,
    service: &Arc<SubagentService>,
    parent_conversation_id: &str,
) -> protocol::JsonRpcResponse {
    let params = request.params.as_ref();
    let tool_name = params
        .and_then(|p| p.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let arguments = params.and_then(|p| p.get("arguments")).cloned();

    let result = match tool_name {
        "subagent_spawn" => {
            let task = arguments
                .as_ref()
                .and_then(|a| a.get("task"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let name = arguments
                .as_ref()
                .and_then(|a| a.get("name"))
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            let title = arguments
                .as_ref()
                .and_then(|a| a.get("title"))
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            match service
                .spawn(crate::service::SpawnSubagentRequest {
                    parent_conversation_id: parent_conversation_id.to_owned(),
                    task: task.to_owned(),
                    title,
                    name,
                    backend: None,
                })
                .await
            {
                Ok(ack) => serde_json::json!({
                    "subagent_id": ack.subagent_id,
                    "conversation_id": ack.conversation_id,
                    "name": ack.name,
                    "status": "starting",
                    "message": "Subagent accepted; use subagent_wait to block for its result.",
                }),
                Err(err) => return tool_error_response(request.id, &err),
            }
        }
        "subagent_status" => match service.list(parent_conversation_id).await {
            Ok(roster) => serde_json::json!({ "subagents": roster.subagents }),
            Err(err) => return tool_error_response(request.id, &err),
        },
        "subagent_wait" => {
            let subagent_id = arguments
                .as_ref()
                .and_then(|a| a.get("subagent_id"))
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            match service.wait(parent_conversation_id, subagent_id.as_deref()).await {
                Ok(roster) => {
                    // The `note` tells the model what to do once the roster
                    // is complete; each entry's `result` carries the
                    // subagent's actual output, which is what the model
                    // needs to consolidate the delegated work.
                    let mut payload = serde_json::json!({ "subagents": roster.subagents });
                    if let Some(note) = roster.note.as_deref() {
                        payload["note"] = serde_json::Value::String(note.to_owned());
                    }
                    payload
                }
                Err(err) => return tool_error_response(request.id, &err),
            }
        }
        other => {
            return protocol::JsonRpcResponse::error(
                request.id,
                protocol::INVALID_REQUEST,
                format!("unknown tool: {other}"),
            );
        }
    };

    protocol::JsonRpcResponse::success(
        request.id,
        serde_json::json!({
            "content": [{ "type": "text", "text": serde_json::to_string(&result).unwrap_or_default() }],
            "isError": false,
        }),
    )
}

fn tool_error_response(id: Option<u64>, err: &SubagentError) -> protocol::JsonRpcResponse {
    let code = match err {
        SubagentError::NotFound(_) | SubagentError::ParentNotFound(_) => protocol::INVALID_PARAMS,
        SubagentError::BadRequest(_) => protocol::INVALID_PARAMS,
        SubagentError::Busy(_) | SubagentError::Forbidden(_) => protocol::INVALID_REQUEST,
        SubagentError::Internal(_) => protocol::INTERNAL_ERROR,
    };
    protocol::JsonRpcResponse::error(id, code, err.to_string())
}

/// Constant-time byte comparison (the token is a local loopback secret, but
/// comparing it in `!=` style leaks length/timing; keep it constant-time).
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (l, r) in left.iter().zip(right.iter()) {
        diff |= l ^ r;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn constant_time_eq_matches_plain_comparison() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(constant_time_eq(b"", b""));
    }

    #[tokio::test]
    async fn tools_list_exposes_three_tools() {
        let response = tools_list_response(Some(1));
        let tools = response.result.unwrap()["tools"].as_array().unwrap().clone();
        assert_eq!(tools.len(), 3);
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(names, ["subagent_spawn", "subagent_status", "subagent_wait"]);
    }

    #[test]
    fn spawn_description_tells_the_model_when_to_delegate() {
        // The description is the only thing the model sees about WHEN to use
        // the tool — without the guidance it keeps doing the work itself.
        let description = tool_description("subagent_spawn");
        assert!(description.contains("independent"), "got: {description}");
        assert!(description.contains("subagent_wait"), "got: {description}");
        assert!(description.contains("title"), "got: {description}");
        assert!(description.contains("self-contained"), "got: {description}");
        // The parent agent must not re-do or re-delegate delegated work.
        assert!(description.contains("already delegated"), "got: {description}");
    }

    #[test]
    fn wait_description_tells_the_model_to_finish_after_terminal_states() {
        // Without this, the model keeps churning after the roster returns:
        // observed behaviour was long-running follow-up work (or no summary
        // at all) instead of a consolidated final answer.
        let description = tool_description("subagent_wait");
        assert!(description.contains("terminal state"), "got: {description}");
        assert!(description.contains("final answer"), "got: {description}");
        assert!(description.contains("end your turn"), "got: {description}");
        assert!(description.contains("new subagents"), "got: {description}");
    }

    #[tokio::test]
    async fn frame_roundtrip_via_tcp() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = protocol::read_frame(&mut stream).await.unwrap().unwrap();
            let response =
                protocol::JsonRpcResponse::success(request.id, serde_json::json!({ "echo": request.method }));
            protocol::write_frame(&mut stream, &response).await.unwrap();
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let request = protocol::JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: Some(7),
            method: "tools/list".into(),
            params: None,
        };
        let body = serde_json::to_vec(&request).unwrap();
        let mut frame = Vec::new();
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        client.write_all(&frame).await.unwrap();

        let response = protocol::read_response(&mut client).await.unwrap().unwrap();
        assert_eq!(response.id, Some(7));
        assert_eq!(response.result.unwrap()["echo"], "tools/list");
        server.await.unwrap();
    }

    /// A frame larger than 64 KiB must survive the looped reader (the team
    /// server's single fixed-buffer read would truncate it).
    #[tokio::test]
    async fn large_frame_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = protocol::read_frame(&mut stream).await.unwrap().unwrap();
            let big = "x".repeat(200 * 1024);
            let response = protocol::JsonRpcResponse::success(request.id, serde_json::json!({ "len": big.len() }));
            protocol::write_frame(&mut stream, &response).await.unwrap();
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let big = "y".repeat(200 * 1024);
        let request = protocol::JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: Some(1),
            method: "big".into(),
            params: Some(serde_json::json!({ "blob": big })),
        };
        let body = serde_json::to_vec(&request).unwrap();
        assert!(body.len() > 64 * 1024, "test requires a >64KiB frame");
        let mut frame = Vec::new();
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        // Write in small chunks to force multi-segment reads on the server side.
        for chunk in frame.chunks(4096) {
            client.write_all(chunk).await.unwrap();
        }

        let response = protocol::read_response(&mut client).await.unwrap().unwrap();
        assert_eq!(response.result.unwrap()["len"], 200 * 1024);
        server.await.unwrap();
    }
}
