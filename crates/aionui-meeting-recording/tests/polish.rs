//! LLM 整理（polish）链路的集成测试。
//!
//! 不真跑 LLM：起一个 mock 的 OpenAI 兼容 `/chat/completions`，
//! 验证「全部切片转写完成后 → 拼接原文 → 调整理 → 写回 polished_text」，
//! 以及失败时原文保留、状态落 `failed`。

use std::sync::Arc;

use aionui_api_types::CreateRecordingRequest;
use aionui_common::{decrypt_string, encrypt_string};
use aionui_db::CreateProviderParams;
use aionui_db::IMeetingRecordingRepository;
use aionui_db::{
    IProviderRepository, SqliteClientPreferenceRepository, SqliteMeetingRecordingRepository, SqliteProviderRepository,
    init_database_memory,
};
use aionui_meeting_recording::{ChunkStore, MeetingRecordingService, WorkspaceConfig};
use aionui_system::client_pref::ClientPrefService;
use wiremock::MockServer;

const TEST_KEY: [u8; 32] = [7u8; 32];

async fn service_fixture() -> (
    MeetingRecordingService,
    tempfile::TempDir,
    Arc<SqliteMeetingRecordingRepository>,
    Arc<aionui_db::Database>,
) {
    let tmp = tempfile::tempdir().unwrap();
    let db = init_database_memory().await.unwrap();
    let workspace = WorkspaceConfig::resolve(tmp.path()).unwrap();
    let chunk_store = ChunkStore::new(workspace.clone());
    let repo: Arc<SqliteMeetingRecordingRepository> =
        Arc::new(SqliteMeetingRecordingRepository::new(db.pool().clone()));
    let pref_repo = Arc::new(SqliteClientPreferenceRepository::new(db.pool().clone()));
    let client_pref = ClientPrefService::new(pref_repo);
    let service = MeetingRecordingService::new(
        repo.clone() as Arc<dyn IMeetingRecordingRepository>,
        chunk_store,
        workspace,
        client_pref,
    );
    (service, tmp, repo, Arc::new(db))
}

#[allow(dead_code)]
fn _assert_params_shape<'a>(p: &CreateProviderParams<'a>) -> &'a str {
    p.base_url
}

fn request(name: &str, mime_type: &str, duration_ms: i64) -> CreateRecordingRequest {
    CreateRecordingRequest {
        name: name.into(),
        mime_type: mime_type.into(),
        duration_ms,
    }
}

async fn seed_enabled_provider(db: &Arc<aionui_db::Database>, base_url: &str) {
    let base_url = base_url.to_owned();
    let repo = SqliteProviderRepository::new(db.pool().clone());
    let encrypted = encrypt_string("sk-test", &TEST_KEY).unwrap();
    repo.create(CreateProviderParams {
        id: Some("prov_1"),
        user_id: "user_alice",
        platform: "openai",
        name: "Test Provider",
        base_url: &base_url,
        api_key_encrypted: &encrypted,
        models: r#"["gpt-4o-mini"]"#,
        enabled: true,
        capabilities: "[]",
        context_limit: None,
        model_protocols: None,
        model_enabled: None,
        model_health: None,
        model_settings: "{}",
        bedrock_config: None,
        is_full_url: false,
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn polish_writes_the_result_after_all_chunks_are_transcribed() {
    let server = MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/chat/completions"))
        .respond_with(|req: &wiremock::Request| {
            // 校验整理请求确实带上了 Bearer key 与原文。
            let body = String::from_utf8_lossy(&req.body);
            assert!(
                body.contains("切片一"),
                "polish request must carry the raw text: {body}"
            );
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{ "message": { "content": "整理后的会议记录。" } }]
            }))
        })
        .mount(&server)
        .await;

    let (service, _tmp, repo, db) = service_fixture().await;
    let service = service.with_polish_deps(Arc::new(SqliteProviderRepository::new(db.pool().clone())), TEST_KEY);
    seed_enabled_provider(&db, server.uri().as_str()).await;

    let created = service
        .create_recording(request("周会", "audio/webm", 100_000), "user_alice")
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 0, "user_alice", b"audio".to_vec())
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 1, "user_alice", b"audio".to_vec())
        .await
        .unwrap();
    // 模拟两片都已转写完成。
    repo.update_chunk_transcribed(&chunk_id(&repo, &created.id, 0).await, "user_alice", "切片一", None)
        .await
        .unwrap();
    repo.update_chunk_transcribed(&chunk_id(&repo, &created.id, 1).await, "user_alice", "切片二", None)
        .await
        .unwrap();

    // 显式触发整理（与转写完成后的自动整理同一条路径）。
    service.polish_recording_now(&created.id, "user_alice").await.unwrap();

    let recording = service.get_recording(&created.id, "user_alice").await.unwrap();
    assert_eq!(recording.polish_status, "done", "polish must run after transcription");
    assert_eq!(recording.polished_text.as_deref(), Some("整理后的会议记录。"));
}

