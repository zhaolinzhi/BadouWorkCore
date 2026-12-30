//! 模型与运行时清单。
//!
//! 清单描述「有哪些运行时、每个模型需要什么、从哪下、校验值是什么」。
//! 首发内置在 `assets/catalog.json`（随程序发布），支持远程更新覆盖。
//!
//! ⚠️ 清单里的 `size` / `sha256` / `url` 全部来自**实测下载结果** ——
//!   不凭记忆填写。首发清单只包含已实测跑通的条目。

use serde::{Deserialize, Serialize};

use crate::error::LocalAsrError;

/// 内置清单的原始 JSON。
const BUNDLED_CATALOG: &str = include_str!("../assets/catalog.json");

/// 本地覆盖清单的文件名（放在 `<data_dir>/asr/` 下）。
pub const OVERRIDE_CATALOG_FILE: &str = "catalog.local.json";

/// 本地覆盖清单的形状 —— 只写要改的字段。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogOverrides {
    #[serde(default)]
    pub models: Vec<CatalogOverride>,
    #[serde(default)]
    pub runtimes: Vec<CatalogOverride>,
}

/// 单个条目的覆盖。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogOverride {
    /// 模型 id 或运行时 id。
    pub model_id: Option<String>,
    /// 运行时 id（runtime 条目用）。
    pub runtime_id: Option<String>,
    /// 新的下载地址（`http://` / `https://` / `file://`）。
    pub url: String,
    /// 回落地址。
    #[serde(default)]
    pub fallback_url: Option<String>,
    /// 新的 sha256（换源后若文件不同则必须改）。
    #[serde(default)]
    pub sha256: Option<String>,
    /// 新的字节数。
    #[serde(default)]
    pub size: Option<u64>,
}

/// 模型档位 —— 决定 UI 上的分组与排序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelTier {
    /// 默认档：普通话 · 快 · 准。
    Default,
    /// 极速档。
    Fast,
    /// 高精度档。
    HighAccuracy,
    /// 方言档。
    Dialect,
    /// 英文 / 多语言档。
    Multilingual,
    /// 内部配套件（标点模型等），不在 UI 的模型列表里单独展示。
    Internal,
}

impl ModelTier {
    /// UI 分组顺序。`Internal` 不在其中。
    pub const ALL: &'static [ModelTier] = &[
        ModelTier::Default,
        ModelTier::Fast,
        ModelTier::HighAccuracy,
        ModelTier::Dialect,
        ModelTier::Multilingual,
    ];
}

/// 引擎种类 —— 决定 `sherpa-onnx-offline` 用哪组命令行参数。
///
/// ⚠️ 每种引擎的参数名来自实测。新增引擎必须先实测再改这里。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AsrEngine {
    /// `--tokens= --paraformer=`
    Paraformer,
    /// `--tokens= --sense-voice-model= --sense-voice-language=`
    SenseVoice,
    /// `--tokens= --encoder= --decoder= --joiner=`
    Transducer,
}

/// 清单里的一个归档（模型或运行时都是「下载一个归档 → 校验 → 解压」）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogArchive {
    /// 归档文件名。解压后作为一层目录名。
    pub name: String,
    /// 字节数，用于磁盘预检与进度计算。
    pub size: u64,
    /// sha256 十六进制小写。下载后必须校验。
    pub sha256: String,
    /// 主源（自建镜像）。
    pub url: String,
    /// 回落源（GitHub 官方 releases）。主源失败时改用它。
    #[serde(default)]
    pub fallback_url: Option<String>,
}

impl CatalogArchive {
    /// 依次尝试的下载地址：主源在前，回落源在后。
    pub fn urls(&self) -> Vec<&str> {
        let mut out = vec![self.url.as_str()];
        if let Some(fallback) = self.fallback_url.as_deref().filter(|f| *f != self.url.as_str()) {
            out.push(fallback);
        }
        out
    }
}

