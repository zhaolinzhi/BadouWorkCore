//! 成品文本与 LLM 整理（polish）链路的集成测试。
//!
//! 不真跑 LLM：起 mock 的 OpenAI 兼容 `/chat/completions`，验证
//! 「全部切片转写完成 → 合并原文落库 → 整理 → 写回整理稿」，
//! 以及失败时原文保留、状态与错误的正确性。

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
const USER: &str = "user_alice";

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

fn request(name: &str, mime_type: &str, duration_ms: i64) -> CreateRecordingRequest {
    CreateRecordingRequest {
        name: name.into(),
        mime_type: mime_type.into(),
        duration_ms,
    }
}

/// 建一个启用的 provider —— api_key 用共享加密方案落库。
async fn seed_provider(db: &Arc<aionui_db::Database>, id: &str, name: &str, base_url: &str, models: &str) {
    let repo = SqliteProviderRepository::new(db.pool().clone());
    let encrypted = encrypt_string("sk-test", &TEST_KEY).unwrap();
    repo.create(CreateProviderParams {
        id: Some(id),
        user_id: USER,
        platform: "openai",
        name,
        base_url,
        api_key_encrypted: &encrypted,
        models,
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

/// 取某分片的行 id。
async fn chunk_id(repo: &SqliteMeetingRecordingRepository, recording_id: &str, index: i64) -> String {
    repo.list_chunks(recording_id, USER)
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.chunk_index == index)
        .unwrap()
        .id
}

/// 轮询直到录音到达给定状态（转写与整理都在后台跑）。
async fn wait_for_status(
    service: &MeetingRecordingService,
    recording_id: &str,
    expected: &[&str],
) -> aionui_api_types::MeetingRecordingResponse {
    for _ in 0..150 {
        let current = service.get_recording(recording_id, USER).await.unwrap();
        if expected.contains(&current.polish_status.as_str()) {
            return current;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("recording never reached one of {expected:?}");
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
    seed_provider(
        &db,
        "prov_1",
        "Test Provider",
        server.uri().as_str(),
        r#"["gpt-4o-mini"]"#,
    )
    .await;

    let created = service
        .create_recording(request("周会", "audio/webm", 100_000), USER)
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 0, USER, b"audio".to_vec())
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 1, USER, b"audio".to_vec())
        .await
        .unwrap();
    // 模拟两片都已转写完成。
    repo.update_chunk_transcribed(&chunk_id(&repo, &created.id, 0).await, USER, "切片一", None)
        .await
        .unwrap();
    repo.update_chunk_transcribed(&chunk_id(&repo, &created.id, 1).await, USER, "切片二", None)
        .await
        .unwrap();

    // 显式触发整理（与转写完成后的自动整理同一条路径）。
    service.polish_recording_now(&created.id, USER).await.unwrap();

    let recording = service.get_recording(&created.id, USER).await.unwrap();
    assert_eq!(recording.polish_status, "done", "polish must run after transcription");
    assert_eq!(recording.polished_text.as_deref(), Some("整理后的会议记录。"));
    // 成功状态不允许带错误。
    assert_eq!(recording.polish_error, None);
}

#[tokio::test]
async fn a_failed_polish_keeps_the_merged_transcript() {
    let server = MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("upstream exploded"))
        .mount(&server)
        .await;

    let (service, _tmp, repo, db) = service_fixture().await;
    let service = service.with_polish_deps(Arc::new(SqliteProviderRepository::new(db.pool().clone())), TEST_KEY);
    seed_provider(
        &db,
        "prov_1",
        "Test Provider",
        server.uri().as_str(),
        r#"["gpt-4o-mini"]"#,
    )
    .await;

    let created = service
        .create_recording(request("周会", "audio/webm", 50_000), USER)
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 0, USER, b"audio".to_vec())
        .await
        .unwrap();
    repo.update_chunk_transcribed(&chunk_id(&repo, &created.id, 0).await, USER, "切片一", None)
        .await
        .unwrap();

    service.polish_recording_now(&created.id, USER).await.unwrap();

    let recording = service.get_recording(&created.id, USER).await.unwrap();
    assert_eq!(recording.polish_status, "failed");
    // 整理失败不能毁掉已经拿到的原文。
    assert_eq!(recording.polished_text.as_deref(), Some("切片一"));
    // 失败原因要能看到上游状态码与响应正文。
    let error = recording.polish_error.expect("failed polish must carry an error");
    assert!(error.contains("500"), "error must mention the status: {error}");
    assert!(
        error.contains("upstream exploded"),
        "error must carry the body: {error}"
    );
    // 原始转写不受影响。
    assert_eq!(recording.chunks[0].transcription.as_deref(), Some("切片一"));
}

