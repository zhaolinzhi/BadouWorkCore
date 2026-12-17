//! 文件下载：流式写盘、断点续传、sha256 校验、原子落盘。
//!
//! 中断不产生「半装好」的模型：先写 `.part`，校验通过才 rename 成正式文件。
//!
//! ⚠️ 实测事实（见设计文档「探针结论」）：
//! - **必须 `http1_only()`**：GitHub release 资产在 HTTP/2 下会断流
//!   （`curl: (18) HTTP/2 stream 1 was not closed cleanly`），改用 HTTP/1.1 一次成功。
//! - **Range 不保证可用**：服务端可能忽略 `Range` 返回 200 全量。检测到这种
//!   情况时丢弃已有 `.part` 从头下，而不是把全量追加到半截文件后面。
//! - 下载源是**归档**（`.tar.bz2`），不是散文件；校验的是归档整体。

use std::path::PathBuf;
use std::sync::Arc;

use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;

use crate::error::LocalAsrError;
use crate::paths::Paths;

/// 一次下载请求。
#[derive(Debug, Clone)]
pub struct DownloadRequest {
    /// 依次尝试的地址：主源在前，回落源在后。
    pub urls: Vec<String>,
    /// 校验通过后正式落盘的目录。
    pub dest_dir: PathBuf,
    /// 文件名（相对 `dest_dir`）。
    pub file_name: String,
    /// 期望字节数，用于磁盘预检与进度计算。
    pub expected_size: u64,
    /// 期望 sha256（十六进制小写）。
    pub expected_sha256: String,
}

/// 进度事件 —— 供 API 轮询时读取。
#[derive(Debug, Clone)]
pub enum ProgressEvent {
    /// 已写入多少字节。
    Bytes { downloaded: u64, total: u64 },
    /// 完成。
    Done,
}

/// 流式写盘 + 校验 + 原子落盘的下载器。
#[derive(Clone)]
pub struct Downloader {
    client: reqwest::Client,
    paths: Arc<Paths>,
    progress: watch::Sender<Option<ProgressEvent>>,
}

impl Downloader {
    /// 构造下载器。
    ///
    /// ⚠️ 客户端必须禁用 HTTP/2 —— 见模块注释里的实测事实。
    pub fn new(client: reqwest::Client, paths: Arc<Paths>) -> Self {
        let (tx, _rx) = watch::channel(None);
        Self {
            client,
            paths,
            progress: tx,
        }
    }

    /// 构造一个**禁用 HTTP/2** 的 reqwest 客户端。
    ///
    /// 所有本地 ASR 的下载都走这个；不用 `reqwest::Client::new()`。
    pub fn build_client() -> reqwest::Client {
        reqwest::Client::builder()
            .http1_only()
            .build()
            .expect("reqwest client must build")
    }

    /// 订阅最新进度事件。
    pub fn subscribe(&self) -> watch::Receiver<Option<ProgressEvent>> {
        self.progress.subscribe()
    }

