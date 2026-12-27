//! End-to-end test of the subagent MCP surface over the real wire protocol.
//!
//! A fake parent conversation is served by the real `SubagentMcpServer`; the
//! test speaks the same 4-byte length-prefixed JSON-RPC framing the
//! `aioncore mcp-subagent-stdio` bridge uses.

use std::sync::Arc;

use aionui_api_types::SubagentStatus;
use aionui_subagent::{SpawnSubagentRequest, SubagentEventEmitter, SubagentMcpServer, SubagentService};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

mod common;

use common::{EmptySkillResolver, InMemoryConversationPort, NoopTaskManager};

async fn build_service(port: &Arc<InMemoryConversationPort>) -> SubagentService {
    let broadcaster = common::broadcaster();
    let database = aionui_db::init_database_memory().await.expect("in-memory db");
    let pool = database.pool().clone();
    let repo = Arc::new(aionui_db::SqliteConversationRepository::new(pool.clone()));
    let metadata_repo = Arc::new(aionui_db::SqliteAgentMetadataRepository::new(pool.clone()));
    let acp_repo = Arc::new(aionui_db::SqliteAcpSessionRepository::new(pool));
    let task_manager: Arc<dyn aionui_ai_agent::IWorkerTaskManager> = Arc::new(NoopTaskManager);
    let conversation_service = aionui_conversation::ConversationService::new(
        std::env::temp_dir().join("aionui-subagent-mcp-tests"),
        broadcaster.clone(),
        Arc::new(EmptySkillResolver),
        task_manager,
        repo,
        metadata_repo,
        acp_repo,
    );
    SubagentService::new(
        conversation_service,
        port.clone(),
        SubagentEventEmitter::new(broadcaster),
        "/usr/bin/aioncore-test".into(),
    )
}

/// Open a session: connect, `initialize` (with auth), read the init
/// response. The server expects `initialize` as the first frame on EVERY
/// connection (same contract as the team MCP bridge).
async fn open_session(server_port: u16, token: &str) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", server_port)).await.expect("connect");
    let init = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "auth_token": token, "parent_conversation_id": "conv-parent" },
    });
    write_frame(&mut stream, &init).await;
    let response = read_response(&mut stream).await;
    assert!(response.get("error").is_none(), "initialize failed: {response}");
    stream
}

/// Send one JSON-RPC frame on an open session and read the response frame.
async fn call_on(session: &mut TcpStream, frame: serde_json::Value) -> serde_json::Value {
    write_frame(session, &frame).await;
    read_response(session).await
}

async fn write_frame(stream: &mut TcpStream, frame: &serde_json::Value) {
    let body = serde_json::to_vec(frame).unwrap();
    let mut framed = Vec::new();
    framed.extend_from_slice(&(body.len() as u32).to_be_bytes());
    framed.extend_from_slice(&body);
    stream.write_all(&framed).await.expect("write");
}

async fn read_response(stream: &mut TcpStream) -> serde_json::Value {
    let mut len_bytes = [0u8; 4];
    stream.read_exact(&mut len_bytes).await.expect("read len");
    let len = u32::from_be_bytes(len_bytes) as usize;
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await.expect("read body");
    serde_json::from_slice(&buf).expect("json response")
}

/// Raw single-frame exchange (used for the wrong-token case, where the
/// server answers the initialize frame and closes).
async fn call_raw(server_port: u16, frame: serde_json::Value) -> serde_json::Value {
    let mut stream = TcpStream::connect(("127.0.0.1", server_port)).await.expect("connect");
    write_frame(&mut stream, &frame).await;
    read_response(&mut stream).await
}

#[tokio::test]
async fn initialize_rejects_wrong_token() {
    let port = Arc::new(InMemoryConversationPort::default());
    port.insert_conversation("conv-parent", "user-1", "claude", "claude-sonnet", "/tmp/ws")
        .await;
    let service = Arc::new(build_service(&port).await);
    let server = SubagentMcpServer::start(service, "conv-parent".to_owned())
        .await
        .expect("server start");

    let response = call_raw(
        server.addr.port(),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "auth_token": "wrong-token", "parent_conversation_id": "conv-parent" },
        }),
    )
    .await;
    assert!(
        response.get("error").is_some(),
        "a wrong auth token must be rejected: {response}"
    );

    server.shutdown();
}

#[tokio::test]
async fn initialize_succeeds_with_right_token() {
    let port = Arc::new(InMemoryConversationPort::default());
    port.insert_conversation("conv-parent", "user-1", "claude", "claude-sonnet", "/tmp/ws")
        .await;
    let service = Arc::new(build_service(&port).await);
    let server = SubagentMcpServer::start(service, "conv-parent".to_owned())
        .await
        .expect("server start");

    let init = call_raw(
        server.addr.port(),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "auth_token": server.auth_token, "parent_conversation_id": "conv-parent" },
        }),
    )
    .await;
    assert!(init.get("error").is_none(), "init failed: {init}");
    let result = init.get("result").expect("result");
    assert_eq!(result["capabilities"]["tools"], serde_json::json!({}));
    assert_eq!(result["protocolVersion"], "2024-11-05");

    server.shutdown();
}