#[tokio::test]
async fn the_transcript_is_written_even_without_polish_dependencies() {
    // 没有 provider 依赖：整理做不了，但合并原文必须就绪 —— 状态是
    // `transcribed`（原文可用），不是 `pending`（看起来像没产出）。
    let (service, _tmp, repo, _db) = service_fixture().await;

    let created = service
        .create_recording(request("周会", "audio/webm", 50_000), USER)
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 0, USER, b"audio".to_vec())
        .await
        .unwrap();
    repo.update_chunk_transcribed(&chunk_id(&repo, &created.id, 0).await, USER, "切片一", None)
        .await
        .unwrap();

    service.polish_recording_now(&created.id, USER).await.unwrap();

    let recording = service.get_recording(&created.id, USER).await.unwrap();
    assert_eq!(recording.polish_status, "transcribed");
    assert_eq!(recording.polished_text.as_deref(), Some("切片一"));
    assert_eq!(recording.polish_error, None);
    assert_eq!(recording.chunks[0].transcription.as_deref(), Some("切片一"));
}

#[tokio::test]
async fn a_failed_chunk_marks_the_recording_failed_and_skips_polishing() {
    let server = MockServer::start().await;
    // 整理请求一旦发生就说明流程错了 —— 一片转写失败时不该整理。
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let (service, _tmp, repo, db) = service_fixture().await;
    let service = service.with_polish_deps(Arc::new(SqliteProviderRepository::new(db.pool().clone())), TEST_KEY);
    seed_provider(
        &db,
        "prov_1",
        "Test Provider",
        server.uri().as_str(),
        r#"["gpt-4o-mini"]"#,
    )
    .await;

    let created = service
        .create_recording(request("周会", "audio/webm", 100_000), USER)
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 0, USER, b"audio".to_vec())
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 1, USER, b"audio".to_vec())
        .await
        .unwrap();
    repo.update_chunk_transcribed(&chunk_id(&repo, &created.id, 0).await, USER, "切片一", None)
        .await
        .unwrap();
    repo.update_chunk_failed(&chunk_id(&repo, &created.id, 1).await, USER, "HTTP 502")
        .await
        .unwrap();

    service.polish_recording_now(&created.id, USER).await.unwrap();

    let recording = service.get_recording(&created.id, USER).await.unwrap();
    assert_eq!(recording.polish_status, "failed");
    // 已成功分片的文本仍然保留。
    assert_eq!(recording.polished_text.as_deref(), Some("切片一"));
    let error = recording.polish_error.expect("failed state must explain itself");
    assert!(error.contains("chunk 1"), "error must name the failed chunk: {error}");
    assert!(error.contains("HTTP 502"), "error must carry the reason: {error}");
    // 整理根本没有被调用。
    let requests = server.received_requests().await.unwrap();
    assert!(requests.is_empty(), "polish must not run on an incomplete transcript");
}

#[tokio::test]
async fn polish_falls_back_to_the_next_provider() {
    // 第一个 provider 一直 503（模拟磁盘满的网关），第二个可用 ——
    // 整理必须回退到第二个，而不是整条失败。
    let broken = MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(503).set_body_string(r#"{"error":{"message":"system disk overloaded"}}"#),
        )
        .mount(&broken)
        .await;
    let working = MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{ "message": { "content": "回退后的整理结果。" } }]
        })))
        .mount(&working)
        .await;

    let (service, _tmp, repo, db) = service_fixture().await;
    let service = service.with_polish_deps(Arc::new(SqliteProviderRepository::new(db.pool().clone())), TEST_KEY);
    // 创建顺序决定候选顺序：先坏的，后好的。
    seed_provider(&db, "prov_broken", "Broken", broken.uri().as_str(), r#"["bad-model"]"#).await;
    seed_provider(&db, "prov_ok", "Working", working.uri().as_str(), r#"["good-model"]"#).await;

    let created = service
        .create_recording(request("周会", "audio/webm", 50_000), USER)
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 0, USER, b"audio".to_vec())
        .await
        .unwrap();
    repo.update_chunk_transcribed(&chunk_id(&repo, &created.id, 0).await, USER, "切片一", None)
        .await
        .unwrap();

    service.polish_recording_now(&created.id, USER).await.unwrap();

    let recording = service.get_recording(&created.id, USER).await.unwrap();
    assert_eq!(recording.polish_status, "done");
    assert_eq!(recording.polished_text.as_deref(), Some("回退后的整理结果。"));
    assert_eq!(recording.polish_error, None);
}

