//! 音频切片的落盘与读取。
//!
//! 每个切片是一个独立的文件，位于 `<用户录音目录>/<recording_id>/chunks/` 下。
//! DB 里只存**相对路径**（`chunks/000.webm`），与 `notes.file_path` 同构 ——
//! 绝对路径不进库，磁盘布局可以随 data_dir 整体迁移。

use std::path::PathBuf;

use crate::error::MeetingRecordingError;
use crate::workspace::WorkspaceConfig;

/// 切片目录下文件名的固定宽度（`000.webm`）。
const FILE_NAME_WIDTH: usize = 3;

/// 允许的音频扩展名 —— 与 `MediaRecorder` 能产出的容器一致，
/// 外加 `wav`（本地转写引擎吃的 PCM 分片）。
const ALLOWED_EXTENSIONS: &[&str] = &["webm", "mp4", "ogg", "bin", "wav"];

/// 允许的 PCM 扩展名 —— 本地转写引擎吃的 WAV 分片。
const ALLOWED_PCM_EXTENSIONS: &[&str] = &["wav"];

/// 录音 id 的合法字符集 —— 后端生成的 id 形如 `mr_<uuid-v7>`。
fn is_valid_recording_id(recording_id: &str) -> bool {
    !recording_id.is_empty()
        && recording_id.len() <= 64
        && recording_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// 取 MIME 类型对应的扩展名（不含点，小写）。
///
/// `audio/webm;codecs=opus` → `webm`；`audio/mp4` → `mp4`；
/// `audio/ogg;codecs=opus` → `ogg`。未知类型回退到 `bin`。
pub fn extension_for_mime(mime_type: &str) -> String {
    let base = mime_type
        .split(';')
        .next()
        .unwrap_or(mime_type)
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "audio/webm" | "video/webm" => "webm".into(),
        "audio/mp4" | "video/mp4" | "audio/x-m4a" => "mp4".into(),
        "audio/ogg" => "ogg".into(),
        _ => "bin".into(),
    }
}

/// 音频切片的落盘存储。
#[derive(Clone, Debug)]
pub struct ChunkStore {
    workspace: WorkspaceConfig,
}

impl ChunkStore {
    pub fn new(workspace: WorkspaceConfig) -> Self {
        Self { workspace }
    }

    /// 校验录音 id —— 拒绝一切可能逃出录音目录的输入。
    pub fn validate_recording_id(recording_id: &str) -> Result<(), MeetingRecordingError> {
        if !is_valid_recording_id(recording_id) {
            return Err(MeetingRecordingError::InvalidRequest("invalid recording id".into()));
        }
        Ok(())
    }

    /// 某个录音的切片目录。
    pub fn chunks_dir(&self, user_id: &str, recording_id: &str) -> PathBuf {
        self.workspace.chunks_dir(user_id, recording_id)
    }

    /// 切片的相对路径（入库用）：`chunks/000.webm`。
    pub fn relative_path(chunk_index: i64, extension: &str) -> String {
        format!("chunks/{:0width$}.{}", chunk_index, extension, width = FILE_NAME_WIDTH)
    }

    /// 切片的绝对路径。
    pub fn chunk_path(&self, user_id: &str, recording_id: &str, chunk_index: i64, extension: &str) -> PathBuf {
        let file_name = format!("{:0width$}.{}", chunk_index, extension, width = FILE_NAME_WIDTH);
        self.chunks_dir(user_id, recording_id).join(file_name)
    }

