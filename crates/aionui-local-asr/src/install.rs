//! 安装编排：把清单里的条目下载成磁盘上可用的运行时 / 模型。
//!
//! 就绪检查只判断「目录存在且非空」，不重算几百 MB 的哈希 ——
//! 完整性由安装时的 sha256 保证。

use std::path::PathBuf;
use std::sync::Arc;

use crate::archive;
use crate::catalog::{Catalog, CatalogArchive, CatalogModel};
use crate::download::Downloader;
use crate::error::LocalAsrError;
use crate::paths::Paths;

/// 一个已解压的运行时（供引擎构造用）。
#[derive(Debug, Clone)]
pub struct InstalledRuntime {
    /// 转写子进程入口（绝对路径）。
    pub entry: PathBuf,
    /// 标点子进程入口（绝对路径）。
    pub punct_entry: PathBuf,
}

/// 安装器。
#[derive(Clone)]
pub struct Installer {
    catalog: Arc<Catalog>,
    paths: Arc<Paths>,
    downloader: Downloader,
}

impl Installer {
    pub fn new(catalog: Catalog, paths: Arc<Paths>, client: reqwest::Client) -> Self {
        let downloader = Downloader::new(client, paths.clone());
        Self {
            catalog: Arc::new(catalog),
            paths: paths.clone(),
            downloader,
        }
    }

    /// 底层下载器（供 service 取进度）。
    pub fn downloader(&self) -> &Downloader {
        &self.downloader
    }

    /// 底层目录。
    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    /// 底层清单。
    pub fn catalog(&self) -> Arc<Catalog> {
        self.catalog.clone()
    }

    /// 运行时是否就绪（当前平台的那条条目）。
    pub fn runtime_is_ready(&self, runtime_id: &str) -> bool {
        self.catalog
            .runtime_for_current_platform(runtime_id)
            .is_some_and(|r| self.paths.runtime_is_installed(&r.runtime_id, &r.version, &r.entry))
    }

    /// 解析已安装的运行时；未安装时报错。
    pub fn resolve_runtime(&self, runtime_id: &str) -> Result<InstalledRuntime, LocalAsrError> {
        let runtime = self
            .catalog
            .runtime_for_current_platform(runtime_id)
            .ok_or_else(|| LocalAsrError::NotInstalled(format!("runtime {runtime_id} for current platform")))?;
        if !self
            .paths
            .runtime_is_installed(&runtime.runtime_id, &runtime.version, &runtime.entry)
        {
            return Err(LocalAsrError::NotInstalled(runtime.runtime_id.clone()));
        }
        let dir = self.paths.runtime_dir(&runtime.runtime_id, &runtime.version);
        Ok(InstalledRuntime {
            entry: dir.join(&runtime.entry),
            punct_entry: dir.join(&runtime.punct_entry),
        })
    }

    /// 校验一个模型（含其依赖）是否就绪。
    pub async fn ensure_model_ready(&self, model_id: &str) -> Result<(), LocalAsrError> {
        let model = self
            .catalog
            .find_model(model_id)
            .ok_or_else(|| LocalAsrError::UnknownEntry(model_id.to_owned()))?;
        self.ensure_model_with_dependencies(model).await
    }

    /// 校验模型及其 `requires` 依赖是否都已就绪。
    pub async fn ensure_model_with_dependencies(&self, model: &CatalogModel) -> Result<(), LocalAsrError> {
        // 依赖先行：缺标点模型会让转写产出无标点的文本。
        for dep in &model.requires {
            if !self.paths.model_is_installed(dep) {
                return Err(LocalAsrError::NotInstalled(format!("dependency model {dep}")));
            }
        }
        if !self.paths.model_is_installed(&model.model_id) {
            return Err(LocalAsrError::NotInstalled(model.model_id.clone()));
        }
        Ok(())
    }

    /// 组装一个可用的本地转写引擎。
    ///
    /// 会先校验运行时、模型、依赖模型（标点）全部就绪；缺任何一项都返回
    /// `NotInstalled`，并指明缺的是哪一项 —— 前端要据此提示用户去下载。
    pub fn build_engine(
        &self,
        model_id: &str,
        threads: Option<u32>,
    ) -> Result<crate::local_engine::SherpaOnnxEngine, LocalAsrError> {
        let model = self
            .catalog
            .find_model(model_id)
            .ok_or_else(|| LocalAsrError::UnknownEntry(model_id.to_owned()))?;

        let runtime = self.resolve_runtime(&model.runtime_id)?;
        if !self.paths.model_is_installed(&model.model_id) {
            return Err(LocalAsrError::NotInstalled(model.model_id.clone()));
        }
        // 依赖（标点）必须在自己的模型目录里就绪。
        let punct_model = match model.requires.iter().find(|r| r.contains("punct")) {
            Some(dep_id) => {
                if !self.paths.model_is_installed(dep_id) {
                    return Err(LocalAsrError::NotInstalled(format!("dependency model {dep_id}")));
                }
                let dep_file = self
                    .catalog
                    .find_model(dep_id)
                    .map(|d| d.model_file.clone())
                    .unwrap_or_else(|| "model.int8.onnx".to_owned());
                Some(self.paths.model_dir(dep_id).join(dep_file))
            }
            None => None,
        };

        let layout = crate::local_engine::SherpaModelLayout {
            model_file: model.model_file.clone(),
            tokens_file: model.tokens_file.clone(),
            punct_model,
            engine: model.engine,
            language_arg: model.language_arg.clone(),
        };
        let _ = threads;
        Ok(crate::local_engine::SherpaOnnxEngine::new(
            runtime.entry,
            Some(runtime.punct_entry),
            self.paths.model_dir(&model.model_id),
            layout,
        ))
    }

