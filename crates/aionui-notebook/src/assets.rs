//! 笔记图片的落盘与读取。
//!
//! 图片放在**当前账号**的笔记目录下的 `assets/<noteId>/` 里;正文里存的是相对
//! 路径 `assets/<noteId>/<file>` —— 相对笔记 `.md` 自己,符合 markdown 的相对
//! 引用约定(导出一个 `assets/` 目录 + 笔记文件就是一份自包含的文档)。

use std::path::PathBuf;

use crate::error::NotebookError;
use crate::workspace;

/// 笔记图片目录名(位于用户笔记目录下)。
pub const ASSETS_SUBDIR: &str = "assets";

/// 允许的图片扩展名。
pub const ALLOWED_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "svg", "bmp"];

/// 笔记 id 的合法字符集 —— 后端生成的 id 形如 `nt_<uuid-v7>`。
fn is_valid_note_id(note_id: &str) -> bool {
    !note_id.is_empty()
        && note_id.len() <= 64
        && note_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// 图片文件名的合法形态 —— 后端生成的 `<32 位小写十六进制>.<扩展名>`。
fn is_valid_file_name(file_name: &str) -> bool {
    let Some((stem, ext)) = file_name.split_once('.') else {
        return false;
    };
    stem.len() == 32
        && stem.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        && !ext.is_empty()
        && ext.len() <= 8
        && ext.chars().all(|c| c.is_ascii_alphanumeric())
}

/// 取文件名的扩展名(小写,不含点)。
fn extension_of(file_name: &str) -> Option<String> {
    let ext = file_name.rsplit_once('.')?.1;
    if ext.is_empty() {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

/// 笔记图片的落盘存储。
#[derive(Clone, Debug)]
pub struct AssetStore {
    workspace_root: PathBuf,
}

impl AssetStore {
    /// 用指定的 workspace 根目录构造。目录本身不需要预先存在。
    pub fn new(workspace_root: PathBuf) -> Self {
        Self { workspace_root }
    }

    /// 当前账号的图片根目录:`<workspace>/users/<user_dir>/notes/assets`。
    pub fn assets_dir_for(&self, user_id: &str) -> PathBuf {
        workspace::user_notes_dir(&self.workspace_root, user_id).join(ASSETS_SUBDIR)
    }

    /// 某条笔记的图片目录:`<assets_dir>/<note_id>`。
    pub fn note_assets_dir_for(&self, user_id: &str, note_id: &str) -> PathBuf {
        self.assets_dir_for(user_id).join(note_id)
    }

    /// 校验路径片段 —— 拒绝一切可能逃出图片目录的输入。
    pub fn validate(note_id: &str, file_name: &str) -> Result<(), NotebookError> {
        if !is_valid_note_id(note_id) {
            return Err(NotebookError::InvalidRequest("invalid note id".into()));
        }
        if !is_valid_file_name(file_name) {
            return Err(NotebookError::InvalidRequest("invalid asset file name".into()));
        }
        Ok(())
    }

    /// 保存一张图片,返回正文里该用的相对路径 `assets/<noteId>/<file>`。
    ///
    /// 文件名由后端生成(`<uuid>.<ext>`),调用方给不出越界的名字。
    pub async fn save(
        &self,
        user_id: &str,
        note_id: &str,
        original_name: &str,
        bytes: Vec<u8>,
    ) -> Result<String, NotebookError> {
        if !is_valid_note_id(note_id) {
            return Err(NotebookError::InvalidRequest("invalid note id".into()));
        }
        let extension = extension_of(original_name)
            .filter(|ext| ALLOWED_EXTENSIONS.contains(&ext.as_str()))
            .ok_or_else(|| NotebookError::InvalidRequest("unsupported image extension".into()))?;
        let file_name = format!("{}.{}", uuid::Uuid::new_v4().simple(), extension);

        let dir = self.note_assets_dir_for(user_id, note_id);
        let path = dir.join(&file_name);
        let bytes_for_task = bytes;
        let path_for_task = path.clone();
        let dir_for_task = dir.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(&dir_for_task)?;
            std::fs::write(&path_for_task, &bytes_for_task)
        })
        .await
        .map_err(|e| NotebookError::FileIo {
            path: path.display().to_string(),
            source: std::io::Error::other(format!("join error: {e}")),
        })?
        .map_err(|e| NotebookError::FileIo {
            path: path.display().to_string(),
            source: e,
        })?;

        Ok(format!("{ASSETS_SUBDIR}/{note_id}/{file_name}"))
    }

    /// 读取一张图片的字节。
    pub async fn read(&self, user_id: &str, note_id: &str, file_name: &str) -> Result<Vec<u8>, NotebookError> {
        Self::validate(note_id, file_name)?;
        let root = self.assets_dir_for(user_id);
        let path = self.note_assets_dir_for(user_id, note_id).join(file_name);
        // 双保险:即便前面的校验被改松了,解析后的路径也必须仍在图片目录内。
        if !path.starts_with(&root) {
            return Err(NotebookError::InvalidRequest(
                "asset path escapes the asset directory".into(),
            ));
        }
        let path_for_task = path.clone();
        let result = tokio::task::spawn_blocking(move || std::fs::read(&path_for_task))
            .await
            .map_err(|e| NotebookError::FileIo {
                path: path.display().to_string(),
                source: std::io::Error::other(format!("join error: {e}")),
            })?;
        match result {
            Ok(bytes) => Ok(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(NotebookError::FileNotFound(file_name.to_owned()))
            }
            Err(e) => Err(NotebookError::FileIo {
                path: path.display().to_string(),
                source: e,
            }),
        }
    }

    /// 删除某条笔记的全部图片(删笔记时调用)。目录不存在视为成功。
    pub async fn remove_note_assets(&self, user_id: &str, note_id: &str) -> Result<(), NotebookError> {
        if !is_valid_note_id(note_id) {
            return Err(NotebookError::InvalidRequest("invalid note id".into()));
        }
        let dir = self.note_assets_dir_for(user_id, note_id);
        let dir_for_task = dir.clone();
        let result = tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&dir_for_task) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        })
        .await
        .map_err(|e| NotebookError::FileIo {
            path: dir.display().to_string(),
            source: std::io::Error::other(format!("join error: {e}")),
        })?;
        result.map_err(|e| NotebookError::FileIo {
            path: dir.display().to_string(),
            source: e,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_USER: &str = "user_alice";

    fn store_fixture() -> (AssetStore, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        (AssetStore::new(tmp.path().to_path_buf()), tmp)
    }

    #[test]
    fn note_ids_with_path_characters_are_rejected() {
        let file = format!("{}.png", "a".repeat(32));
        assert!(AssetStore::validate("nt_0192f3a4-1111-2222-3333-444455556666", &file).is_ok());
        assert!(AssetStore::validate("../escape", &file).is_err());
        assert!(AssetStore::validate("nt_x/y", &file).is_err());
        assert!(AssetStore::validate("", &file).is_err());
    }

    #[test]
    fn file_names_outside_the_generated_shape_are_rejected() {
        let ok = format!("{}.png", "a".repeat(32));
        assert!(AssetStore::validate("nt_1", &ok).is_ok());
        assert!(AssetStore::validate("nt_1", "../../etc/passwd").is_err());
        assert!(AssetStore::validate("nt_1", "short.png").is_err());
        assert!(AssetStore::validate("nt_1", &format!("{}.png", "A".repeat(32))).is_err());
    }

    #[tokio::test]
    async fn save_returns_a_body_relative_path_and_writes_the_file() {
        let (store, _tmp) = store_fixture();
        let rel = store
            .save(TEST_USER, "nt_1", "shot.PNG", b"bytes".to_vec())
            .await
            .unwrap();
        assert!(rel.starts_with("assets/nt_1/"), "unexpected rel path: {rel}");
        let file = rel.rsplit('/').next().unwrap();
        assert!(file.ends_with(".png"), "extension must be lower-cased: {file}");
        let on_disk = store.assets_dir_for(TEST_USER).join("nt_1").join(file);
        assert_eq!(std::fs::read(on_disk).unwrap(), b"bytes");
    }

    #[tokio::test]
    async fn unsupported_extensions_are_rejected() {
        let (store, _tmp) = store_fixture();
        let err = store
            .save(TEST_USER, "nt_1", "notes.txt", b"x".to_vec())
            .await
            .unwrap_err();
        assert!(matches!(err, NotebookError::InvalidRequest(_)));
    }

    #[tokio::test]
    async fn read_returns_the_bytes_that_were_saved() {
        let (store, _tmp) = store_fixture();
        let rel = store
            .save(TEST_USER, "nt_1", "shot.png", b"pixels".to_vec())
            .await
            .unwrap();
        let file = rel.rsplit('/').next().unwrap().to_string();
        let bytes = store.read(TEST_USER, "nt_1", &file).await.unwrap();
        assert_eq!(bytes, b"pixels");
    }

    #[tokio::test]
    async fn read_of_a_missing_file_reports_not_found() {
        let (store, _tmp) = store_fixture();
        let err = store
            .read(TEST_USER, "nt_1", &format!("{}.png", "b".repeat(32)))
            .await
            .unwrap_err();
        assert!(matches!(err, NotebookError::FileNotFound(_)));
    }

    #[tokio::test]
    async fn remove_note_assets_drops_the_directory_and_is_a_noop_when_absent() {
        let (store, _tmp) = store_fixture();
        let rel = store.save(TEST_USER, "nt_1", "shot.png", b"x".to_vec()).await.unwrap();
        let file = rel.rsplit('/').next().unwrap().to_string();
        store.remove_note_assets(TEST_USER, "nt_1").await.unwrap();
        assert!(!store.assets_dir_for(TEST_USER).join("nt_1").exists());
        assert!(matches!(
            store.read(TEST_USER, "nt_1", &file).await.unwrap_err(),
            NotebookError::FileNotFound(_)
        ));
        // 目录不存在时再删一次也不能报错。
        store.remove_note_assets(TEST_USER, "nt_1").await.unwrap();
    }

    #[tokio::test]
    async fn assets_of_two_users_are_separated() {
        let (store, _tmp) = store_fixture();
        store
            .save("user_alice", "nt_1", "shot.png", b"alice".to_vec())
            .await
            .unwrap();
        store
            .save("user_bob", "nt_1", "shot.png", b"bob".to_vec())
            .await
            .unwrap();
        let alice_dir = store.assets_dir_for("user_alice");
        let bob_dir = store.assets_dir_for("user_bob");
        assert_ne!(alice_dir, bob_dir);
        let alice_file = std::fs::read_dir(alice_dir.join("nt_1"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(std::fs::read(alice_file).unwrap(), b"alice");
    }
}
