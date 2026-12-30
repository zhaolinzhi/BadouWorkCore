use crate::shared_kernel::PersistedSessionState;
use agent_client_protocol::schema::v1::{EnvVariable, McpServer, McpServerStdio, NewSessionRequest};
use aionui_api_types::AgentMetadata;
use aionui_api_types::{
    AcpBuildExtra, SUBAGENT_DELEGATION_INSTRUCTIONS, SUBAGENT_MCP_SERVER_NAME, SubagentMcpStdioConfig,
    TEAM_MCP_SERVER_NAME, TeamMcpStdioConfig,
};
use aionui_common::CommandSpec;
use std::path::PathBuf;

/// Pre-computed workspace information.
#[derive(Debug, Clone)]
pub struct WorkspaceInfo {
    pub path: String,
    pub is_custom: bool,
}

/// All pre-computed parameters needed to create and drive an ACP session.
///
/// Assembled once by `assemble_acp_params` in the factory layer; the
/// `AcpAgentManager` reads from this but never mutates it. By front-loading
/// the decision logic (which MCP servers to inject, what preset context to
/// compose) we keep the manager focused on execution + state.
#[derive(Debug, Clone)]
pub struct AcpSessionParams {
    pub conversation_id: String,
    pub user_id: String,
    pub workspace: WorkspaceInfo,
    pub metadata: AgentMetadata,
    pub command_spec: CommandSpec,
    pub config: AcpBuildExtra,
    pub mcp_servers: Vec<McpServer>,
    pub preset_context: Option<String>,
    pub session_snapshot: Option<PersistedSessionState>,
    /// Backend data directory (`AppConfig.data_dir`) used for process
    /// registration and optional prompt diagnostics.
    pub data_dir: PathBuf,
    /// Whether prompt diagnostics should be dumped under `data_dir/prompt-dumps`.
    pub dump_prompts: bool,
}

impl AcpSessionParams {
    /// Build a `NewSessionRequest` using the pre-computed MCP servers.
    pub fn new_session_request(&self) -> NewSessionRequest {
        let req = NewSessionRequest::new(&self.workspace.path);
        if self.mcp_servers.is_empty() {
            req
        } else {
            req.mcp_servers(self.mcp_servers.clone())
        }
    }
}

/// Assemble fully-resolved ACP session params from factory inputs.
///
/// This front-loads all decision logic that was previously scattered across
/// `build_new_session_request`, preset context normalization,
/// and the factory's ACP match arm.
///
/// `user_mcp_servers` are operator-configured MCP servers loaded from the DB
/// by the factory layer; they are appended after the team injection so
/// the agent gets *all* the user's tools on `session/new` (ELECTRON-1JG fix).
#[allow(clippy::too_many_arguments)]
pub async fn assemble_acp_params(
    conversation_id: String,
    user_id: String,
    workspace: WorkspaceInfo,
    metadata: AgentMetadata,
    command_spec: CommandSpec,
    config: AcpBuildExtra,
    user_mcp_servers: Vec<McpServer>,
    session_snapshot: Option<PersistedSessionState>,
    data_dir: PathBuf,
    dump_prompts: bool,
) -> AcpSessionParams {
    let mcp_servers = resolve_mcp_servers(&config, user_mcp_servers);
    let preset_context = compose_preset_context(
        config.preset_context.as_deref(),
        config.subagent_mcp_stdio_config.is_some(),
    );

    AcpSessionParams {
        conversation_id,
        user_id,
        workspace,
        metadata,
        command_spec,
        config,
        mcp_servers,
        preset_context,
        session_snapshot,
        data_dir,
        dump_prompts,
    }
}

/// Determine which MCP servers to inject into `session/new`.
///
/// Layout: `[team?, subagent?, ...user_mcp_servers]`. The user's
/// own enabled MCP servers are always appended on top so a team
/// session still gets the operator's tools.
fn resolve_mcp_servers(config: &AcpBuildExtra, user_mcp_servers: Vec<McpServer>) -> Vec<McpServer> {
    let mut servers: Vec<McpServer> = Vec::new();
    if let Some(cfg) = config.team_mcp_stdio_config.as_ref() {
        servers.push(team_mcp_server(cfg));
    }
    if let Some(cfg) = config.subagent_mcp_stdio_config.as_ref() {
        servers.push(subagent_mcp_server(cfg));
    }
    servers.extend(user_mcp_servers);
    servers
}

/// Compose first-message preset context.
///
/// When the conversation has the subagent bridge, the delegation guidance is
/// appended so the agent knows the `subagent_*` tools exist and when to reach
/// for them — the ACP CLI only sees the tools, not our intent.
fn compose_preset_context(base_preset_context: Option<&str>, subagent_enabled: bool) -> Option<String> {
    let base = base_preset_context
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    match (base, subagent_enabled) {
        (Some(base), true) => Some(format!("{base}\n\n{SUBAGENT_DELEGATION_INSTRUCTIONS}")),
        (Some(base), false) => Some(base),
        (None, true) => Some(SUBAGENT_DELEGATION_INSTRUCTIONS.to_owned()),
        (None, false) => None,
    }
}