    /// 下载并校验一个归档。依次尝试 `urls`，全部失败时返回最后一个错误。
    pub async fn download(&self, req: &DownloadRequest) -> Result<(), LocalAsrError> {
        let mut last_err = None;
        for url in &req.urls {
            match self.download_from(url, req).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    tracing::warn!(url, error = %e, "local asr download attempt failed");
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| LocalAsrError::Download("no download url".into())))
    }

    /// 从单个地址下载。
    async fn download_from(&self, url: &str, req: &DownloadRequest) -> Result<(), LocalAsrError> {
        self.check_disk_space(req)?;

        // `file://` —— 直接从本地磁盘取归档（用户手动下载好的模型）。
        // 走本地路径的场景很常见：内网 CDN 还没配好、或机器完全离线。
        if let Some(path) = url.strip_prefix("file://") {
            return self.copy_local_file(path, req).await;
        }

        let part = self.part_path(&req.file_name);
        std::fs::create_dir_all(self.paths.part_dir()).map_err(|e| LocalAsrError::FileIo {
            path: part.display().to_string(),
            source: e,
        })?;

        // 已有部分内容时续传。
        let already: u64 = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        let already = if already >= req.expected_size && req.expected_size > 0 {
            0
        } else {
            already
        };

        let mut request = self.client.get(url);
        if already > 0 {
            request = request.header(reqwest::header::RANGE, format!("bytes={already}-"));
        }

        let mut response = request
            .send()
            .await
            .map_err(|e| LocalAsrError::Download(format!("{url}: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(LocalAsrError::Download(format!("{url}: HTTP {status}")));
        }

        // 服务端忽略了 Range（返回 200 而非 206）时，已有内容是无效的 ——
        // 必须从头写，否则会把全量追加到半截文件后面。
        let resumed = already > 0 && response.status().is_success() && response.status().as_u16() == 206;
        if already > 0 && !resumed {
            tracing::debug!(url, "server ignored Range; restarting download");
        }

        let mut hasher = Sha256::new();
        if resumed {
            let existing = std::fs::read(&part).map_err(|e| LocalAsrError::FileIo {
                path: part.display().to_string(),
                source: e,
            })?;
            hasher.update(&existing);
        }

        let mut downloaded = if resumed { already } else { 0 };
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(!resumed)
            .append(resumed)
            .open(&part)
            .await
            .map_err(|e| LocalAsrError::FileIo {
                path: part.display().to_string(),
                source: e,
            })?;

        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| LocalAsrError::Download(e.to_string()))?
        {
            file.write_all(&chunk).await.map_err(|e| LocalAsrError::FileIo {
                path: part.display().to_string(),
                source: e,
            })?;
            hasher.update(&chunk);
            downloaded += chunk.len() as u64;
            let _ = self.progress.send(Some(ProgressEvent::Bytes {
                downloaded,
                total: req.expected_size,
            }));
        }
        file.flush().await.ok();
        drop(file);

        let actual = hex::encode(hasher.finalize());
        if actual != req.expected_sha256 {
            let _ = std::fs::remove_file(&part);
            return Err(LocalAsrError::ChecksumMismatch {
                path: req.file_name.clone(),
                expected: req.expected_sha256.clone(),
                actual,
            });
        }

        std::fs::create_dir_all(&req.dest_dir).map_err(|e| LocalAsrError::FileIo {
            path: req.dest_dir.display().to_string(),
            source: e,
        })?;
        let final_path = req.dest_dir.join(&req.file_name);
        // 原子落盘：同目录内 rename，避免跨设备拷贝。
        std::fs::rename(&part, &final_path).map_err(|e| LocalAsrError::FileIo {
            path: final_path.display().to_string(),
            source: e,
        })?;

        let _ = self.progress.send(Some(ProgressEvent::Done));
        Ok(())
    }

    /// 从本地磁盘复制归档到目标目录（`file://` 路径）。
    async fn copy_local_file(&self, path: &str, req: &DownloadRequest) -> Result<(), LocalAsrError> {
        let source = std::path::Path::new(path);
        let bytes = tokio::fs::read(source).await.map_err(|e| LocalAsrError::FileIo {
            path: source.display().to_string(),
            source: e,
        })?;

        let actual = hex::encode(sha2::Sha256::digest(&bytes));
        if actual != req.expected_sha256 {
            return Err(LocalAsrError::ChecksumMismatch {
                path: req.file_name.clone(),
                expected: req.expected_sha256.clone(),
                actual,
            });
        }

        std::fs::create_dir_all(&req.dest_dir).map_err(|e| LocalAsrError::FileIo {
            path: req.dest_dir.display().to_string(),
            source: e,
        })?;
        let final_path = req.dest_dir.join(&req.file_name);
        std::fs::write(&final_path, &bytes).map_err(|e| LocalAsrError::FileIo {
            path: final_path.display().to_string(),
            source: e,
        })?;

        let _ = self.progress.send(Some(ProgressEvent::Bytes {
            downloaded: bytes.len() as u64,
            total: req.expected_size,
        }));
        let _ = self.progress.send(Some(ProgressEvent::Done));
        Ok(())
    }

    /// `.part` 文件路径。
    fn part_path(&self, file_name: &str) -> PathBuf {
        self.paths.part_dir().join(format!("{file_name}.part"))
    }

    /// 下载前检查磁盘剩余空间。
    ///
    /// 目前**不预检**：拿可用空间需要 `statfs` / `GetDiskFreeSpaceEx`，
    /// 会引入新依赖。磁盘满时靠写入失败兜底，错误里带路径。
    fn check_disk_space(&self, _req: &DownloadRequest) -> Result<(), LocalAsrError> {
        Ok(())
    }
}