    /// 保存一片音频，返回入库用的相对路径。
    pub async fn save(
        &self,
        user_id: &str,
        recording_id: &str,
        chunk_index: i64,
        extension: &str,
        bytes: Vec<u8>,
    ) -> Result<String, MeetingRecordingError> {
        Self::validate_recording_id(recording_id)?;
        if chunk_index < 0 {
            return Err(MeetingRecordingError::InvalidRequest("negative chunk index".into()));
        }
        if !ALLOWED_EXTENSIONS.contains(&extension) {
            return Err(MeetingRecordingError::InvalidRequest(format!(
                "unsupported audio extension '{extension}'"
            )));
        }
        if bytes.is_empty() {
            return Err(MeetingRecordingError::InvalidRequest("empty audio chunk".into()));
        }

        let dir = self.chunks_dir(user_id, recording_id);
        let path = self.chunk_path(user_id, recording_id, chunk_index, extension);
        let dir_for_task = dir.clone();
        let path_for_task = path.clone();
        let bytes_for_task = bytes;
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(&dir_for_task)?;
            std::fs::write(&path_for_task, &bytes_for_task)
        })
        .await
        .map_err(|e| MeetingRecordingError::FileIo {
            path: path.display().to_string(),
            source: std::io::Error::other(format!("join error: {e}")),
        })?
        .map_err(|e| MeetingRecordingError::FileIo {
            path: path.display().to_string(),
            source: e,
        })?;

        Ok(Self::relative_path(chunk_index, extension))
    }

    /// 保存一片 WAV（本地转写用的 PCM 分片），返回入库用的相对路径。
    ///
    /// 与 webm 分片并存：webm 是长期保留的原始录音，WAV 只在本地转写期间
    /// 存在，转写成功后即删除。
    pub async fn save_pcm(
        &self,
        user_id: &str,
        recording_id: &str,
        chunk_index: i64,
        extension: &str,
        bytes: Vec<u8>,
    ) -> Result<String, MeetingRecordingError> {
        if !ALLOWED_PCM_EXTENSIONS.contains(&extension) {
            return Err(MeetingRecordingError::InvalidRequest(format!(
                "unsupported pcm extension '{extension}'"
            )));
        }
        self.save(user_id, recording_id, chunk_index, extension, bytes).await
    }

    /// 删除一片 WAV（转写成功后清理）。
    pub async fn remove_pcm(
        &self,
        user_id: &str,
        recording_id: &str,
        chunk_index: i64,
        extension: &str,
    ) -> Result<(), MeetingRecordingError> {
        if !ALLOWED_PCM_EXTENSIONS.contains(&extension) {
            return Ok(());
        }
        let path = self.chunk_path(user_id, recording_id, chunk_index, extension);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(MeetingRecordingError::FileIo {
                path: path.display().to_string(),
                source: e,
            }),
        }
    }

    /// 读取一片音频的字节。
    pub async fn read(
        &self,
        user_id: &str,
        recording_id: &str,
        chunk_index: i64,
        extension: &str,
    ) -> Result<Vec<u8>, MeetingRecordingError> {
        Self::validate_recording_id(recording_id)?;
        let root = self.chunks_dir(user_id, recording_id);
        let path = self.chunk_path(user_id, recording_id, chunk_index, extension);
        // 双保险：即便前面的校验被改松了，解析后的路径也必须仍在切片目录内。
        if !path.starts_with(&root) {
            return Err(MeetingRecordingError::InvalidRequest(
                "chunk path escapes the chunk directory".into(),
            ));
        }
        let path_for_task = path.clone();
        let result = tokio::task::spawn_blocking(move || std::fs::read(&path_for_task))
            .await
            .map_err(|e| MeetingRecordingError::FileIo {
                path: path.display().to_string(),
                source: std::io::Error::other(format!("join error: {e}")),
            })?;
        match result {
            Ok(bytes) => Ok(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(MeetingRecordingError::FileNotFound(format!(
                "{chunk_index}.{extension}"
            ))),
            Err(e) => Err(MeetingRecordingError::FileIo {
                path: path.display().to_string(),
                source: e,
            }),
        }
    }

    /// 删除一个录音的整个目录（删录音时调用）。目录不存在视为成功。
    pub async fn remove_recording(&self, user_id: &str, recording_id: &str) -> Result<(), MeetingRecordingError> {
        Self::validate_recording_id(recording_id)?;
        let dir = self.workspace.recording_dir(user_id, recording_id);
        let dir_for_task = dir.clone();
        let result = tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&dir_for_task) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        })
        .await
        .map_err(|e| MeetingRecordingError::FileIo {
            path: dir.display().to_string(),
            source: std::io::Error::other(format!("join error: {e}")),
        })?;
        result.map_err(|e| MeetingRecordingError::FileIo {
            path: dir.display().to_string(),
            source: e,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_USER: &str = "user_alice";

    fn store_fixture() -> (ChunkStore, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = WorkspaceConfig::resolve(tmp.path()).unwrap();
        (ChunkStore::new(workspace), tmp)
    }

    #[test]
    fn mime_types_map_to_extensions() {
        assert_eq!(extension_for_mime("audio/webm;codecs=opus"), "webm");
        assert_eq!(extension_for_mime("audio/webm"), "webm");
        assert_eq!(extension_for_mime("audio/mp4"), "mp4");
        assert_eq!(extension_for_mime("audio/ogg;codecs=opus"), "ogg");
        assert_eq!(extension_for_mime("audio/unknown"), "bin");
    }

    #[test]
    fn relative_paths_are_zero_padded() {
        assert_eq!(ChunkStore::relative_path(0, "webm"), "chunks/000.webm");
        assert_eq!(ChunkStore::relative_path(12, "webm"), "chunks/012.webm");
    }

    #[test]
    fn recording_ids_with_path_characters_are_rejected() {
        assert!(ChunkStore::validate_recording_id("mr_0192f3a4-1111-2222-3333-444455556666").is_ok());
        assert!(ChunkStore::validate_recording_id("../escape").is_err());
        assert!(ChunkStore::validate_recording_id("mr_x/y").is_err());
        assert!(ChunkStore::validate_recording_id("").is_err());
    }

    #[tokio::test]
    async fn save_writes_the_file_and_returns_the_relative_path() {
        let (store, _tmp) = store_fixture();
        let rel = store
            .save(TEST_USER, "mr_1", 0, "webm", b"bytes".to_vec())
            .await
            .unwrap();
        assert_eq!(rel, "chunks/000.webm");
        let on_disk = store.chunk_path(TEST_USER, "mr_1", 0, "webm");
        assert_eq!(std::fs::read(on_disk).unwrap(), b"bytes");
    }

    #[tokio::test]
    async fn empty_chunks_are_rejected() {
        let (store, _tmp) = store_fixture();
        let err = store.save(TEST_USER, "mr_1", 0, "webm", Vec::new()).await.unwrap_err();
        assert!(matches!(err, MeetingRecordingError::InvalidRequest(_)));
    }

    #[tokio::test]
    async fn unsupported_extensions_are_rejected() {
        let (store, _tmp) = store_fixture();
        let err = store
            .save(TEST_USER, "mr_1", 0, "exe", b"x".to_vec())
            .await
            .unwrap_err();
        assert!(matches!(err, MeetingRecordingError::InvalidRequest(_)));
    }

    #[tokio::test]
    async fn read_returns_the_bytes_that_were_saved() {
        let (store, _tmp) = store_fixture();
        store
            .save(TEST_USER, "mr_1", 3, "webm", b"audio".to_vec())
            .await
            .unwrap();
        let bytes = store.read(TEST_USER, "mr_1", 3, "webm").await.unwrap();
        assert_eq!(bytes, b"audio");
    }

    #[tokio::test]
    async fn read_of_a_missing_chunk_reports_not_found() {
        let (store, _tmp) = store_fixture();
        let err = store.read(TEST_USER, "mr_1", 0, "webm").await.unwrap_err();
        assert!(matches!(err, MeetingRecordingError::FileNotFound(_)));
    }

    #[tokio::test]
    async fn remove_recording_drops_the_directory_and_is_a_noop_when_absent() {
        let (store, _tmp) = store_fixture();
        store.save(TEST_USER, "mr_1", 0, "webm", b"x".to_vec()).await.unwrap();
        store.remove_recording(TEST_USER, "mr_1").await.unwrap();
        assert!(!store.chunks_dir(TEST_USER, "mr_1").exists());
        // 目录不存在时再删一次也不能报错。
        store.remove_recording(TEST_USER, "mr_1").await.unwrap();
    }

    #[tokio::test]
    async fn chunks_of_two_users_are_separated() {
        let (store, _tmp) = store_fixture();
        store
            .save("user_alice", "mr_1", 0, "webm", b"alice".to_vec())
            .await
            .unwrap();
        store
            .save("user_bob", "mr_1", 0, "webm", b"bob".to_vec())
            .await
            .unwrap();
        assert_eq!(store.read("user_alice", "mr_1", 0, "webm").await.unwrap(), b"alice");
        assert_eq!(store.read("user_bob", "mr_1", 0, "webm").await.unwrap(), b"bob");
    }
}