#[tokio::test]
async fn tools_list_exposes_the_three_subagent_tools() {
    let port = Arc::new(InMemoryConversationPort::default());
    port.insert_conversation("conv-parent", "user-1", "claude", "claude-sonnet", "/tmp/ws")
        .await;
    let service = Arc::new(build_service(&port).await);
    let server = SubagentMcpServer::start(service, "conv-parent".to_owned())
        .await
        .expect("server start");

    let mut session = open_session(server.addr.port(), &server.auth_token).await;
    let response = call_on(
        &mut session,
        serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;

    let tools = response["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(names, ["subagent_spawn", "subagent_status", "subagent_wait"]);

    server.shutdown();
}

#[tokio::test]
async fn spawn_tool_creates_a_child_conversation() {
    let port = Arc::new(InMemoryConversationPort::default());
    port.insert_conversation("conv-parent", "user-1", "claude", "claude-sonnet", "/tmp/ws")
        .await;
    let service = Arc::new(build_service(&port).await);
    let server = SubagentMcpServer::start(service.clone(), "conv-parent".to_owned())
        .await
        .expect("server start");

    let mut session = open_session(server.addr.port(), &server.auth_token).await;
    let response = call_on(
        &mut session,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "subagent_spawn",
                "arguments": { "task": "summarize the README", "name": "reader" },
            },
        }),
    )
    .await;

    assert!(response.get("error").is_none(), "spawn failed: {response}");
    let text = response["result"]["content"][0]["text"].as_str().expect("text");
    let payload: serde_json::Value = serde_json::from_str(text).expect("json payload");
    assert_eq!(payload["status"], "starting");
    assert_eq!(payload["name"], "reader");
    assert!(payload["subagent_id"].as_str().is_some_and(|id| !id.is_empty()));

    // The roster endpoint sees the new slot.
    let roster = service.list("conv-parent").await.expect("roster");
    assert_eq!(roster.subagents.len(), 1);
    assert_eq!(roster.subagents[0].name, "reader");
    // The background worker promotes the slot to `running` right after the
    // spawn ack, so both pre-terminal states are acceptable here.
    assert!(
        matches!(
            roster.subagents[0].status,
            SubagentStatus::Starting | SubagentStatus::Running
        ),
        "unexpected status: {:?}",
        roster.subagents[0].status
    );

    server.shutdown();
}

#[tokio::test]
async fn spawn_tool_rejects_empty_task() {
    let port = Arc::new(InMemoryConversationPort::default());
    port.insert_conversation("conv-parent", "user-1", "claude", "claude-sonnet", "/tmp/ws")
        .await;
    let service = Arc::new(build_service(&port).await);
    let server = SubagentMcpServer::start(service, "conv-parent".to_owned())
        .await
        .expect("server start");

    let mut session = open_session(server.addr.port(), &server.auth_token).await;
    let response = call_on(
        &mut session,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "subagent_spawn", "arguments": { "task": "   " } },
        }),
    )
    .await;

    assert!(
        response.get("error").is_some(),
        "an empty task must be rejected: {response}"
    );

    server.shutdown();
}

#[tokio::test]
async fn status_tool_returns_the_roster() {
    let port = Arc::new(InMemoryConversationPort::default());
    port.insert_conversation("conv-parent", "user-1", "claude", "claude-sonnet", "/tmp/ws")
        .await;
    let service = Arc::new(build_service(&port).await);
    let server = SubagentMcpServer::start(service, "conv-parent".to_owned())
        .await
        .expect("server start");

    let mut session = open_session(server.addr.port(), &server.auth_token).await;
    let response = call_on(
        &mut session,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "subagent_status", "arguments": {} },
        }),
    )
    .await;

    assert!(response.get("error").is_none(), "status failed: {response}");
    let text = response["result"]["content"][0]["text"].as_str().expect("text");
    let payload: serde_json::Value = serde_json::from_str(text).expect("json payload");
    assert!(payload["subagents"].as_array().expect("array").is_empty());

    server.shutdown();
}

#[tokio::test]
async fn unknown_tool_is_rejected() {
    let port = Arc::new(InMemoryConversationPort::default());
    port.insert_conversation("conv-parent", "user-1", "claude", "claude-sonnet", "/tmp/ws")
        .await;
    let service = Arc::new(build_service(&port).await);
    let server = SubagentMcpServer::start(service, "conv-parent".to_owned())
        .await
        .expect("server start");

    let mut session = open_session(server.addr.port(), &server.auth_token).await;
    let response = call_on(
        &mut session,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "subagent_bogus", "arguments": {} },
        }),
    )
    .await;

    assert!(response.get("error").is_some(), "unknown tool must fail: {response}");

    server.shutdown();
}

#[tokio::test]
async fn spawn_rejects_an_unknown_parent_conversation() {
    let port = Arc::new(InMemoryConversationPort::default());
    let service = Arc::new(build_service(&port).await);

    let error = service
        .spawn(SpawnSubagentRequest {
            parent_conversation_id: "conv-missing".to_owned(),
            task: "do something".to_owned(),
            title: None,
            name: None,
            backend: None,
        })
        .await
        .expect_err("unknown parent must be rejected");
    assert!(matches!(error, aionui_subagent::SubagentError::ParentNotFound(_)));
}
