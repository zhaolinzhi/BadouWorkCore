//! 转写引擎抽象。
//!
//! 领域层（`aionui-meeting-recording`）只依赖这个 trait，不关心是走远程
//! HTTP 还是本地子进程 —— 切换引擎因此只是换一个实现。

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// 引擎类型 —— 对应配置里的 `engine` 字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum EngineKind {
    /// 远程 HTTP 接口（现有实现）。
    #[default]
    Remote,
    /// 本地子进程。
    Local,
}

/// 待转写的音频。
#[derive(Debug, Clone)]
pub struct AudioInput {
    /// 音频字节（本地引擎期望 WAV：16-bit PCM 单声道 16kHz）。
    pub bytes: Vec<u8>,
    /// 原文件名，仅用于日志与诊断。
    pub file_name: String,
}

/// 一段带时间戳的识别结果。
///
/// ⚠️ 实测：sherpa-onnx 除 Whisper 外**不提供**段级时间戳，
/// 所以国产模型的 `start_ms` / `end_ms` 恒为 0，`text` 承载全部内容。
#[derive(Debug, Clone, Serialize)]
pub struct TranscriptSegment {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
    /// 说话人标识；引擎不支持说话人分离时为 `None`。
    pub speaker: Option<String>,
}

/// 转写结果。
#[derive(Debug, Clone, Serialize)]
pub struct Transcript {
    /// 完整文本（各段拼接）。
    pub text: String,
    /// 段级结果；引擎不支持时间戳时为空。
    pub segments: Vec<TranscriptSegment>,
    /// 引擎识别出的语言；未知时为 `None`。
    pub language: Option<String>,
    /// 引擎返回的完整响应，用于诊断（存进 `recording_chunks.raw`）。
    pub raw: String,
}

/// 转写选项。
#[derive(Debug, Clone)]
pub struct TranscribeOptions {
    /// 语言提示（如 `zh`）。`None` 表示让引擎自行检测。
    pub language: Option<String>,
    /// 子进程线程数。`None` 用引擎默认值。
    pub threads: Option<u32>,
    /// 热词，逐行；引擎支持时被注入以提升专有名词准确率。
    pub hotwords: Vec<String>,
    /// 单次调用的超时。
    pub timeout_secs: u64,
}

impl Default for TranscribeOptions {
    fn default() -> Self {
        Self {
            language: None,
            threads: None,
            hotwords: Vec::new(),
            timeout_secs: 600,
        }
    }
}

/// 转写引擎。
#[async_trait]
pub trait Transcriber: Send + Sync {
    /// 转写一片音频。
    async fn transcribe(
        &self,
        audio: &AudioInput,
        opts: &TranscribeOptions,
    ) -> Result<Transcript, crate::error::LocalAsrError>;

    /// 引擎标识（写日志用）。
    fn kind(&self) -> &'static str;
}
