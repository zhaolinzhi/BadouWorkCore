//! Gateway tests for conversation-level subagents.
//!
//! A subagent conversation is driven by its parent agent's turn. The
//! conversation APIs that would let a user (or a second agent) drive it
//! directly are rejected — while the conversation stays viewable and
//! forkable.

use std::sync::{Arc, Mutex};

use aionui_ai_agent::{AgentError, IWorkerTaskManager};
use aionui_api_types::{CreateConversationRequest, ListMessagesQuery, SendMessageRequest};
use aionui_common::{AgentKillReason, AgentType, TimestampMs};
use aionui_conversation::skill_resolver::SkillResolver;
use aionui_conversation::{ConversationError, ConversationService};
use aionui_db::{SqliteConversationRepository, init_database_memory};
use aionui_realtime::EventBroadcaster;
use serde_json::json;

// ── Test infrastructure ────────────────────────────────────────────

struct TestBroadcaster;

impl EventBroadcaster for TestBroadcaster {
    fn broadcast(&self, _event: aionui_api_types::WebSocketMessage<serde_json::Value>) {}
}

struct NoopTaskManager;

#[async_trait::async_trait]
impl IWorkerTaskManager for NoopTaskManager {
    fn get_task(&self, _: &str) -> Option<aionui_ai_agent::AgentInstance> {
        None
    }
    async fn get_or_build_task(
        &self,
        _: &str,
        _: aionui_ai_agent::types::BuildTaskOptions,
    ) -> Result<aionui_ai_agent::AgentInstance, AgentError> {
        Err(AgentError::internal("noop"))
    }
    fn kill(&self, _: &str, _: Option<AgentKillReason>) -> Result<(), AgentError> {
        Ok(())
    }
    fn kill_and_wait(
        &self,
        _: &str,
        _: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(std::future::ready(()))
    }
    async fn clear(&self) {}
    fn active_count(&self) -> usize {
        0
    }
    fn collect_idle(&self, _: TimestampMs) -> Vec<String> {
        vec![]
    }
}

struct EmptySkillResolver;

#[async_trait::async_trait]
impl SkillResolver for EmptySkillResolver {
    async fn auto_inject_names(&self) -> Vec<String> {
        Vec::new()
    }
    async fn resolve_skills(&self, _: &[String]) -> Vec<aionui_extension::ResolvedAgentSkill> {
        Vec::new()
    }
    async fn link_workspace_skills(
        &self,
        _: &std::path::Path,
        _: &[&str],
        _: &[aionui_extension::ResolvedAgentSkill],
    ) -> usize {
        0
    }
}

fn task_manager() -> Arc<dyn IWorkerTaskManager> {
    Arc::new(NoopTaskManager)
}

async fn setup() -> ConversationService {
    let db = init_database_memory().await.unwrap();
    let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
    let agent_metadata_repo: Arc<dyn aionui_db::IAgentMetadataRepository> =
        Arc::new(aionui_db::SqliteAgentMetadataRepository::new(db.pool().clone()));
    let acp_session_repo: Arc<dyn aionui_db::IAcpSessionRepository> =
        Arc::new(aionui_db::SqliteAcpSessionRepository::new(db.pool().clone()));
    let task_mgr: Arc<dyn IWorkerTaskManager> = Arc::new(NoopTaskManager);
    ConversationService::new(
        std::env::temp_dir(),
        Arc::new(TestBroadcaster),
        Arc::new(EmptySkillResolver),
        task_mgr,
        repo,
        agent_metadata_repo,
        acp_session_repo,
    )
}

const USER_ID: &str = "system_default_user";
const OTHER_USER_ID: &str = "another_user";

fn ensure_test_workspace_path() -> String {
    let workspace = std::env::temp_dir().join("aionui-subagent-gateway-test-project");
    std::fs::create_dir_all(&workspace).unwrap();
    workspace.to_string_lossy().to_string()
}

/// Create a conversation that carries the subagent ownership marker.
async fn create_subagent_conversation(svc: &ConversationService) -> String {
    let workspace = ensure_test_workspace_path();
    let req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "acp",
        "extra": {
            "workspace": workspace,
            "parentConversationId": "conv-parent-1",
            "backend": "claude",
            "session_mode": "bypassPermissions",
            "current_model_id": "claude-sonnet",
        }
    }))
    .unwrap();
    svc.create(USER_ID, req).await.unwrap().id
}

/// Create an ordinary conversation (no subagent marker).
async fn create_plain_conversation(svc: &ConversationService) -> String {
    let workspace = ensure_test_workspace_path();
    let req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "acp",
        "extra": { "workspace": workspace }
    }))
    .unwrap();
    svc.create(USER_ID, req).await.unwrap().id
}

// ── Tests ──────────────────────────────────────────────────────────

