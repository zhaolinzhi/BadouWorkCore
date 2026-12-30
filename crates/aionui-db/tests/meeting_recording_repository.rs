//! The meeting-recording repository must be user-scoped.
//!
//! Every row in `meeting_recordings` / `recording_chunks` belongs to one
//! account. A row owned by another account is invisible to reads and reports
//! `DbError::NotFound` on update/delete — never `Forbidden`, so that a caller
//! cannot probe whether an id exists.

use aionui_db::init_database_memory;
use aionui_db::models::{MeetingRecordingRow, RecordingChunkRow};
use aionui_db::{DbError, IMeetingRecordingRepository, SqliteMeetingRecordingRepository};

const USER_A: &str = "user_a";
const USER_B: &str = "user_b";

fn recording_row(id: &str, user: &str) -> MeetingRecordingRow {
    MeetingRecordingRow {
        id: id.into(),
        name: "会议".into(),
        mime_type: "audio/webm".into(),
        duration_ms: 1000,
        user_id: user.into(),
        created_at: 100,
        updated_at: 100,
        polished_text: None,
        polish_status: "pending".into(),
        polish_error: None,
    }
}

fn chunk_row(id: &str, recording_id: &str, index: i64, user: &str) -> RecordingChunkRow {
    RecordingChunkRow {
        id: id.into(),
        recording_id: recording_id.into(),
        chunk_index: index,
        file_path: format!("chunks/{index:03}.webm"),
        duration_ms: 50_000,
        transcription: None,
        raw: None,
        status: "pending".into(),
        error: None,
        user_id: user.into(),
        created_at: 100,
        updated_at: 100,
    }
}

#[tokio::test]
async fn insert_and_read_back_a_recording_with_chunks() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteMeetingRecordingRepository::new(db.pool().clone());

    repo.insert_recording(&recording_row("mr_1", USER_A)).await.unwrap();
    repo.insert_chunk(&chunk_row("rc_1", "mr_1", 0, USER_A)).await.unwrap();
    repo.insert_chunk(&chunk_row("rc_2", "mr_1", 1, USER_A)).await.unwrap();

    let got = repo
        .get_recording("mr_1", USER_A)
        .await
        .unwrap()
        .expect("row must exist");
    assert_eq!(got.name, "会议");
    assert_eq!(got.duration_ms, 1000);

    let chunks = repo.list_chunks("mr_1", USER_A).await.unwrap();
    assert_eq!(chunks.len(), 2);
    // 必须按 chunk_index 升序返回。
    assert_eq!(chunks[0].chunk_index, 0);
    assert_eq!(chunks[1].chunk_index, 1);
}

#[tokio::test]
async fn list_recordings_is_scoped_by_user_and_newest_first() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteMeetingRecordingRepository::new(db.pool().clone());

    let mut older = recording_row("mr_old", USER_A);
    older.created_at = 100;
    let mut newer = recording_row("mr_new", USER_A);
    newer.created_at = 200;
    repo.insert_recording(&older).await.unwrap();
    repo.insert_recording(&newer).await.unwrap();
    repo.insert_recording(&recording_row("mr_bob", USER_B)).await.unwrap();

    let list = repo.list_recordings(USER_A).await.unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].id, "mr_new");
    assert_eq!(list[1].id, "mr_old");
}

#[tokio::test]
async fn another_users_recording_is_invisible() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteMeetingRecordingRepository::new(db.pool().clone());
    repo.insert_recording(&recording_row("mr_1", USER_A)).await.unwrap();

    assert!(repo.get_recording("mr_1", USER_B).await.unwrap().is_none());
    assert!(repo.list_chunks("mr_1", USER_B).await.unwrap().is_empty());
}