/// 运行时（推理引擎）条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogRuntime {
    /// 如 `sherpa-onnx`。
    pub runtime_id: String,
    /// 预编译包的版本号，如 `v2.0.4`。
    pub version: String,
    /// 平台标识，如 `osx-x64` / `win-arm64` / `linux-aarch64`。
    pub platform: String,
    /// 运行时安装包。
    pub archive: CatalogArchive,
    /// 解压后作为转写子进程入口的相对路径。
    pub entry: String,
    /// 解压后作为标点子进程入口的相对路径。
    pub punct_entry: String,
}

/// 一个模型条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogModel {
    pub model_id: String,
    /// 依赖哪个运行时。
    pub runtime_id: String,
    pub display_name: String,
    pub description: String,
    pub tier: ModelTier,
    /// 引擎种类 —— 决定命令行参数。
    pub engine: AsrEngine,
    /// 解压后模型权重的相对路径。
    pub model_file: String,
    /// 解压后 token 表的相对路径。
    pub tokens_file: String,
    /// 语言参数（仅 SenseVoice 用：`auto`/`zh`/`en`/`ja`/`ko`/`yue`）。
    #[serde(default)]
    pub language_arg: Option<String>,
    /// 依赖的其它模型（如标点）。下载时一并处理。
    #[serde(default)]
    pub requires: Vec<String>,
    /// 要求的最低运行时版本。
    #[serde(default)]
    pub engine_min_version: Option<String>,
    /// 模型安装包。
    pub archive: CatalogArchive,
}

impl CatalogModel {
    /// 该模型归档的字节数。
    pub fn total_size(&self) -> u64 {
        self.archive.size
    }
}

/// 完整清单。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Catalog {
    #[serde(default)]
    pub schema_version: u32,
    pub runtimes: Vec<CatalogRuntime>,
    pub models: Vec<CatalogModel>,
}

impl Catalog {
    /// 读内置清单。清单无效时 panic —— 内置资源坏了属于构建事故，
    /// 不该在运行时悄悄降级。
    pub fn from_bundled() -> Self {
        serde_json::from_str(BUNDLED_CATALOG).expect("bundled ASR catalog must be valid JSON")
    }

    /// 读清单，并允许**本地覆盖文件**改写下载地址。
    ///
    /// `<root>/catalog.local.json` 存在时用它覆盖同 id 条目的 `url` /
    /// `fallback_url` / `sha256` / `size`。用途：
    /// - 用户手动下载了模型 → 把 `url` 指到 `file:///...` 或内网 CDN，
    ///   不必重新编译；
    /// - 内网 CDN 换地址 → 改一行 JSON 即可。
    ///
    /// 覆盖文件里**没提到**的条目保持内置值；覆盖文件本身损坏时记 warn
    /// 并回落到内置清单 —— 不能因为一个可选文件让整个功能不可用。
    pub fn load_with_override(root: &std::path::Path) -> Self {
        let mut catalog = Self::from_bundled();
        let override_path = root.join(OVERRIDE_CATALOG_FILE);
        let Ok(raw) = std::fs::read_to_string(&override_path) else {
            return catalog;
        };
        let Ok(overrides) = serde_json::from_str::<CatalogOverrides>(&raw) else {
            tracing::warn!(
                path = %override_path.display(),
                "invalid local catalog override — falling back to the bundled catalog"
            );
            return catalog;
        };

        for o in overrides.models {
            if let Some(model) = o
                .model_id
                .as_ref()
                .and_then(|id| catalog.models.iter_mut().find(|m| m.model_id == *id))
            {
                model.archive.url = o.url;
                if let Some(fallback) = o.fallback_url {
                    model.archive.fallback_url = Some(fallback);
                }
                if let Some(sha) = o.sha256 {
                    model.archive.sha256 = sha;
                }
                if let Some(size) = o.size {
                    model.archive.size = size;
                }
            }
        }
        for o in overrides.runtimes {
            if let Some(runtime) = o
                .runtime_id
                .as_ref()
                .and_then(|id| catalog.runtimes.iter_mut().find(|r| r.runtime_id == *id))
            {
                runtime.archive.url = o.url;
                if let Some(fallback) = o.fallback_url {
                    runtime.archive.fallback_url = Some(fallback);
                }
                if let Some(sha) = o.sha256 {
                    runtime.archive.sha256 = sha;
                }
                if let Some(size) = o.size {
                    runtime.archive.size = size;
                }
            }
        }
        catalog
    }

