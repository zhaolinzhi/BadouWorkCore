//! 本地 ASR 的业务逻辑：清单查询、安装编排、进度查询。
//!
//! service 不 import axum —— 请求响应转换在 `routes.rs`。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aionui_api_types::{
    LocalAsrCatalogResponse, LocalAsrDownloadProgress, LocalAsrInstallResponse, LocalAsrModel, LocalAsrModelTier,
    LocalAsrRuntime, LocalAsrRuntimeInstallResponse,
};
use aionui_common::{generate_prefixed_id, now_ms};

use crate::catalog::{Catalog, ModelTier};
use crate::error::LocalAsrError;
use crate::install::Installer;

/// 一次安装任务的进度记录。
#[derive(Debug, Clone)]
struct TaskProgress {
    file_name: String,
    downloaded_bytes: u64,
    total_bytes: u64,
    status: String,
    error: Option<String>,
}

/// 本地 ASR 服务。
#[derive(Clone)]
pub struct LocalAsrService {
    catalog: Arc<Catalog>,
    installer: Arc<Installer>,
    tasks: Arc<Mutex<HashMap<String, TaskProgress>>>,
}

impl LocalAsrService {
    pub fn new(catalog: Catalog, installer: Arc<Installer>) -> Self {
        Self {
            catalog: Arc::new(catalog),
            installer,
            tasks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 清单 + 已安装状态。
    ///
    /// 只返回**当前平台**的运行时条目 —— 清单里放着全平台的包，
    /// 但用户在某个系统上只需要、也只应看到自己的那个。
    pub fn catalog_response(&self) -> LocalAsrCatalogResponse {
        LocalAsrCatalogResponse {
            runtimes: self
                .catalog
                .runtimes
                .iter()
                .filter(|r| r.platform == crate::catalog::current_platform_id())
                .map(|r| LocalAsrRuntime {
                    runtime_id: r.runtime_id.clone(),
                    version: r.version.clone(),
                    installed: self
                        .installer
                        .paths()
                        .runtime_is_installed(&r.runtime_id, &r.version, &r.entry),
                    platform: r.platform.clone(),
                    size_bytes: r.archive.size,
                })
                .collect(),
            models: self
                .catalog
                .user_models()
                .into_iter()
                .map(|m| LocalAsrModel {
                    model_id: m.model_id.clone(),
                    display_name: m.display_name.clone(),
                    description: m.description.clone(),
                    tier: wire_tier(m.tier),
                    size_bytes: m.total_size(),
                    installed: self.installer.paths().model_is_installed(&m.model_id),
                    requires: m.requires.clone(),
                })
                .collect(),
        }
    }

    /// 发起一个模型的下载任务，立即返回 task_id。
    pub fn start_install(&self, model_id: &str) -> Result<LocalAsrInstallResponse, LocalAsrError> {
        let model = self
            .catalog
            .find_model(model_id)
            .ok_or_else(|| LocalAsrError::UnknownEntry(model_id.to_owned()))?
            .clone();

        // 依赖先行：缺标点模型会让转写产出无标点的文本。
        let mut ordered = model.requires.clone();
        ordered.push(model.model_id.clone());

        let task_id = generate_prefixed_id("asr");
        {
            let mut tasks = self.tasks.lock().unwrap();
            for id in &ordered {
                tasks.insert(
                    id.clone(),
                    TaskProgress {
                        file_name: id.clone(),
                        downloaded_bytes: 0,
                        total_bytes: 0,
                        status: "pending".into(),
                        error: None,
                    },
                );
            }
        }

        let installer = self.installer.clone();
        let tasks = self.tasks.clone();
        tokio::spawn(async move {
            for id in ordered {
                {
                    let mut guard = tasks.lock().unwrap();
                    if let Some(t) = guard.get_mut(&id) {
                        t.status = "downloading".into();
                    }
                }
                let result = installer.install_model(&id).await;
                let mut guard = tasks.lock().unwrap();
                match result {
                    Ok(()) => {
                        if let Some(t) = guard.get_mut(&id) {
                            t.status = "done".into();
                            t.downloaded_bytes = t.total_bytes;
                        }
                    }
                    Err(e) => {
                        if let Some(t) = guard.get_mut(&id) {
                            t.status = "failed".into();
                            t.error = Some(e.to_string());
                        }
                    }
                }
            }
        });

        Ok(LocalAsrInstallResponse { task_id })
    }

    /// 发起一个运行时的下载任务。
    pub fn start_runtime_install(&self, runtime_id: &str) -> Result<LocalAsrRuntimeInstallResponse, LocalAsrError> {
        if self.catalog.runtime_for_current_platform(runtime_id).is_none() {
            return Err(LocalAsrError::UnknownEntry(runtime_id.to_owned()));
        }
        let task_id = generate_prefixed_id("asr");
        {
            let mut tasks = self.tasks.lock().unwrap();
            tasks.insert(
                task_id.clone(),
                TaskProgress {
                    file_name: runtime_id.to_owned(),
                    downloaded_bytes: 0,
                    total_bytes: 0,
                    status: "pending".into(),
                    error: None,
                },
            );
        }

        let installer = self.installer.clone();
        let tasks = self.tasks.clone();
        let owned_runtime_id = runtime_id.to_owned();
        let spawn_task_id = task_id.clone();
        tokio::spawn(async move {
            #[allow(clippy::redundant_clone)]
            {
                let mut guard = tasks.lock().unwrap();
                if let Some(t) = guard.get_mut(&spawn_task_id) {
                    t.status = "downloading".into();
                }
            }
            let result = installer.install_runtime(&owned_runtime_id).await;
            let mut guard = tasks.lock().unwrap();
            match result {
                Ok(()) => {
                    if let Some(t) = guard.get_mut(&spawn_task_id) {
                        t.status = "done".into();
                    }
                }
                Err(e) => {
                    if let Some(t) = guard.get_mut(&spawn_task_id) {
                        t.status = "failed".into();
                        t.error = Some(e.to_string());
                    }
                }
            }
        });

        Ok(LocalAsrRuntimeInstallResponse { task_id })
    }

    /// 查一个任务的进度。
    pub fn task_progress(&self, task_id: &str) -> Result<LocalAsrDownloadProgress, LocalAsrError> {
        let tasks = self.tasks.lock().unwrap();
        let t = tasks
            .get(task_id)
            .ok_or_else(|| LocalAsrError::UnknownEntry(task_id.to_owned()))?;
        Ok(LocalAsrDownloadProgress {
            task_id: task_id.to_owned(),
            file_name: t.file_name.clone(),
            downloaded_bytes: t.downloaded_bytes,
            total_bytes: t.total_bytes,
            status: t.status.clone(),
            error: t.error.clone(),
        })
    }
}

/// 领域档位 → wire 档位。
fn wire_tier(tier: ModelTier) -> LocalAsrModelTier {
    match tier {
        ModelTier::Default => LocalAsrModelTier::Default,
        ModelTier::Fast => LocalAsrModelTier::Fast,
        ModelTier::HighAccuracy => LocalAsrModelTier::HighAccuracy,
        ModelTier::Dialect => LocalAsrModelTier::Dialect,
        ModelTier::Multilingual => LocalAsrModelTier::Multilingual,
        // Internal（标点等配套件）不在用户模型列表里出现。
        ModelTier::Internal => LocalAsrModelTier::Multilingual,
    }
}

/// 当前时间（测试用）。
pub fn timestamp_ms() -> i64 {
    now_ms()
}
