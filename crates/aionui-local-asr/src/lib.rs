//! 本地语音转写能力层。
//!
//! 对外暴露两件东西：
//! 1. [`catalog`] —— 模型与运行时的清单、下载、安装状态；
//! 2. [`engine`] —— [`Transcriber`] trait 与子进程实现，供领域层调用。
//!
//! 本 crate **不耦合 LLM 业务编排**：把口语/方言整理成标准书面中文的
//! HTTP 调用在 [`polish`]，而「何时整理、失败如何降级」属于领域层
//! （`aionui-meeting-recording` 的 service）。

#![warn(clippy::disallowed_types)]

pub mod archive;
pub mod catalog;
pub mod download;
pub mod engine;
pub mod error;
pub mod install;
pub mod local_engine;
pub mod paths;
pub mod polish;
pub mod routes;
pub mod service;
pub mod wav;

pub use catalog::{AsrEngine, Catalog, CatalogModel, ModelTier};
pub use engine::{AudioInput, EngineKind, TranscribeOptions, Transcriber, Transcript, TranscriptSegment};
pub use error::LocalAsrError;
pub use install::{InstalledRuntime, Installer};
pub use local_engine::SherpaOnnxEngine;
pub use paths::Paths;
pub use routes::{LocalAsrRouterState, local_asr_routes};
pub use service::LocalAsrService;