    /// 安装一个模型及其依赖（顺序：依赖 → 本体）。
    pub async fn install_model(&self, model_id: &str) -> Result<(), LocalAsrError> {
        let model = self
            .catalog
            .find_model(model_id)
            .ok_or_else(|| LocalAsrError::UnknownEntry(model_id.to_owned()))?;

        for dep in model.requires.clone() {
            if let Some(dep_model) = self.catalog.find_model(&dep).cloned() {
                self.install_archive(&dep_model.model_id, &dep_model.archive).await?;
            }
        }
        self.install_archive(&model.model_id, &model.archive).await
    }

    /// 安装一个运行时（下载归档 → 校验 → 解压 → 入口加可执行位）。
    pub async fn install_runtime(&self, runtime_id: &str) -> Result<(), LocalAsrError> {
        let runtime = self
            .catalog
            .runtime_for_current_platform(runtime_id)
            .cloned()
            .ok_or_else(|| LocalAsrError::NotInstalled(format!("runtime {runtime_id}")))?;

        let dir = self.paths.runtime_dir(&runtime.runtime_id, &runtime.version);
        if dir.join(&runtime.entry).is_file() {
            return Ok(());
        }

        let staging = self.paths.part_dir().join(format!("{}-staging", runtime.runtime_id));
        let _ = std::fs::remove_dir_all(&staging);
        self.install_archive_to(&runtime.archive, &staging).await?;

        let top = archive::extract_tar_bz2(&staging.join(&runtime.archive.name), &dir).map_err(|e| {
            LocalAsrError::ExtractFailed {
                path: runtime.archive.name.clone(),
                reason: e.to_string(),
            }
        })?;

        // 运行时目录里的可执行文件全部加执行位，并去掉 macOS 隔离属性。
        // 包里的 bin/ 下二进制不少，逐个加比精确匹配 entry 更省心。
        let bin_dir = dir.join("bin");
        if let Ok(entries) = std::fs::read_dir(&bin_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    archive::make_executable(&path)?;
                    archive::strip_quarantine(&path);
                }
            }
        }
        let _ = std::fs::remove_dir_all(&staging);

        if !dir.join(&runtime.entry).is_file() {
            return Err(LocalAsrError::ExtractFailed {
                path: runtime.archive.name.clone(),
                reason: format!("entry not found after extract: {}", runtime.entry),
            });
        }
        let _ = top;
        Ok(())
    }

    /// 下载 + 解压一个归档到 `<root>/models/<model_id>/`。
    async fn install_archive(&self, model_id: &str, ar: &CatalogArchive) -> Result<(), LocalAsrError> {
        self.paths.validate_id(model_id)?;
        let dest_dir = self.paths.model_dir(model_id);
        // 已就绪则跳过 —— 安装是幂等的。
        if self.paths.model_is_installed(model_id) {
            return Ok(());
        }
        let staging = self.paths.part_dir().join(format!("{model_id}-staging"));
        let _ = std::fs::remove_dir_all(&staging);
        self.install_archive_to(ar, &staging).await?;

        let top =
            archive::extract_tar_bz2(&staging.join(&ar.name), &dest_dir).map_err(|e| LocalAsrError::ExtractFailed {
                path: ar.name.clone(),
                reason: e.to_string(),
            })?;
        let _ = std::fs::remove_dir_all(&staging);

        if top.is_empty() {
            return Err(LocalAsrError::ExtractFailed {
                path: ar.name.clone(),
                reason: "archive had no top-level directory to strip".into(),
            });
        }
        Ok(())
    }

    /// 只下载（不解压）到 `dest_dir`。
    async fn install_archive_to(&self, ar: &CatalogArchive, dest_dir: &std::path::Path) -> Result<(), LocalAsrError> {
        self.downloader
            .download(&crate::download::DownloadRequest {
                urls: ar.urls().into_iter().map(str::to_owned).collect(),
                dest_dir: dest_dir.to_path_buf(),
                file_name: ar.name.clone(),
                expected_size: ar.size,
                expected_sha256: ar.sha256.clone(),
            })
            .await
    }
}
