-- 会议录音：元数据表 + 音频切片表。
--
-- 音频字节不存库 —— 落在 `<data_dir>/recordings/users/<user_dir>/<rec_id>/chunks/`
-- 下，`recording_chunks.file_path` 存的是**相对路径**（如 `chunks/000.webm`），
-- 与 `notes.file_path` 同构：DB 不持有绝对路径，磁盘布局可随 data_dir 迁移。
--
-- 转写正文存 `recording_chunks.transcription`；`raw` 存完整 STT 响应 JSON
-- （usage / 延迟 / 模型元数据），语义与前端 `RecordingChunk.raw` 一致。
--
-- `recording_id` **不建 SQL 外键** —— 与 `notes.notebook_id` 同构：存在性由
-- service 层校验，外键会让「删录音同时删切片」这类补偿逻辑变复杂。
--
-- `user_id` 是行级归属，每条读写都按它过滤；跨账号访问表现为 NotFound。

CREATE TABLE IF NOT EXISTS meeting_recordings (
    id          TEXT PRIMARY KEY NOT NULL,
    name        TEXT NOT NULL,
    mime_type   TEXT NOT NULL,
    duration_ms INTEGER NOT NULL DEFAULT 0,
    user_id     TEXT NOT NULL DEFAULT 'system_default_user',
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_meeting_recordings_user_id
    ON meeting_recordings(user_id);
CREATE INDEX IF NOT EXISTS idx_meeting_recordings_created_at
    ON meeting_recordings(user_id, created_at DESC);

CREATE TABLE IF NOT EXISTS recording_chunks (
    id            TEXT PRIMARY KEY NOT NULL,
    recording_id  TEXT NOT NULL,
    chunk_index   INTEGER NOT NULL,
    file_path     TEXT NOT NULL,
    duration_ms   INTEGER NOT NULL DEFAULT 0,
    transcription TEXT,
    raw           TEXT,
    status        TEXT NOT NULL DEFAULT 'pending',
    error         TEXT,
    user_id       TEXT NOT NULL DEFAULT 'system_default_user',
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    UNIQUE(recording_id, chunk_index)
);

CREATE INDEX IF NOT EXISTS idx_recording_chunks_recording_id
    ON recording_chunks(recording_id, chunk_index);
CREATE INDEX IF NOT EXISTS idx_recording_chunks_user_id
    ON recording_chunks(user_id);
