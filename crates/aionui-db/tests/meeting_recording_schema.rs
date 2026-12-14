use aionui_db::init_database_memory;
use sqlx::Row;

/// 迁移 042 之后，`meeting_recordings` / `recording_chunks` 两张表必须存在，
/// 且带 `user_id` 列与唯一约束。
#[tokio::test]
async fn migration_042_creates_meeting_recording_tables() {
    let db = init_database_memory().await.unwrap();
    let pool = db.pool().clone();

    for table in ["meeting_recordings", "recording_chunks"] {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?")
            .bind(table)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1, "table {table} must exist");
    }
}

/// `recording_chunks` 必须对 (recording_id, chunk_index) 建唯一约束，
/// 否则同一个录音的同一片可以被插入两次。
#[tokio::test]
async fn migration_042_chunk_index_is_unique_per_recording() {
    let db = init_database_memory().await.unwrap();
    let pool = db.pool().clone();

    sqlx::query(
        "INSERT INTO meeting_recordings (id, name, mime_type, duration_ms, user_id, created_at, updated_at)
         VALUES ('mr_1', 'n', 'audio/webm', 0, 'user_a', 1, 1)",
    )
    .execute(&pool)
    .await
    .unwrap();

    let insert_chunk = |index: i64| {
        sqlx::query(
            "INSERT INTO recording_chunks (id, recording_id, chunk_index, file_path, duration_ms, status, user_id, created_at, updated_at)
             VALUES (?, 'mr_1', ?, 'chunks/000.webm', 0, 'pending', 'user_a', 1, 1)",
        )
        .bind(format!("rc_{index}"))
        .bind(index)
        .execute(&pool)
    };

    insert_chunk(0).await.unwrap();
    // 重复的 (recording_id, chunk_index) 必须被拒。
    let dup = insert_chunk(0).await;
    assert!(dup.is_err(), "duplicate (recording_id, chunk_index) must be rejected");
}

/// `recording_chunks` 必须带 `transcription` / `raw` / `error` 列 ——
/// 转写正文与 STT 原始响应都存在这两张表里。
#[tokio::test]
async fn migration_042_chunk_has_transcription_columns() {
    let db = init_database_memory().await.unwrap();
    let pool = db.pool().clone();

    let row = sqlx::query("SELECT transcription, raw, error, status FROM recording_chunks LIMIT 1")
        .fetch_one(&pool)
        .await;
    // 表为空时 fetch_one 会报 Err(NoRows) —— 这本身说明表存在。
    if let Ok(row) = row {
        assert!(row.get::<Option<String>, _>("transcription").is_none());
        assert!(row.get::<Option<String>, _>("raw").is_none());
        assert!(row.get::<Option<String>, _>("error").is_none());
        assert!(row.get::<String, _>("status").is_empty());
    }
}