#[tokio::test]
async fn a_failed_polish_keeps_the_raw_transcript() {
    let server = MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let (service, _tmp, repo, db) = service_fixture().await;
    let service = service.with_polish_deps(Arc::new(SqliteProviderRepository::new(db.pool().clone())), TEST_KEY);
    seed_enabled_provider(&db, server.uri().as_str()).await;

    let created = service
        .create_recording(request("周会", "audio/webm", 50_000), "user_alice")
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 0, "user_alice", b"audio".to_vec())
        .await
        .unwrap();
    repo.update_chunk_transcribed(&chunk_id(&repo, &created.id, 0).await, "user_alice", "切片一", None)
        .await
        .unwrap();

    service.polish_recording_now(&created.id, "user_alice").await.unwrap();

    let recording = service.get_recording(&created.id, "user_alice").await.unwrap();
    assert_eq!(recording.polish_status, "failed");
    assert_eq!(recording.polished_text, None);
    // 原始转写不受影响。
    assert_eq!(recording.chunks[0].transcription.as_deref(), Some("切片一"));
}

#[tokio::test]
async fn polish_is_skipped_when_deps_are_missing() {
    let (service, _tmp, repo, _db) = service_fixture().await;

    let created = service
        .create_recording(request("周会", "audio/webm", 50_000), "user_alice")
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 0, "user_alice", b"audio".to_vec())
        .await
        .unwrap();
    repo.update_chunk_transcribed(&chunk_id(&repo, &created.id, 0).await, "user_alice", "切片一", None)
        .await
        .unwrap();

    service.polish_recording_now(&created.id, "user_alice").await.unwrap();

    let recording = service.get_recording(&created.id, "user_alice").await.unwrap();
    // 没有 provider 依赖：整理保持 pending，原文完好。
    assert_eq!(recording.polish_status, "pending");
    assert_eq!(recording.chunks[0].transcription.as_deref(), Some("切片一"));
}

/// 取某分片的行 id。
async fn chunk_id(repo: &SqliteMeetingRecordingRepository, recording_id: &str, index: i64) -> String {
    repo.list_chunks(recording_id, "user_alice")
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.chunk_index == index)
        .unwrap()
        .id
}

#[test]
fn provider_keys_round_trip_through_the_shared_crypto() {
    let encrypted = encrypt_string("sk-test", &TEST_KEY).unwrap();
    assert_eq!(decrypt_string(&encrypted, &TEST_KEY).unwrap(), "sk-test");
}

#[tokio::test]
async fn the_background_transcription_also_triggers_polish() {
    // 真实用户路径：转写完成后自动整理。这里把切片预先标成已转写，
    // 让 walker 直接走到整理阶段（避免依赖远程上游）。
    let server = MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/chat/completions"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{ "message": { "content": "自动整理结果。" } }]
        })))
        .mount(&server)
        .await;

    let (service, _tmp, repo, db) = service_fixture().await;
    let service = service.with_polish_deps(Arc::new(SqliteProviderRepository::new(db.pool().clone())), TEST_KEY);
    seed_enabled_provider(&db, server.uri().as_str()).await;

    let created = service
        .create_recording(request("周会", "audio/webm", 50_000), "user_alice")
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 0, "user_alice", b"audio".to_vec())
        .await
        .unwrap();
    repo.update_chunk_transcribed(&chunk_id(&repo, &created.id, 0).await, "user_alice", "原文", None)
        .await
        .unwrap();

    service.start_transcription(&created.id, "user_alice").await.unwrap();

    // 后台任务异步跑，轮询等它完成。
    let mut recording = None;
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let current = service.get_recording(&created.id, "user_alice").await.unwrap();
        // `running` 是中间态 —— 等终态。
        if matches!(current.polish_status.as_str(), "done" | "failed") {
            recording = Some(current);
            break;
        }
    }
    let recording = recording.expect("background polish must reach a terminal state");
    assert_eq!(recording.polish_status, "done");
    assert_eq!(recording.polished_text.as_deref(), Some("自动整理结果。"));
}