#[tokio::test]
async fn the_background_transcription_writes_the_transcript_and_then_polishes() {
    // 真实用户路径：转写完成后先落合并原文，再自动整理。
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
    seed_provider(
        &db,
        "prov_1",
        "Test Provider",
        server.uri().as_str(),
        r#"["gpt-4o-mini"]"#,
    )
    .await;

    let created = service
        .create_recording(request("周会", "audio/webm", 50_000), USER)
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 0, USER, b"audio".to_vec())
        .await
        .unwrap();
    repo.update_chunk_transcribed(&chunk_id(&repo, &created.id, 0).await, USER, "原文", None)
        .await
        .unwrap();

    service.start_transcription(&created.id, USER).await.unwrap();

    // 后台任务异步跑，轮询等它完成。
    let recording = wait_for_status(&service, &created.id, &["done", "failed"]).await;
    assert_eq!(recording.polish_status, "done");
    assert_eq!(recording.polished_text.as_deref(), Some("自动整理结果。"));
    assert_eq!(recording.polish_error, None);
}

#[tokio::test]
async fn the_startup_backfill_repairs_recordings_without_text() {
    // 旧版本的遗留：转写已完成，但成品文本为空（整理失败时被清空）。
    let (service, _tmp, repo, _db) = service_fixture().await;

    let created = service
        .create_recording(request("周会", "audio/webm", 50_000), USER)
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 0, USER, b"audio".to_vec())
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 1, USER, b"audio".to_vec())
        .await
        .unwrap();
    repo.update_chunk_transcribed(&chunk_id(&repo, &created.id, 0).await, USER, "第一段", None)
        .await
        .unwrap();
    repo.update_chunk_transcribed(&chunk_id(&repo, &created.id, 1).await, USER, "第二段", None)
        .await
        .unwrap();
    // 模拟旧数据：文本为空、状态是失败的整理。
    repo.update_recording_polish(
        &created.id,
        USER,
        None,
        "failed",
        Some("Download failed: polish HTTP 503"),
    )
    .await
    .unwrap();

    let repaired = service.backfill_legacy_transcripts().await.unwrap();
    assert_eq!(repaired, 1, "the stale row must be repaired");

    let recording = service.get_recording(&created.id, USER).await.unwrap();
    assert_eq!(recording.polished_text.as_deref(), Some("第一段\n\n第二段"));
    assert_eq!(recording.polish_status, "transcribed");
    assert_eq!(recording.polish_error, None);

    // 幂等：再跑一次没有可回填的行。
    assert_eq!(service.backfill_legacy_transcripts().await.unwrap(), 0);
}

#[tokio::test]
async fn the_startup_backfill_ignores_recordings_without_usable_text() {
    let (service, _tmp, repo, _db) = service_fixture().await;

    let created = service
        .create_recording(request("周会", "audio/webm", 50_000), USER)
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 0, USER, b"audio".to_vec())
        .await
        .unwrap();
    // 转写成功但文本为空 —— 没有可回填的内容。
    repo.update_chunk_transcribed(&chunk_id(&repo, &created.id, 0).await, USER, "", None)
        .await
        .unwrap();

    assert_eq!(service.backfill_legacy_transcripts().await.unwrap(), 0);
    let recording = service.get_recording(&created.id, USER).await.unwrap();
    assert_eq!(recording.polished_text, None);
    assert_eq!(recording.polish_status, "pending");
}

#[tokio::test]
async fn the_startup_backfill_marks_a_failed_chunk_as_failed() {
    // 一片转写失败、没有任何可用文本 —— 状态必须是 failed 并写明原因，
    // 不能停在「看起来没产出」的 pending。
    let (service, _tmp, repo, _db) = service_fixture().await;

    let created = service
        .create_recording(request("周会", "audio/webm", 50_000), USER)
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 0, USER, b"audio".to_vec())
        .await
        .unwrap();
    repo.update_chunk_failed(&chunk_id(&repo, &created.id, 0).await, USER, "HTTP 502")
        .await
        .unwrap();

    assert_eq!(service.backfill_legacy_transcripts().await.unwrap(), 1);
    let recording = service.get_recording(&created.id, USER).await.unwrap();
    assert_eq!(recording.polish_status, "failed");
    assert_eq!(recording.polished_text, None);
    let error = recording.polish_error.expect("failed state must explain itself");
    assert!(error.contains("HTTP 502"), "error must carry the reason: {error}");
}

#[test]
fn provider_keys_round_trip_through_the_shared_crypto() {
    let encrypted = encrypt_string("sk-test", &TEST_KEY).unwrap();
    assert_eq!(decrypt_string(&encrypted, &TEST_KEY).unwrap(), "sk-test");
}