/// A direct user send to a subagent conversation is rejected with the
/// dedicated error code (not a generic forbidden).
#[tokio::test]
async fn ordinary_send_to_subagent_conversation_is_rejected() {
    let svc = setup().await;
    let conversation_id = create_subagent_conversation(&svc).await;

    let task_manager_ref = task_manager();
    let error = svc
        .send_message(
            USER_ID,
            &conversation_id,
            SendMessageRequest {
                content: "hello".to_owned(),
                files: Vec::new(),
                inject_skills: Vec::new(),
                hidden: false,
            },
            &task_manager_ref,
        )
        .await
        .expect_err("subagent conversation must reject direct sends");

    match error {
        ConversationError::SubagentRuntimeRequired {
            conversation_id: id,
            parent_conversation_id,
        } => {
            assert_eq!(id, conversation_id);
            assert_eq!(parent_conversation_id, "conv-parent-1");
        }
        other => panic!("expected SubagentRuntimeRequired, got {other:?}"),
    }
}

/// An ordinary conversation is unaffected by the gateway.
#[tokio::test]
async fn ordinary_send_to_plain_conversation_is_not_rejected_by_subagent_gate() {
    let svc = setup().await;
    let conversation_id = create_plain_conversation(&svc).await;

    // The send reaches the runtime layer (which fails on the noop task
    // manager) — the point is that it is NOT rejected by the subagent gate.
    let task_manager_ref = task_manager();
    let result = svc
        .send_message(
            USER_ID,
            &conversation_id,
            SendMessageRequest {
                content: "hello".to_owned(),
                files: Vec::new(),
                inject_skills: Vec::new(),
                hidden: false,
            },
            &task_manager_ref,
        )
        .await;

    if let Err(ConversationError::SubagentRuntimeRequired { .. }) = result {
        panic!("plain conversation must not hit the subagent gate")
    }
}

/// Another user's subagent conversation is not reachable through the gate's
/// parent lookup — the ownership check runs first.
#[tokio::test]
async fn cross_user_send_to_subagent_conversation_is_not_found() {
    let svc = setup().await;
    let conversation_id = create_subagent_conversation(&svc).await;

    let task_manager_ref = task_manager();
    let error = svc
        .send_message(
            OTHER_USER_ID,
            &conversation_id,
            SendMessageRequest {
                content: "hello".to_owned(),
                files: Vec::new(),
                inject_skills: Vec::new(),
                hidden: false,
            },
            &task_manager_ref,
        )
        .await
        .expect_err("cross-user access must fail");

    assert!(
        matches!(error, ConversationError::NotFound { .. }),
        "expected NotFound, got {error:?}"
    );
}

/// The subagent conversation stays readable (viewable) — the gateway blocks
/// driving it, not looking at it.
#[tokio::test]
async fn subagent_conversation_remains_readable() {
    let svc = setup().await;
    let conversation_id = create_subagent_conversation(&svc).await;

    let row = svc
        .get(USER_ID, &conversation_id)
        .await
        .expect("subagent conversation must stay readable");
    assert_eq!(row.id, conversation_id);
}

/// The subagent conversation is not listed as an ordinary chat in the
/// conversation list (it is a child, not a peer) — the marker stays intact.
#[tokio::test]
async fn subagent_conversation_keeps_its_marker() {
    let svc = setup().await;
    let conversation_id = create_subagent_conversation(&svc).await;

    let row = svc.get(USER_ID, &conversation_id).await.unwrap();
    let extra: serde_json::Value = serde_json::from_value(row.extra.clone()).unwrap();
    assert_eq!(
        extra.get("parentConversationId").and_then(|v| v.as_str()),
        Some("conv-parent-1")
    );
}

/// The `AgentType` of a subagent child is inherited from the parent's
/// backend — the gateway does not change the agent kind.
#[tokio::test]
async fn subagent_conversation_keeps_agent_type() {
    let svc = setup().await;
    let conversation_id = create_subagent_conversation(&svc).await;
    let row = svc.get(USER_ID, &conversation_id).await.unwrap();
    assert_eq!(row.r#type, AgentType::Acp);
}

/// Messages of a subagent conversation can be listed (the parent projects
/// results into it, and the user may open it).
#[tokio::test]
async fn subagent_conversation_messages_are_listable() {
    let svc = setup().await;
    let conversation_id = create_subagent_conversation(&svc).await;

    let page = svc
        .list_messages(
            USER_ID,
            &conversation_id,
            ListMessagesQuery {
                limit: Some(20),
                before: None,
                after: None,
                anchor_message_id: None,
                content_mode: None,
            },
        )
        .await
        .expect("message list must work for subagent conversations");
    assert!(page.items.is_empty());
}

/// Mutex-protected helper for the shared broadcaster in tests that need to
/// observe events.
#[allow(dead_code)]
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap()
}