    /// 按 id 取模型。
    pub fn find_model(&self, model_id: &str) -> Option<&CatalogModel> {
        self.models.iter().find(|m| m.model_id == model_id)
    }

    /// 按 id 取运行时。
    pub fn find_runtime(&self, runtime_id: &str) -> Option<&CatalogRuntime> {
        self.runtimes.iter().find(|r| r.runtime_id == runtime_id)
    }

    /// 取当前平台对应的运行时条目。
    ///
    /// 清单里放全部平台的运行时条目，运行时只匹配当前平台 —— 这样
    /// 一个安装包能覆盖全平台，不用按目标平台重新构建清单。
    pub fn runtime_for_current_platform(&self, runtime_id: &str) -> Option<&CatalogRuntime> {
        let platform = current_platform_id();
        self.runtimes
            .iter()
            .find(|r| r.runtime_id == runtime_id && r.platform == platform)
    }

    /// 列出当前平台可用、且不在 UI 模型列表里的内部模型（标点等）。
    pub fn internal_models(&self) -> Vec<&CatalogModel> {
        self.models.iter().filter(|m| m.tier == ModelTier::Internal).collect()
    }

    /// 列出面向用户的模型（按档位顺序）。
    pub fn user_models(&self) -> Vec<&CatalogModel> {
        let mut out: Vec<&CatalogModel> = Vec::new();
        for tier in ModelTier::ALL {
            out.extend(self.models.iter().filter(|m| m.tier == *tier));
        }
        out
    }
}

/// 当前平台标识 —— 与清单里 `platform` 字段的取值一致。
///
/// 取值形如 `osx-x64` / `osx-arm64` / `win-x64` / `win-arm64` /
/// `linux-x64` / `linux-aarch64`。
pub fn current_platform_id() -> String {
    let os = if cfg!(target_os = "macos") {
        "osx"
    } else if cfg!(target_os = "windows") {
        "win"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "x86_64") {
        "x64"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "unknown"
    };
    // Windows 上 sherpa-onnx 的 arm64 包叫 `win-arm64`，不是 `win-aarch64`。
    let arch = if os == "win" && arch == "aarch64" {
        "arm64"
    } else {
        arch
    };
    format!("{os}-{arch}")
}

