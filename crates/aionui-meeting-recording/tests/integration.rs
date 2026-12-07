//! 会议录音 service 层的集成测试。
//!
//! 用内存库 + 临时目录跑完整的「建记录 → 传片 → 读片 → 删记录」流程，
//! 并验证账号隔离：别人的录音既看不见也传不进去。

use std::sync::Arc;

use aionui_api_types::CreateRecordingRequest;
use aionui_db::IMeetingRecordingRepository;
use aionui_db::{SqliteClientPreferenceRepository, SqliteMeetingRecordingRepository, init_database_memory};
use aionui_meeting_recording::error::MeetingRecordingError;
use aionui_meeting_recording::{ChunkStore, MeetingRecordingService, WorkspaceConfig};
use aionui_system::client_pref::ClientPrefService;

async fn service_fixture() -> (MeetingRecordingService, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let db = init_database_memory().await.unwrap();
    let workspace = WorkspaceConfig::resolve(tmp.path()).unwrap();
    let chunk_store = ChunkStore::new(workspace.clone());
    let repo: Arc<dyn IMeetingRecordingRepository> = Arc::new(SqliteMeetingRecordingRepository::new(db.pool().clone()));
    // ClientPrefService 需要一个仓储 —— 用同一个内存库。
    let pref_repo = Arc::new(SqliteClientPreferenceRepository::new(db.pool().clone()));
    let client_pref = ClientPrefService::new(pref_repo);
    let service = MeetingRecordingService::new(repo, chunk_store, workspace, client_pref);
    (service, tmp)
}

fn request(name: &str, mime_type: &str, duration_ms: i64) -> CreateRecordingRequest {
    CreateRecordingRequest {
        name: name.into(),
        mime_type: mime_type.into(),
        duration_ms,
    }
}

#[tokio::test]
async fn creating_a_recording_returns_an_id() {
    let (service, _tmp) = service_fixture().await;
    let created = service
        .create_recording(request("周会", "audio/webm;codecs=opus", 50_000), "user_alice")
        .await
        .unwrap();
    assert!(created.id.starts_with("mr_"));
}

#[tokio::test]
async fn uploaded_chunks_are_listed_with_their_transcript_state() {
    let (service, _tmp) = service_fixture().await;
    let created = service
        .create_recording(request("周会", "audio/webm", 50_000), "user_alice")
        .await
        .unwrap();

    service
        .upload_chunk(&created.id, 0, "user_alice", b"audio-zero".to_vec())
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 1, "user_alice", b"audio-one".to_vec())
        .await
        .unwrap();

    let recording = service.get_recording(&created.id, "user_alice").await.unwrap();
    assert_eq!(recording.chunks.len(), 2);
    assert_eq!(recording.chunks[0].index, 0);
    assert_eq!(recording.chunks[0].status, "pending");
    assert!(recording.chunks[0].transcription.is_none());
}

#[tokio::test]
async fn uploading_the_same_chunk_twice_conflicts() {
    let (service, _tmp) = service_fixture().await;
    let created = service
        .create_recording(request("n", "audio/webm", 0), "user_alice")
        .await
        .unwrap();

    service
        .upload_chunk(&created.id, 0, "user_alice", b"a".to_vec())
        .await
        .unwrap();
    let err = service
        .upload_chunk(&created.id, 0, "user_alice", b"b".to_vec())
        .await
        .unwrap_err();
    assert!(matches!(err, MeetingRecordingError::DuplicateChunk(_)));
}

#[tokio::test]
async fn another_user_cannot_see_or_upload_to_a_recording() {
    let (service, _tmp) = service_fixture().await;
    let created = service
        .create_recording(request("n", "audio/webm", 0), "user_alice")
        .await
        .unwrap();

    assert!(service.get_recording(&created.id, "user_bob").await.is_err());
    assert!(
        service
            .upload_chunk(&created.id, 0, "user_bob", b"x".to_vec())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn chunk_bytes_round_trip_through_the_store() {
    let (service, _tmp) = service_fixture().await;
    let created = service
        .create_recording(request("n", "audio/webm", 0), "user_alice")
        .await
        .unwrap();

    service
        .upload_chunk(&created.id, 0, "user_alice", b"audio-bytes".to_vec())
        .await
        .unwrap();

    let (bytes, mime_type) = service.read_chunk(&created.id, 0, "user_alice").await.unwrap();
    assert_eq!(bytes, b"audio-bytes");
    assert_eq!(mime_type, "audio/webm");
}

#[tokio::test]
async fn deleting_a_recording_removes_it_from_the_listing() {
    let (service, _tmp) = service_fixture().await;
    let created = service
        .create_recording(request("n", "audio/webm", 0), "user_alice")
        .await
        .unwrap();
    service
        .upload_chunk(&created.id, 0, "user_alice", b"x".to_vec())
        .await
        .unwrap();

    service.delete_recording(&created.id, "user_alice").await.unwrap();

    assert!(service.list_recordings("user_alice").await.unwrap().is_empty());
    assert!(service.get_recording(&created.id, "user_alice").await.is_err());
}

#[tokio::test]
async fn a_recording_name_must_not_be_empty() {
    let (service, _tmp) = service_fixture().await;
    let err = service
        .create_recording(request("   ", "audio/webm", 0), "user_alice")
        .await
        .unwrap_err();
    assert!(matches!(err, MeetingRecordingError::InvalidRequest(_)));
}

#[tokio::test]
async fn an_empty_chunk_is_rejected() {
    let (service, _tmp) = service_fixture().await;
    let created = service
        .create_recording(request("n", "audio/webm", 0), "user_alice")
        .await
        .unwrap();

    let err = service
        .upload_chunk(&created.id, 0, "user_alice", Vec::new())
        .await
        .unwrap_err();
    assert!(matches!(err, MeetingRecordingError::InvalidRequest(_)));
}

#[tokio::test]
async fn cancelling_a_transcription_of_another_users_recording_is_rejected() {
    let (service, _tmp) = service_fixture().await;
    let created = service
        .create_recording(request("n", "audio/webm", 0), "user_alice")
        .await
        .unwrap();

    let err = service.cancel_transcription(&created.id, "user_bob").await.unwrap_err();
    assert!(matches!(err, MeetingRecordingError::RecordingNotFound(_)));
}
