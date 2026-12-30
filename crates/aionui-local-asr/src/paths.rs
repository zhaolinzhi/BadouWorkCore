//! 本地 ASR 的目录布局。
//!
//! ```text
//! <root>/runtimes/<runtime_id>/<version>/
//! <root>/models/<model_id>/
//! <root>/.part/                      下载中的临时文件（断点续传）
//! ```
//!
//! `<root>` 期望是 `<data_dir>/asr` —— 与录音的 `recordings/` 同级，
//! 由调用方提供，便于测试注入。

use std::path::{Path, PathBuf};

use crate::error::LocalAsrError;

/// 运行时目录的子目录名。
const RUNTIMES_SUBDIR: &str = "runtimes";
/// 模型目录的子目录名。
const MODELS_SUBDIR: &str = "models";
/// 临时下载区的子目录名。
const PART_SUBDIR: &str = ".part";

/// 已解析的本地 ASR 工作目录。
#[derive(Debug, Clone)]
pub struct Paths {
    pub root: PathBuf,
}

impl Paths {
    /// 在给定根下解析工作目录，必要时创建。
    pub fn resolve(root: &Path) -> Result<Self, LocalAsrError> {
        let root = root.to_path_buf();
        std::fs::create_dir_all(&root).map_err(|e| LocalAsrError::FileIo {
            path: root.display().to_string(),
            source: e,
        })?;
        Ok(Self { root })
    }

    /// 某个运行时某版本的目录。
    pub fn runtime_dir(&self, runtime_id: &str, version: &str) -> PathBuf {
        self.root.join(RUNTIMES_SUBDIR).join(runtime_id).join(version)
    }

    /// 某个模型的目录。
    pub fn model_dir(&self, model_id: &str) -> PathBuf {
        self.root.join(MODELS_SUBDIR).join(model_id)
    }

    /// 临时下载区。
    pub fn part_dir(&self) -> PathBuf {
        self.root.join(PART_SUBDIR)
    }

    /// 运行时目录是否已存在且含入口文件。
    ///
    /// 只看入口文件是否存在 —— 完整性由安装时的 sha256 保证，
    /// 就绪检查不该每次都重算几百 MB 的哈希。
    pub fn runtime_is_installed(&self, runtime_id: &str, version: &str, entry: &str) -> bool {
        self.runtime_dir(runtime_id, version).join(entry).is_file()
    }

    /// 模型目录是否已存在且非空。
    pub fn model_is_installed(&self, model_id: &str) -> bool {
        let dir = self.model_dir(model_id);
        std::fs::read_dir(&dir)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false)
    }

    /// 校验 id 只含安全字符（`a-z A-Z 0-9 . _ -`），防止路径穿越。
    pub fn validate_id(&self, id: &str) -> Result<(), LocalAsrError> {
        let ok = !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            && !id.contains("..");
        if ok {
            Ok(())
        } else {
            Err(LocalAsrError::InvalidRequest(format!("unsafe id: {id}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        let tmp = tempfile::tempdir().unwrap();
        tmp.path().join("asr")
    }

    #[test]
    fn runtime_dir_is_versioned_and_platform_specific() {
        let cfg = Paths::resolve(&root()).unwrap();
        let dir = cfg.runtime_dir("sherpa-onnx", "v2.0.4");
        assert_eq!(dir, cfg.root.join("runtimes").join("sherpa-onnx").join("v2.0.4"));
    }

    #[test]
    fn model_dir_lives_under_models() {
        let cfg = Paths::resolve(&root()).unwrap();
        let dir = cfg.model_dir("paraformer-zh-small-2024-03-09");
        assert_eq!(dir, cfg.root.join("models").join("paraformer-zh-small-2024-03-09"));
    }

    #[test]
    fn part_dir_lives_under_root() {
        let cfg = Paths::resolve(&root()).unwrap();
        assert_eq!(cfg.root.join(".part"), cfg.part_dir());
    }

    #[test]
    fn resolve_creates_the_root() {
        let r = root();
        let cfg = Paths::resolve(&r).unwrap();
        assert!(cfg.root.is_dir());
    }

    #[test]
    fn dirs_stay_under_the_root() {
        let cfg = Paths::resolve(&root()).unwrap();
        let dirs = [
            cfg.runtime_dir("sherpa-onnx", "v2.0.4"),
            cfg.model_dir("paraformer-zh-small-2024-03-09"),
            cfg.part_dir(),
        ];
        for dir in dirs {
            assert!(dir.starts_with(&cfg.root), "{:?} escaped root", dir);
        }
    }

    #[test]
    fn a_traversal_attempt_is_rejected() {
        let cfg = Paths::resolve(&root()).unwrap();
        assert!(cfg.validate_id("../escape").is_err());
        assert!(cfg.validate_id("paraformer-zh").is_ok());
    }

    #[test]
    fn readiness_reflects_what_is_on_disk() {
        let cfg = Paths::resolve(&root()).unwrap();
        assert!(!cfg.model_is_installed("m"));
        std::fs::create_dir_all(cfg.model_dir("m")).unwrap();
        assert!(!cfg.model_is_installed("m"));
        std::fs::write(cfg.model_dir("m").join("model.onnx"), b"x").unwrap();
        assert!(cfg.model_is_installed("m"));

        assert!(!cfg.runtime_is_installed("r", "v1", "bin/entry"));
        let dir = cfg.runtime_dir("r", "v1");
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin").join("entry"), b"x").unwrap();
        assert!(cfg.runtime_is_installed("r", "v1", "bin/entry"));
    }
}