fn team_mcp_server(cfg: &TeamMcpStdioConfig) -> McpServer {
    let env = vec![
        EnvVariable::new(TeamMcpStdioConfig::ENV_PORT.to_owned(), cfg.port.to_string()),
        EnvVariable::new(TeamMcpStdioConfig::ENV_TOKEN.to_owned(), cfg.token.clone()),
        EnvVariable::new(TeamMcpStdioConfig::ENV_SLOT_ID.to_owned(), cfg.slot_id.clone()),
    ];
    let stdio = McpServerStdio::new(TEAM_MCP_SERVER_NAME, &cfg.binary_path)
        .args(vec!["mcp-team-stdio".to_owned()])
        .env(env);
    McpServer::Stdio(stdio)
}

/// The conversation-level subagent bridge for a parent conversation.
///
/// Same shape as the team bridge: a stdio MCP server the agent CLI spawns,
/// proxying to the backend's per-parent loopback server over the port + token
/// carried in the environment.
fn subagent_mcp_server(cfg: &SubagentMcpStdioConfig) -> McpServer {
    let env = vec![
        EnvVariable::new(SubagentMcpStdioConfig::ENV_PORT.to_owned(), cfg.port.to_string()),
        EnvVariable::new(SubagentMcpStdioConfig::ENV_TOKEN.to_owned(), cfg.token.clone()),
        EnvVariable::new(
            SubagentMcpStdioConfig::ENV_PARENT_ID.to_owned(),
            cfg.parent_conversation_id.clone(),
        ),
    ];
    let stdio = McpServerStdio::new(SUBAGENT_MCP_SERVER_NAME, &cfg.binary_path)
        .args(vec!["mcp-subagent-stdio".to_owned()])
        .env(env);
    McpServer::Stdio(stdio)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_preset_context_returns_trimmed_base_only() {
        assert_eq!(
            compose_preset_context(Some("  frozen rules  "), false),
            Some("frozen rules".to_owned())
        );
        let result = compose_preset_context(Some("  "), false);
        assert_eq!(result, None);
        assert_eq!(compose_preset_context(None, false), None);
    }

    #[test]
    fn compose_preset_context_adds_the_subagent_guidance_when_the_bridge_is_there() {
        // No base context: the guidance alone still reaches the agent.
        let solo = compose_preset_context(None, true).expect("guidance must be present");
        assert!(solo.contains("subagent_spawn"));
        assert!(solo.contains("subagent_wait"));

        // With a base context the guidance is appended, not replacing it.
        let with_base = compose_preset_context(Some("frozen rules"), true).expect("guidance must be present");
        assert!(with_base.starts_with("frozen rules"));
        assert!(with_base.contains("subagent_spawn"));
    }

    fn user_stdio(name: &str) -> McpServer {
        McpServer::Stdio(McpServerStdio::new(name, "/bin/sh"))
    }

    fn team_cfg() -> TeamMcpStdioConfig {
        TeamMcpStdioConfig {
            team_id: "team-1".into(),
            port: 9999,
            token: "tok".into(),
            slot_id: "slot-lead".into(),
            binary_path: "/bin/backend".into(),
        }
    }

    fn test_metadata() -> AgentMetadata {
        AgentMetadata {
            id: "agent-1".into(),
            icon: None,
            name: "Test ACP".into(),
            name_i18n: None,
            description: None,
            description_i18n: None,
            backend: Some("claude".into()),
            agent_type: aionui_common::AgentType::Acp,
            agent_source: aionui_api_types::AgentSource::Builtin,
            agent_source_info: aionui_api_types::AgentSourceInfo::default(),
            enabled: true,
            available: true,
            command: Some("claude".into()),
            resolved_command: None,
            args: vec![],
            env: vec![],
            native_skills_dirs: None,
            behavior_policy: aionui_api_types::BehaviorPolicy::default(),
            yolo_id: None,
            sort_order: 0,
            team_capable: true,
            last_check_status: None,
            last_check_kind: None,
            last_check_error_code: None,
            last_check_error_message: None,
            last_check_error_details: None,
            last_check_guidance: None,
            last_check_latency_ms: None,
            last_check_at: None,
            last_success_at: None,
            last_failure_at: None,
            handshake: aionui_api_types::AgentHandshake::default(),
            has_command_override: false,
            env_override_key_count: 0,
        }
    }

    #[tokio::test]
    async fn assemble_acp_params_uses_frozen_preset_context_and_snapshot_seeds() {
        let config = AcpBuildExtra {
            backend: Some("claude".into()),
            preset_context: Some("frozen rules".into()),
            skills: vec!["pdf".into()],
            mcp_server_ids: Some(vec!["mcp-docs".into()]),
            team_mcp_stdio_config: Some(team_cfg()),
            ..Default::default()
        };

        let params = assemble_acp_params(
            "conv-1".into(),
            "user-1".into(),
            WorkspaceInfo {
                path: "/tmp/workspace".into(),
                is_custom: false,
            },
            test_metadata(),
            CommandSpec::default(),
            config,
            vec![user_stdio("mcp-docs")],
            None,
            PathBuf::from("/tmp/data"),
            true,
        )
        .await;

        assert!(params.dump_prompts);
        assert_eq!(params.preset_context.as_deref(), Some("frozen rules"));
        assert_eq!(params.config.skills, vec!["pdf"]);
        assert_eq!(
            params.config.mcp_server_ids.as_deref(),
            Some(&["mcp-docs".to_owned()][..])
        );
        assert_eq!(params.mcp_servers.len(), 2);
    }

    #[test]
    fn resolve_mcp_servers_solo_only_gets_user_mcp_servers() {
        let config = AcpBuildExtra {
            backend: Some("claude".into()),
            ..Default::default()
        };
        let servers = resolve_mcp_servers(&config, vec![user_stdio("mcp-docs")]);
        assert_eq!(servers.len(), 1);
        match &servers[0] {
            McpServer::Stdio(s) => assert_eq!(s.name, "mcp-docs"),
            _ => panic!("expected user stdio server"),
        }
    }

    #[test]
    fn resolve_mcp_servers_team_session_keeps_team_mcp_before_user_mcp() {
        let config = AcpBuildExtra {
            backend: Some("claude".into()),
            team_mcp_stdio_config: Some(team_cfg()),
            ..Default::default()
        };
        let servers = resolve_mcp_servers(&config, vec![user_stdio("mcp-docs")]);
        assert_eq!(servers.len(), 2);
        match &servers[0] {
            McpServer::Stdio(s) => {
                assert_eq!(s.name, TEAM_MCP_SERVER_NAME);
                assert_eq!(s.args, vec!["mcp-team-stdio".to_owned()]);
            }
            _ => panic!("expected stdio"),
        }
        match &servers[1] {
            McpServer::Stdio(s) => assert_eq!(s.name, "mcp-docs"),
            _ => panic!("expected stdio"),
        }
    }

    /// The pre-fix bug: with no team configured and an empty
    /// user-server list, the payload is empty. This is the *no-fix*
    /// scenario and remains valid (no MCP configured anywhere).
    #[test]
    fn resolve_mcp_servers_empty_when_nothing_configured() {
        let config = AcpBuildExtra {
            backend: Some("claude".into()),
            ..Default::default()
        };
        let servers = resolve_mcp_servers(&config, Vec::new());
        assert!(servers.is_empty());
    }

    fn subagent_cfg() -> SubagentMcpStdioConfig {
        SubagentMcpStdioConfig {
            parent_conversation_id: "conv-parent".into(),
            port: 45678,
            token: "tok".into(),
            binary_path: "/bin/backend".into(),
        }
    }

    /// The conversation-level subagent bridge reaches `session/new` as a stdio
    /// MCP server, ahead of the user's own servers.
    #[test]
    fn resolve_mcp_servers_injects_subagent_bridge_before_user_servers() {
        let config = AcpBuildExtra {
            backend: Some("claude".into()),
            subagent_mcp_stdio_config: Some(subagent_cfg()),
            ..Default::default()
        };
        let servers = resolve_mcp_servers(&config, vec![user_stdio("mcp-docs")]);
        assert_eq!(servers.len(), 2);
        match &servers[0] {
            McpServer::Stdio(s) => {
                assert_eq!(s.name, SUBAGENT_MCP_SERVER_NAME);
                assert_eq!(s.args, vec!["mcp-subagent-stdio".to_owned()]);
            }
            _ => panic!("expected stdio"),
        }
        match &servers[1] {
            McpServer::Stdio(s) => assert_eq!(s.name, "mcp-docs"),
            _ => panic!("expected stdio"),
        }
    }

    /// A team session and a subagent session are mutually exclusive in
    /// practice, but the ordering rule must stay deterministic: team bridge
    /// first, then subagent bridge, then the user's servers.
    #[test]
    fn resolve_mcp_servers_orders_team_then_subagent_then_user_servers() {
        let config = AcpBuildExtra {
            backend: Some("claude".into()),
            team_mcp_stdio_config: Some(team_cfg()),
            subagent_mcp_stdio_config: Some(subagent_cfg()),
            ..Default::default()
        };
        let servers = resolve_mcp_servers(&config, vec![user_stdio("mcp-docs")]);
        assert_eq!(servers.len(), 3);
        let names: Vec<&str> = servers
            .iter()
            .map(|server| match server {
                McpServer::Stdio(s) => s.name.as_str(),
                _ => "other",
            })
            .collect();
        assert_eq!(names, vec![TEAM_MCP_SERVER_NAME, SUBAGENT_MCP_SERVER_NAME, "mcp-docs"]);
    }
}