/// 解析清单，失败时给出可读的错误。
pub fn parse_catalog(raw: &str) -> Result<Catalog, LocalAsrError> {
    serde_json::from_str(raw).map_err(LocalAsrError::Json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundled_catalog_parses() {
        let catalog = Catalog::from_bundled();
        assert!(!catalog.models.is_empty(), "catalog must list at least one model");
        assert!(!catalog.runtimes.is_empty(), "catalog must list at least one runtime");
    }

    #[test]
    fn exactly_one_user_facing_model_is_the_default_tier() {
        let catalog = Catalog::from_bundled();
        let defaults: Vec<_> = catalog
            .user_models()
            .into_iter()
            .filter(|m| m.tier == ModelTier::Default)
            .collect();
        assert_eq!(defaults.len(), 1, "exactly one default-tier model");
    }

    #[test]
    fn requires_lists_are_resolvable() {
        let catalog = Catalog::from_bundled();
        let ids: std::collections::HashSet<&str> = catalog.models.iter().map(|m| m.model_id.as_str()).collect();
        for model in &catalog.models {
            for req in &model.requires {
                assert!(ids.contains(req.as_str()), "unresolved requirement: {req}");
            }
        }
    }

    #[test]
    fn every_archive_has_a_sha256_and_a_size() {
        let catalog = Catalog::from_bundled();
        for runtime in &catalog.runtimes {
            assert_eq!(runtime.archive.sha256.len(), 64, "{}", runtime.runtime_id);
            assert!(runtime.archive.size > 0);
            assert!(!runtime.archive.url.is_empty());
        }
        for model in &catalog.models {
            assert_eq!(model.archive.sha256.len(), 64, "{}", model.model_id);
            assert!(model.archive.size > 0);
            assert!(!model.archive.url.is_empty());
        }
    }

    #[test]
    fn sha256_values_are_lowercase_hex() {
        let catalog = Catalog::from_bundled();
        for model in &catalog.models {
            let sha = &model.archive.sha256;
            assert!(
                sha.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "{}: {sha}",
                model.model_id
            );
        }
    }

    #[test]
    fn tiers_are_rendered_in_a_stable_order() {
        assert_eq!(
            ModelTier::ALL,
            vec![
                ModelTier::Default,
                ModelTier::Fast,
                ModelTier::HighAccuracy,
                ModelTier::Dialect,
                ModelTier::Multilingual,
            ]
        );
    }

    #[test]
    fn the_bundled_catalog_covers_the_current_platform() {
        let catalog = Catalog::from_bundled();
        assert!(
            catalog.runtime_for_current_platform("sherpa-onnx").is_some(),
            "catalog must ship a runtime for platform {}",
            current_platform_id()
        );
    }

    #[test]
    fn the_default_model_declares_the_punctuation_model_it_needs() {
        let catalog = Catalog::from_bundled();
        let default = catalog
            .user_models()
            .into_iter()
            .find(|m| m.tier == ModelTier::Default)
            .expect("default model");
        assert!(
            default.requires.iter().any(|r| r.contains("punct")),
            "default model must depend on a punctuation model: {:?}",
            default.requires
        );
    }

    #[test]
    fn archive_urls_include_the_fallback_when_present() {
        let archive = CatalogArchive {
            name: "a.tar.bz2".into(),
            size: 1,
            sha256: "x".into(),
            url: "https://mirror/a.tar.bz2".into(),
            fallback_url: Some("https://github/a.tar.bz2".into()),
        };
        assert_eq!(archive.urls().len(), 2);

        let no_fallback = CatalogArchive {
            fallback_url: None,
            ..archive.clone()
        };
        assert_eq!(no_fallback.urls().len(), 1);
    }
}

#[cfg(test)]
mod override_tests {
    use super::*;

    #[test]
    fn a_local_override_file_rewrites_the_download_urls() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join(OVERRIDE_CATALOG_FILE),
            r#"{
                "models": [
                    { "model_id": "paraformer-zh-small-2024-03-09", "url": "file:///tmp/model.tar.bz2" }
                ],
                "runtimes": [
                    { "runtime_id": "sherpa-onnx", "url": "http://mirror.local/runtime.tar.bz2", "sha256": "abc" }
                ]
            }"#,
        )
        .unwrap();

        let catalog = Catalog::load_with_override(root);
        let model = catalog.find_model("paraformer-zh-small-2024-03-09").unwrap();
        assert_eq!(model.archive.url, "file:///tmp/model.tar.bz2");
        // 没被覆盖的字段保持内置值。
        assert_eq!(model.archive.size, 77_920_048);

        let runtime = catalog.runtime_for_current_platform("sherpa-onnx").unwrap();
        assert_eq!(runtime.archive.url, "http://mirror.local/runtime.tar.bz2");
        assert_eq!(runtime.archive.sha256, "abc");
    }

    #[test]
    fn a_broken_override_file_falls_back_to_the_bundled_catalog() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(OVERRIDE_CATALOG_FILE), "{ not json").unwrap();

        let catalog = Catalog::load_with_override(tmp.path());
        // 仍然可用 —— 可选文件坏了不能让功能整个不可用。
        assert!(catalog.find_model("paraformer-zh-small-2024-03-09").is_some());
    }

    #[test]
    fn no_override_file_means_the_bundled_catalog() {
        let tmp = tempfile::tempdir().unwrap();
        let catalog = Catalog::load_with_override(tmp.path());
        let model = catalog.find_model("paraformer-zh-small-2024-03-09").unwrap();
        assert!(model.archive.url.starts_with("https://"));
    }
}