#[tokio::test]
async fn update_chunk_transcription_writes_text_and_raw() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteMeetingRecordingRepository::new(db.pool().clone());
    repo.insert_recording(&recording_row("mr_1", USER_A)).await.unwrap();
    repo.insert_chunk(&chunk_row("rc_1", "mr_1", 0, USER_A)).await.unwrap();

    repo.update_chunk_transcribed("rc_1", USER_A, "你好", Some(r#"{"text":"你好"}"#))
        .await
        .unwrap();

    let chunks = repo.list_chunks("mr_1", USER_A).await.unwrap();
    assert_eq!(chunks[0].status, "transcribed");
    assert_eq!(chunks[0].transcription.as_deref(), Some("你好"));
    assert_eq!(chunks[0].raw.as_deref(), Some(r#"{"text":"你好"}"#));
}

#[tokio::test]
async fn update_chunk_failed_records_the_error() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteMeetingRecordingRepository::new(db.pool().clone());
    repo.insert_recording(&recording_row("mr_1", USER_A)).await.unwrap();
    repo.insert_chunk(&chunk_row("rc_1", "mr_1", 0, USER_A)).await.unwrap();

    repo.update_chunk_failed("rc_1", USER_A, "HTTP 500").await.unwrap();

    let chunks = repo.list_chunks("mr_1", USER_A).await.unwrap();
    assert_eq!(chunks[0].status, "failed");
    assert_eq!(chunks[0].error.as_deref(), Some("HTTP 500"));
}

#[tokio::test]
async fn updating_another_users_chunk_reports_not_found() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteMeetingRecordingRepository::new(db.pool().clone());
    repo.insert_recording(&recording_row("mr_1", USER_A)).await.unwrap();
    repo.insert_chunk(&chunk_row("rc_1", "mr_1", 0, USER_A)).await.unwrap();

    let err = repo
        .update_chunk_transcribed("rc_1", USER_B, "x", None)
        .await
        .unwrap_err();
    assert!(matches!(err, DbError::NotFound(_)), "got {err:?}");
}

#[tokio::test]
async fn delete_recording_removes_its_chunks() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteMeetingRecordingRepository::new(db.pool().clone());
    repo.insert_recording(&recording_row("mr_1", USER_A)).await.unwrap();
    repo.insert_chunk(&chunk_row("rc_1", "mr_1", 0, USER_A)).await.unwrap();

    repo.delete_recording("mr_1", USER_A).await.unwrap();

    assert!(repo.get_recording("mr_1", USER_A).await.unwrap().is_none());
    assert!(repo.list_chunks("mr_1", USER_A).await.unwrap().is_empty());
}

#[tokio::test]
async fn deleting_another_users_recording_reports_not_found() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteMeetingRecordingRepository::new(db.pool().clone());
    repo.insert_recording(&recording_row("mr_1", USER_A)).await.unwrap();

    let err = repo.delete_recording("mr_1", USER_B).await.unwrap_err();
    assert!(matches!(err, DbError::NotFound(_)), "got {err:?}");
}

#[tokio::test]
async fn inserting_a_duplicate_chunk_index_reports_conflict() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteMeetingRecordingRepository::new(db.pool().clone());
    repo.insert_recording(&recording_row("mr_1", USER_A)).await.unwrap();
    repo.insert_chunk(&chunk_row("rc_1", "mr_1", 0, USER_A)).await.unwrap();

    // 同一 recording 的同一 chunk_index 只能存在一条。
    let err = repo
        .insert_chunk(&chunk_row("rc_2", "mr_1", 0, USER_A))
        .await
        .unwrap_err();
    assert!(matches!(err, DbError::Conflict(_)), "got {err:?}");
}

#[tokio::test]
async fn delete_chunks_leaves_the_recording_row() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteMeetingRecordingRepository::new(db.pool().clone());
    repo.insert_recording(&recording_row("mr_1", USER_A)).await.unwrap();
    repo.insert_chunk(&chunk_row("rc_1", "mr_1", 0, USER_A)).await.unwrap();

    repo.delete_chunks("mr_1", USER_A).await.unwrap();

    assert!(repo.list_chunks("mr_1", USER_A).await.unwrap().is_empty());
    assert!(repo.get_recording("mr_1", USER_A).await.unwrap().is_some());
}

// ---------------------------------------------------------------------------
// LLM 整理字段（迁移 043）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn polish_fields_default_to_pending() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteMeetingRecordingRepository::new(db.pool().clone());

    repo.insert_recording(&recording_row("mr_p1", USER_A)).await.unwrap();

    let row = repo.get_recording("mr_p1", USER_A).await.unwrap().unwrap();
    assert_eq!(row.polish_status, "pending");
    assert_eq!(row.polished_text, None);
    assert_eq!(row.polish_error, None);
}

#[tokio::test]
async fn polish_result_round_trips() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteMeetingRecordingRepository::new(db.pool().clone());

    repo.insert_recording(&recording_row("mr_p2", USER_A)).await.unwrap();

    repo.update_recording_polish("mr_p2", USER_A, Some("整理后的文本"), "done", None)
        .await
        .unwrap();

    let row = repo.get_recording("mr_p2", USER_A).await.unwrap().unwrap();
    assert_eq!(row.polish_status, "done");
    assert_eq!(row.polished_text.as_deref(), Some("整理后的文本"));
    assert_eq!(row.polish_error, None);
}

#[tokio::test]
async fn a_failed_polish_keeps_the_error_and_no_text() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteMeetingRecordingRepository::new(db.pool().clone());

    repo.insert_recording(&recording_row("mr_p3", USER_A)).await.unwrap();
    repo.update_recording_polish("mr_p3", USER_A, None, "failed", Some("polish HTTP 500"))
        .await
        .unwrap();

    let row = repo.get_recording("mr_p3", USER_A).await.unwrap().unwrap();
    assert_eq!(row.polish_status, "failed");
    assert_eq!(row.polished_text, None);
    assert_eq!(row.polish_error.as_deref(), Some("polish HTTP 500"));
}

#[tokio::test]
async fn polish_update_for_another_user_is_not_found() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteMeetingRecordingRepository::new(db.pool().clone());

    repo.insert_recording(&recording_row("mr_p4", USER_A)).await.unwrap();

    let err = repo
        .update_recording_polish("mr_p4", USER_B, Some("x"), "done", None)
        .await
        .expect_err("cross-user update must fail");
    assert!(matches!(err, DbError::NotFound(_)), "{err:?}");
}

// ---------------------------------------------------------------------------
// 启动回填用的维护查询
// ---------------------------------------------------------------------------

#[tokio::test]
async fn list_rows_missing_text_only_returns_recordings_with_usable_transcripts() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteMeetingRecordingRepository::new(db.pool().clone());

    // 有可用转写、文本为空 —— 命中（这就是启动回填要修的行）。
    repo.insert_recording(&recording_row("mr_fixable", USER_A))
        .await
        .unwrap();
    let mut transcribed = chunk_row("rc_fixable", "mr_fixable", 0, USER_A);
    transcribed.status = "transcribed".into();
    transcribed.transcription = Some("有内容".into());
    repo.insert_chunk(&transcribed).await.unwrap();

    // 文本已存在 —— 不命中。
    repo.insert_recording(&recording_row("mr_done", USER_A)).await.unwrap();
    let mut done = chunk_row("rc_done", "mr_done", 0, USER_A);
    done.status = "transcribed".into();
    done.transcription = Some("有内容".into());
    repo.insert_chunk(&done).await.unwrap();
    repo.update_recording_polish("mr_done", USER_A, Some("整理稿"), "done", None)
        .await
        .unwrap();

    // 转写成功但文本为空 —— 没有可回填的内容，不命中。
    repo.insert_recording(&recording_row("mr_empty", USER_A)).await.unwrap();
    let mut empty = chunk_row("rc_empty", "mr_empty", 0, USER_A);
    empty.status = "transcribed".into();
    empty.transcription = Some("".into());
    repo.insert_chunk(&empty).await.unwrap();

    // 还没有任何转写 —— 不命中。
    repo.insert_recording(&recording_row("mr_pending", USER_A))
        .await
        .unwrap();
    repo.insert_chunk(&chunk_row("rc_pending", "mr_pending", 0, USER_A))
        .await
        .unwrap();

    // 分片转写失败 —— 命中（要把状态标成 failed 并写明原因）。
    repo.insert_recording(&recording_row("mr_failed", USER_A))
        .await
        .unwrap();
    let mut failed = chunk_row("rc_failed", "mr_failed", 0, USER_A);
    failed.status = "failed".into();
    failed.error = Some("HTTP 502".into());
    repo.insert_chunk(&failed).await.unwrap();

    let rows = repo.list_rows_missing_text(100).await.unwrap();
    let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["mr_fixable", "mr_failed"],
        "only rows with a conclusion must be returned"
    );
}

#[tokio::test]
async fn list_rows_missing_text_spans_users_and_honours_the_limit() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteMeetingRecordingRepository::new(db.pool().clone());

    for (id, user) in [("mr_a", USER_A), ("mr_b", USER_B)] {
        repo.insert_recording(&recording_row(id, user)).await.unwrap();
        let mut chunk = chunk_row(&format!("rc_{id}"), id, 0, user);
        chunk.status = "transcribed".into();
        chunk.transcription = Some("内容".into());
        repo.insert_chunk(&chunk).await.unwrap();
    }

    // 维护查询跨账号 —— 启动回填一次性处理所有账号。
    assert_eq!(repo.list_rows_missing_text(100).await.unwrap().len(), 2);
    assert_eq!(repo.list_rows_missing_text(1).await.unwrap().len(), 1);
}
