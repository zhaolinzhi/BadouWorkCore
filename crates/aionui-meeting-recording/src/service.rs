use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use aionui_api_types::{
    CreateRecordingRequest, CreateRecordingResponse, MeetingRecordingResponse, RecordingChunkResponse,
    TranscribeRecordingResponse,
};
use aionui_common::{ProviderWithModel, generate_prefixed_id, now_ms};
use aionui_db::IMeetingRecordingRepository;
use aionui_db::models::{MeetingRecordingRow, RecordingChunkRow};
use aionui_system::client_pref::ClientPrefService;

use aionui_local_asr::{EngineKind, SherpaOnnxEngine, TranscribeOptions, Transcriber};

use crate::chunk_store::{ChunkStore, extension_for_mime};
use crate::error::MeetingRecordingError;
use crate::stt::{RecordingSttConfig, TranscribeOutcome, extract_webm_header, repair_webm_chunk, transcribe_bytes};
use crate::transcript::{
    POLISH_STATUS_DONE, POLISH_STATUS_FAILED, POLISH_STATUS_PENDING, POLISH_STATUS_RUNNING, POLISH_STATUS_TRANSCRIBED,
    compute_transcript_state,
};
use crate::workspace::WorkspaceConfig;

/// 启动回填单批处理的行数上限 —— 剩余的行留给下次启动继续。
const BACKFILL_BATCH_LIMIT: u32 = 200;

/// 会议录音的业务逻辑。
///
/// service 不 import axum —— 请求响应转换在 `routes.rs`。
#[derive(Clone)]
pub struct MeetingRecordingService {
    repo: Arc<dyn IMeetingRecordingRepository>,
    chunk_store: ChunkStore,
    workspace: WorkspaceConfig,
    client_pref: ClientPrefService,
    /// 本地转写：安装器（组装引擎、查安装状态）。
    local_installer: Option<Arc<aionui_local_asr::Installer>>,
    /// LLM 整理用：provider 仓储（取 base_url 与解密后的 api_key）。
    provider_repo: Option<Arc<dyn aionui_db::IProviderRepository>>,
    /// LLM 整理用：provider api_key 的解密密钥。
    encryption_key: Option<[u8; 32]>,
    /// 整理候选排序用：最近会话的模型代表「用户当前在用的模型」。
    conversation_repo: Option<Arc<dyn aionui_db::IConversationRepository>>,
    /// 已被请求取消的录音 id。转写 walker 在片与片之间检查它。
    cancelled: Arc<Mutex<HashSet<String>>>,
}

impl MeetingRecordingService {
    pub fn new(
        repo: Arc<dyn IMeetingRecordingRepository>,
        chunk_store: ChunkStore,
        workspace: WorkspaceConfig,
        client_pref: ClientPrefService,
    ) -> Self {
        Self {
            repo,
            chunk_store,
            workspace,
            client_pref,
            local_installer: None,
            provider_repo: None,
            encryption_key: None,
            conversation_repo: None,
            cancelled: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// 注入本地转写安装器。未注入时本地引擎不可用（回落到报错而非 panic）。
    pub fn with_local_installer(mut self, installer: Arc<aionui_local_asr::Installer>) -> Self {
        self.local_installer = Some(installer);
        self
    }

    /// 注入 LLM 整理所需依赖（provider 仓储 + 解密钥）。
    ///
    /// 未注入时整理直接跳过 —— 整理是**可选增强**，缺依赖不该影响转写。
    pub fn with_polish_deps(mut self, repo: Arc<dyn aionui_db::IProviderRepository>, encryption_key: [u8; 32]) -> Self {
        self.provider_repo = Some(repo);
        self.encryption_key = Some(encryption_key);
        self
    }

    /// 注入会话仓储 —— 用于把「用户最近在用的模型」排进整理候选首位。
    /// 未注入时候选顺序退化为「显式配置 → 其余启用的 provider」。
    pub fn with_conversation_repo(mut self, repo: Arc<dyn aionui_db::IConversationRepository>) -> Self {
        self.conversation_repo = Some(repo);
        self
    }

    // ── 读 ────────────────────────────────────────────────────────

    /// 列出某账号的全部录音（含每片的转写状态）。
    pub async fn list_recordings(&self, user_id: &str) -> Result<Vec<MeetingRecordingResponse>, MeetingRecordingError> {
        let recordings = self.repo.list_recordings(user_id).await?;
        let mut out = Vec::with_capacity(recordings.len());
        for row in recordings {
            out.push(self.build_response(&row).await?);
        }
        Ok(out)
    }

    /// 取某条录音（含每片的转写状态）。
    pub async fn get_recording(
        &self,
        id: &str,
        user_id: &str,
    ) -> Result<MeetingRecordingResponse, MeetingRecordingError> {
        let row = self
            .repo
            .get_recording(id, user_id)
            .await?
            .ok_or_else(|| MeetingRecordingError::RecordingNotFound(id.to_owned()))?;
        self.build_response(&row).await
    }

    async fn build_response(
        &self,
        row: &MeetingRecordingRow,
    ) -> Result<MeetingRecordingResponse, MeetingRecordingError> {
        let chunks = self.repo.list_chunks(&row.id, &row.user_id).await?;
        Ok(MeetingRecordingResponse {
            id: row.id.clone(),
            name: row.name.clone(),
            mime_type: row.mime_type.clone(),
            duration_ms: row.duration_ms,
            chunks: chunks
                .iter()
                .map(|c| RecordingChunkResponse {
                    index: c.chunk_index,
                    duration_ms: c.duration_ms,
                    status: c.status.clone(),
                    transcription: c.transcription.clone(),
                    error: c.error.clone(),
                })
                .collect(),
            created_at: row.created_at,
            updated_at: row.updated_at,
            polished_text: row.polished_text.clone(),
            polish_status: row.polish_status.clone(),
            polish_error: row.polish_error.clone(),
        })
    }

    // ── 写 ────────────────────────────────────────────────────────

    /// 建一条录音记录。音频切片随后逐片上传。
    pub async fn create_recording(
        &self,
        req: CreateRecordingRequest,
        user_id: &str,
    ) -> Result<CreateRecordingResponse, MeetingRecordingError> {
        if req.name.trim().is_empty() {
            return Err(MeetingRecordingError::InvalidRequest(
                "recording name must not be empty".into(),
            ));
        }
        let now = now_ms();
        let row = MeetingRecordingRow {
            id: generate_prefixed_id("mr"),
            name: req.name.trim().to_owned(),
            mime_type: req.mime_type.clone(),
            duration_ms: req.duration_ms.max(0),
            user_id: user_id.to_owned(),
            created_at: now,
            updated_at: now,
            polished_text: None,
            polish_status: POLISH_STATUS_PENDING.into(),
            polish_error: None,
        };
        self.repo.insert_recording(&row).await?;
        Ok(CreateRecordingResponse { id: row.id })
    }

    /// 上传一片音频：落盘 + 写库。
    ///
    /// 同一片重复上传会覆盖磁盘文件，但库里已存在 `(recording_id, chunk_index)`
    /// 时报冲突 —— 前端不应该重复上传同一片。
    pub async fn upload_chunk(
        &self,
        recording_id: &str,
        chunk_index: i64,
        user_id: &str,
        bytes: Vec<u8>,
    ) -> Result<RecordingChunkResponse, MeetingRecordingError> {
        let recording = self
            .repo
            .get_recording(recording_id, user_id)
            .await?
            .ok_or_else(|| MeetingRecordingError::RecordingNotFound(recording_id.to_owned()))?;

        let extension = extension_for_mime(&recording.mime_type);
        let file_path = self
            .chunk_store
            .save(user_id, recording_id, chunk_index, &extension, bytes)
            .await?;

        let existing = self.repo.list_chunks(recording_id, user_id).await?;
        if existing.iter().any(|c| c.chunk_index == chunk_index) {
            return Err(MeetingRecordingError::DuplicateChunk(format!(
                "chunk {chunk_index} of {recording_id}"
            )));
        }

        let now = now_ms();
        let row = RecordingChunkRow {
            id: generate_prefixed_id("rc"),
            recording_id: recording_id.to_owned(),
            chunk_index,
            file_path,
            duration_ms: 0,
            transcription: None,
            raw: None,
            status: "pending".into(),
            error: None,
            user_id: user_id.to_owned(),
            created_at: now,
            updated_at: now,
        };
        self.repo.insert_chunk(&row).await?;

        Ok(RecordingChunkResponse {
            index: row.chunk_index,
            duration_ms: row.duration_ms,
            status: row.status.clone(),
            transcription: None,
            error: None,
        })
    }

    /// 保存一片 WAV（本地转写用的 PCM 分片）。
    ///
    /// 切片行必须已存在（先传 webm 再传 pcm）；缺行时明确报错。
    pub async fn save_chunk_pcm(
        &self,
        recording_id: &str,
        chunk_index: i64,
        user_id: &str,
        bytes: Vec<u8>,
    ) -> Result<(), MeetingRecordingError> {
        let recording = self
            .repo
            .get_recording(recording_id, user_id)
            .await?
            .ok_or_else(|| MeetingRecordingError::RecordingNotFound(recording_id.to_owned()))?;
        let existing = self.repo.list_chunks(recording_id, user_id).await?;
        if !existing.iter().any(|c| c.chunk_index == chunk_index) {
            return Err(MeetingRecordingError::ChunkNotFound(format!(
                "chunk {chunk_index} of {recording_id}"
            )));
        }
        let _ = recording;
        self.chunk_store
            .save_pcm(user_id, recording_id, chunk_index, "wav", bytes)
            .await?;
        Ok(())
    }

    /// 读取一片音频的字节。
    pub async fn read_chunk(
        &self,
        recording_id: &str,
        chunk_index: i64,
        user_id: &str,
    ) -> Result<(Vec<u8>, String), MeetingRecordingError> {
        let recording = self
            .repo
            .get_recording(recording_id, user_id)
            .await?
            .ok_or_else(|| MeetingRecordingError::RecordingNotFound(recording_id.to_owned()))?;
        let extension = extension_for_mime(&recording.mime_type);
        let bytes = self
            .chunk_store
            .read(user_id, recording_id, chunk_index, &extension)
            .await?;
        Ok((bytes, recording.mime_type))
    }

    /// 删一条录音：先删库里的行与切片，再删磁盘目录。
    pub async fn delete_recording(&self, recording_id: &str, user_id: &str) -> Result<(), MeetingRecordingError> {
        self.repo.delete_recording(recording_id, user_id).await?;
        // 磁盘目录是残留 —— 删不掉也不该让整个删除失败（行已经没了）。
        let _ = self.chunk_store.remove_recording(user_id, recording_id).await;
        Ok(())
    }

    // ── 转写 ──────────────────────────────────────────────────────

    /// 起一个后台转写任务，立即返回。
    ///
    /// 响应不等转写完成 —— 前端轮询 `GET /api/meeting-recordings/{id}`
    /// 看每片的状态。
    pub async fn start_transcription(
        &self,
        recording_id: &str,
        user_id: &str,
    ) -> Result<TranscribeRecordingResponse, MeetingRecordingError> {
        let recording = self
            .repo
            .get_recording(recording_id, user_id)
            .await?
            .ok_or_else(|| MeetingRecordingError::RecordingNotFound(recording_id.to_owned()))?;

        // 新一轮转写清掉上一轮遗留的取消标记，否则重试永远启动不了。
        self.cancelled.lock().unwrap().remove(recording_id);

        let repo = self.repo.clone();
        let chunk_store = self.chunk_store.clone();
        let client_pref = self.client_pref.clone();
        let cancelled = self.cancelled.clone();
        let local_installer = self.local_installer.clone();
        // 整理依赖在 spawn 之前取好 —— 闭包是 `move` 的，拿不到 `&self`。
        let polish_deps = self.polish_deps();
        let conversation_repo = self.conversation_repo.clone();
        // 后台任务独占一份 id —— 下面的返回值还要用它。
        let task_recording_id = recording_id.to_owned();
        let user_id = user_id.to_owned();
        let mime_type = recording.mime_type.clone();

        // 后台任务：串行走每一片。
        tokio::spawn(async move {
            let config = RecordingSttConfig::load(&client_pref, &user_id).await;
            let client = reqwest::Client::new();
            let extension = extension_for_mime(&mime_type);

            let chunks = match repo.list_chunks(&task_recording_id, &user_id).await {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("meeting recording {task_recording_id}: list chunks failed: {e}");
                    return;
                }
            };

            // webm 切片修复用的 header：从第 0 片借。
            let webm_header = if mime_type.contains("webm") && !chunks.is_empty() {
                match chunk_store
                    .read(&user_id, &task_recording_id, chunks[0].chunk_index, &extension)
                    .await
                {
                    Ok(bytes) => extract_webm_header(&bytes),
                    Err(_) => None,
                }
            } else {
                None
            };

            // 本地引擎：按需组装一次，所有分片复用。
            let local_engine = match config.engine {
                EngineKind::Local => match build_local_engine(&local_installer, &config) {
                    Ok(engine) => Some(engine),
                    Err(e) => {
                        // 本地引擎不可用（没装运行时/模型）：明确落库失败，
                        // 而不是静默跑远程或把分片留在 pending。
                        let reason = format!("local engine unavailable: {e}");
                        tracing::warn!("meeting recording {task_recording_id}: {reason}");
                        for chunk in &chunks {
                            let _ = repo.update_chunk_failed(&chunk.id, &user_id, &reason).await;
                        }
                        return;
                    }
                },
                EngineKind::Remote => None,
            };

            // 本轮是否真的重转了分片 —— 决定要不要覆盖已有的成品文本。
            let mut transcribed_any = false;

            for chunk in chunks {
                // 已转写过的片跳过。
                if chunk.status == "transcribed" {
                    continue;
                }
                // 协作式取消：片与片之间检查。当前片的请求会自然跑完。
                if cancelled.lock().unwrap().contains(&task_recording_id) {
                    break;
                }

                let outcome = match local_engine.as_ref() {
                    Some(engine) => {
                        // 本地引擎吃 WAV 分片（前端在本地引擎模式下额外上传）。
                        transcribe_chunk_locally(engine, &chunk_store, &user_id, &task_recording_id, chunk.chunk_index)
                            .await
                    }
                    None => {
                        let bytes = match chunk_store
                            .read(&user_id, &task_recording_id, chunk.chunk_index, &extension)
                            .await
                        {
                            Ok(b) => b,
                            Err(e) => {
                                let _ = repo
                                    .update_chunk_failed(&chunk.id, &user_id, &format!("read failed: {e}"))
                                    .await;
                                continue;
                            }
                        };

                        let repaired = if mime_type.contains("webm") {
                            repair_webm_chunk(bytes, webm_header.as_deref())
                        } else {
                            bytes
                        };

                        let file_name = format!("{:03}.{}", chunk.chunk_index, extension);
                        transcribe_bytes(&client, &config, repaired, &file_name, &mime_type).await
                    }
                };

                // 每片的结果立刻落库，前端轮询立刻可见。
                match outcome {
                    TranscribeOutcome::Success { text, raw } => {
                        transcribed_any = true;
                        let _ = repo
                            .update_chunk_transcribed(&chunk.id, &user_id, &text, Some(&raw))
                            .await;
                    }
                    TranscribeOutcome::Failed { error } => {
                        let _ = repo.update_chunk_failed(&chunk.id, &user_id, &error).await;
                    }
                }
            }

            // 转写阶段结束：把「分片合并原文」落库 —— 成品文本的第一版。
            // 重新拉一次分片：walker 刚改写过它们的状态，内存里的旧列表已过期。
            let final_chunks = match repo.list_chunks(&task_recording_id, &user_id).await {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("meeting recording {task_recording_id}: list chunks failed: {e}");
                    return;
                }
            };
            // 本轮没有重转任何分片、而之前已经整理成功 —— 保留那份整理稿，
            // 不拿合并原文覆盖它。
            let previously_polished = repo
                .get_recording(&task_recording_id, &user_id)
                .await
                .ok()
                .flatten()
                .map(|row| row.polish_status == POLISH_STATUS_DONE)
                .unwrap_or(false);
            if previously_polished && !transcribed_any {
                tracing::info!(
                    recording_id = %task_recording_id,
                    "meeting recording: transcript unchanged, keeping the polished text"
                );
                return;
            }
            let transcript_state = compute_transcript_state(&final_chunks);
            if let Err(e) = repo
                .update_recording_polish(
                    &task_recording_id,
                    &user_id,
                    transcript_state.text.as_deref(),
                    transcript_state.status,
                    transcript_state.error.as_deref(),
                )
                .await
            {
                tracing::warn!("meeting recording {task_recording_id}: write transcript state failed: {e}");
                return;
            }
            tracing::info!(
                recording_id = %task_recording_id,
                status = transcript_state.status,
                text_chars = transcript_state.text.as_deref().map(str::len).unwrap_or(0),
                "meeting recording: transcript stage finished"
            );

            // 整理只在全部片转写成功时跑（原文不完整时整理会丢信息），整段
            // 一次避免跨片切断语句。与引擎无关 —— 整理解决的是
            // 「口语/方言 → 标准书面中文」，远程引擎识别出的方言同样需要整理。
            if transcript_state.status == POLISH_STATUS_TRANSCRIBED && config.polish_enabled {
                polish_recording(
                    &repo,
                    &config,
                    &user_id,
                    &task_recording_id,
                    &polish_deps,
                    &conversation_repo,
                )
                .await;
            }
        });

        Ok(TranscribeRecordingResponse {
            id: recording_id.to_owned(),
        })
    }

    /// 显式触发一次 LLM 整理（前端「重新整理」按钮 / 手动重试用）。
    ///
    /// 与转写后的自动整理走同一条路径：先按当前分片状态重算成品文本
    /// （分片可能在此期间重转过），再调 LLM，结果覆盖写回 `polished_text`。
    pub async fn polish_recording_now(&self, recording_id: &str, user_id: &str) -> Result<(), MeetingRecordingError> {
        let exists = self.repo.get_recording(recording_id, user_id).await?.is_some();
        if !exists {
            return Err(MeetingRecordingError::RecordingNotFound(recording_id.to_owned()));
        }
        let config = RecordingSttConfig::load(&self.client_pref, user_id).await;
        let deps = self.polish_deps();
        let conversation_repo = self.conversation_repo.clone();
        polish_recording(&self.repo, &config, user_id, recording_id, &deps, &conversation_repo).await;
        Ok(())
    }

    /// 协作式取消转写。
    ///
    /// walker 在片与片之间检查标记 —— 正在处理的那片会自然跑完并写库，
    /// 后面的片保持原状。没有任务在跑时是空操作。
    pub async fn cancel_transcription(&self, recording_id: &str, user_id: &str) -> Result<(), MeetingRecordingError> {
        // 校验归属：别人的录音不能被取消。
        let exists = self.repo.get_recording(recording_id, user_id).await?.is_some();
        if !exists {
            return Err(MeetingRecordingError::RecordingNotFound(recording_id.to_owned()));
        }
        self.cancelled.lock().unwrap().insert(recording_id.to_owned());
        Ok(())
    }

    /// 启动时一次性回填：给「已转写完成但成品文本为空」的存量录音补上
    /// 分片合并全文，并把状态按当前契约纠正（见 [`crate::transcript`]）。
    ///
    /// 修复旧版本的两类遗留：整理失败时文本被清空的行（polish_error 里只剩
    /// 一句 503，文本却没了），以及转写完成后从未触发整理的行。幂等 ——
    /// 只动 `polished_text IS NULL` 且有可用转写的行，写一次后不再命中。
    /// 单次最多处理 [`BACKFILL_BATCH_LIMIT`] 行，未处理完的下次启动继续。
    pub async fn backfill_legacy_transcripts(&self) -> Result<usize, MeetingRecordingError> {
        let rows = self.repo.list_rows_missing_text(BACKFILL_BATCH_LIMIT).await?;
        let mut repaired = 0usize;
        for row in rows {
            let chunks = self.repo.list_chunks(&row.id, &row.user_id).await?;
            let state = compute_transcript_state(&chunks);
            // `pending` = 什么都没产出（全 pending / 全空转写）—— 无话可说，
            // 保持原样。其余状态都要落库：要么补上合并原文，要么把失败原因
            // 写清楚（一片转写失败的录音不该停在「看起来没产出」的 pending）。
            if state.status == POLISH_STATUS_PENDING {
                continue;
            }
            match self
                .repo
                .update_recording_polish(
                    &row.id,
                    &row.user_id,
                    state.text.as_deref(),
                    state.status,
                    state.error.as_deref(),
                )
                .await
            {
                Ok(()) => repaired += 1,
                Err(e) => {
                    tracing::warn!(recording_id = %row.id, error = %e, "meeting recording: backfill write failed")
                }
            }
        }
        if repaired > 0 {
            tracing::info!(repaired, "meeting recording: legacy transcript backfill applied");
        }
        Ok(repaired)
    }

    /// workspace 根目录（调试/诊断用）。
    pub fn workspace_root(&self) -> &std::path::Path {
        &self.workspace.root
    }
}

/// 组装本地引擎。
fn build_local_engine(
    installer: &Option<Arc<aionui_local_asr::Installer>>,
    config: &RecordingSttConfig,
) -> Result<SherpaOnnxEngine, MeetingRecordingError> {
    let installer = installer
        .as_ref()
        .ok_or_else(|| MeetingRecordingError::TranscriptionFailed("local asr installer not configured".into()))?;
    let model_id = if config.local_model_id.is_empty() {
        // 空配置时取默认档模型。
        installer
            .catalog()
            .user_models()
            .into_iter()
            .find(|m| m.tier == aionui_local_asr::ModelTier::Default)
            .map(|m| m.model_id.clone())
            .ok_or_else(|| MeetingRecordingError::TranscriptionFailed("no default local model".into()))?
    } else {
        config.local_model_id.clone()
    };
    installer
        .build_engine(&model_id, config.local_threads)
        .map_err(|e| MeetingRecordingError::TranscriptionFailed(e.to_string()))
}

/// 用本地引擎转写一片。
///
/// 本地引擎吃 WAV 分片（前端在本地引擎模式下额外上传，转写成功后清理）；
/// webm 分片不含 Opus 解码能力，不静默降级到远程。
async fn transcribe_chunk_locally(
    engine: &SherpaOnnxEngine,
    chunk_store: &ChunkStore,
    user_id: &str,
    recording_id: &str,
    chunk_index: i64,
) -> TranscribeOutcome {
    let wav = match chunk_store.read(user_id, recording_id, chunk_index, "wav").await {
        Ok(b) => b,
        Err(e) => {
            return TranscribeOutcome::Failed {
                error: format!("local transcription needs a WAV chunk (missing or unreadable: {e})"),
            };
        }
    };

    let audio = aionui_local_asr::AudioInput {
        bytes: wav,
        file_name: format!("{:03}.wav", chunk_index),
    };
    match engine.transcribe(&audio, &TranscribeOptions::default()).await {
        Ok(t) => {
            // 转写成功后清理 WAV —— 原始 webm 才是长期保留的录音。
            let _ = chunk_store.remove_pcm(user_id, recording_id, chunk_index, "wav").await;
            TranscribeOutcome::Success {
                text: t.text,
                raw: t.raw,
            }
        }
        Err(e) => TranscribeOutcome::Failed { error: e.to_string() },
    }
}

/// 整理依赖的打包 —— 未配置时为 `None`，整理直接跳过。
struct PolishDeps {
    provider_repo: Arc<dyn aionui_db::IProviderRepository>,
    encryption_key: [u8; 32],
}

impl MeetingRecordingService {
    fn polish_deps(&self) -> Option<PolishDeps> {
        let repo = self.provider_repo.clone()?;
        let key = self.encryption_key?;
        Some(PolishDeps {
            provider_repo: repo,
            encryption_key: key,
        })
    }
}

/// 整段整理：合并原文 → 依次尝试候选 provider → 写回成品文本。
///
/// 状态流转（见 [`crate::transcript`] 的契约表）：
/// - 调用前要求分片全部转写成功（`transcribed`）；
/// - 进入整理时写 `running`，**保留合并原文**（失败的整理不能毁掉已有文本）；
/// - 成功 → `done` + 整理稿 + error 清空；失败 → `failed` + 保留原文 + 原因。
async fn polish_recording(
    repo: &Arc<dyn IMeetingRecordingRepository>,
    config: &RecordingSttConfig,
    user_id: &str,
    recording_id: &str,
    deps: &Option<PolishDeps>,
    conversation_repo: &Option<Arc<dyn aionui_db::IConversationRepository>>,
) {
    // 以分片的当前状态为准重算：手动整理时分片可能已被重转。
    let chunks = match repo.list_chunks(recording_id, user_id).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("polish {recording_id}: list chunks failed: {e}");
            return;
        }
    };
    let state = compute_transcript_state(&chunks);
    if state.status != POLISH_STATUS_TRANSCRIBED {
        // 转写后又出现了失败片（或没有可用文本）—— 把真相落库，不整理。
        let _ = repo
            .update_recording_polish(
                recording_id,
                user_id,
                state.text.as_deref(),
                state.status,
                state.error.as_deref(),
            )
            .await;
        return;
    }
    let raw_text = state.text.unwrap_or_default();

    let Some(deps) = deps else {
        // 依赖没配：整理做不了，但原文必须就绪 —— 落库后返回（不算失败）。
        let _ = repo
            .update_recording_polish(recording_id, user_id, Some(&raw_text), POLISH_STATUS_TRANSCRIBED, None)
            .await;
        tracing::debug!("polish {recording_id}: skipped (provider deps not configured)");
        return;
    };

    let candidates = polish_candidates(deps, conversation_repo, config, user_id).await;
    if candidates.is_empty() {
        // 没有可用 provider：整理做不了，但原文已就绪 —— 标 failed 并说明原因。
        let _ = repo
            .update_recording_polish(
                recording_id,
                user_id,
                Some(&raw_text),
                POLISH_STATUS_FAILED,
                Some("no enabled provider configured for polishing"),
            )
            .await;
        return;
    }

    // running 阶段保留原文 —— 整理失败不能把已有的文本清掉。
    let _ = repo
        .update_recording_polish(recording_id, user_id, Some(&raw_text), POLISH_STATUS_RUNNING, None)
        .await;

    let client = reqwest::Client::new();
    let mut failures: Vec<String> = Vec::new();
    for candidate in &candidates {
        let request = aionui_local_asr::polish::PolishRequest {
            base_url: candidate.base_url.clone(),
            api_key: candidate.api_key.clone(),
            model: candidate.model.clone(),
            raw_text: raw_text.clone(),
            language: Some(config.language.clone()),
        };
        match aionui_local_asr::polish::polish(&client, &request).await {
            Ok(polished) => {
                let _ = repo
                    .update_recording_polish(recording_id, user_id, Some(&polished), POLISH_STATUS_DONE, None)
                    .await;
                tracing::info!(
                    recording_id,
                    provider_id = %candidate.provider_id,
                    model = %candidate.model,
                    "polish done"
                );
                return;
            }
            Err(e) => failures.push(format!(
                "provider '{}' ({}): {e}",
                candidate.name, candidate.provider_id
            )),
        }
    }

    // 全部候选都失败：保留合并原文，原因聚合（每个候选一行，前端可见）。
    let error = format!("all {} provider(s) failed: {}", failures.len(), failures.join("; "));
    tracing::warn!("polish {recording_id} failed: {error}");
    let _ = repo
        .update_recording_polish(
            recording_id,
            user_id,
            Some(&raw_text),
            POLISH_STATUS_FAILED,
            Some(&error),
        )
        .await;
}

/// 整理用的一个候选 (provider, model)。
struct PolishCandidate {
    provider_id: String,
    name: String,
    base_url: String,
    api_key: String,
    model: String,
}

/// 构建「整理用模型」的候选列表，按优先级排序：
///
/// 1. 显式配置（`polish_provider_id` + `polish_model`）；
/// 2. 用户当前在用的模型 —— 最近一条会话记录的 `provider_id + model`；
/// 3. 其余启用的 provider（按创建时间）。
///
/// 解密失败的 provider 直接跳过（发不了请求，也不该中断整个候选链 ——
/// 旧实现里一个解密失败会放弃后面所有 provider）。
async fn polish_candidates(
    deps: &PolishDeps,
    conversation_repo: &Option<Arc<dyn aionui_db::IConversationRepository>>,
    config: &RecordingSttConfig,
    user_id: &str,
) -> Vec<PolishCandidate> {
    let providers = match deps.provider_repo.list(user_id).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("polish: list providers failed: {e}");
            return Vec::new();
        }
    };
    // (provider, 解密后的 key)，仅保留 enabled 且 base_url 非空的。
    let usable: Vec<(&aionui_db::models::Provider, String)> = providers
        .iter()
        .filter(|p| p.enabled && !p.base_url.trim().is_empty())
        .filter_map(|p| {
            let key = aionui_common::decrypt_string(&p.api_key_encrypted, &deps.encryption_key).ok()?;
            Some((p, key))
        })
        .collect();

    let mut candidates: Vec<PolishCandidate> = Vec::new();
    let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();

    // 1. 显式配置。
    if !config.polish_provider_id.is_empty() {
        let candidate = usable
            .iter()
            .find(|(p, _)| p.id == config.polish_provider_id)
            .and_then(|(p, key)| {
                let model = if config.polish_model.is_empty() {
                    first_provider_model(&p.models)?
                } else {
                    config.polish_model.clone()
                };
                Some(PolishCandidate {
                    provider_id: p.id.clone(),
                    name: p.name.clone(),
                    base_url: p.base_url.clone(),
                    api_key: key.clone(),
                    model,
                })
            });
        push_candidate(&mut candidates, &mut seen, candidate);
    }

    // 2. 用户当前在用的模型（最近一条会话的选择）。
    if let Some(conversations) = conversation_repo {
        let candidate = latest_conversation_model(conversations, user_id).await.and_then(|pwm| {
            usable
                .iter()
                .find(|(p, _)| p.id == pwm.provider_id)
                .and_then(|(p, key)| {
                    let model = match pwm.use_model.as_deref() {
                        Some(m) if !m.is_empty() => m.to_owned(),
                        _ if !pwm.model.is_empty() => pwm.model.clone(),
                        _ => first_provider_model(&p.models)?,
                    };
                    Some(PolishCandidate {
                        provider_id: p.id.clone(),
                        name: p.name.clone(),
                        base_url: p.base_url.clone(),
                        api_key: key.clone(),
                        model,
                    })
                })
        });
        push_candidate(&mut candidates, &mut seen, candidate);
    }

    // 3. 其余启用的 provider，按创建时间升序兜底。
    for (p, key) in &usable {
        let Some(model) = first_provider_model(&p.models) else {
            continue;
        };
        push_candidate(
            &mut candidates,
            &mut seen,
            Some(PolishCandidate {
                provider_id: p.id.clone(),
                name: p.name.clone(),
                base_url: p.base_url.clone(),
                api_key: key.clone(),
                model,
            }),
        );
    }

    candidates
}

/// 追加候选，跳过重复的 (provider, model) 组合。
fn push_candidate(
    candidates: &mut Vec<PolishCandidate>,
    seen: &mut std::collections::HashSet<(String, String)>,
    candidate: Option<PolishCandidate>,
) {
    let Some(candidate) = candidate else { return };
    let key = (candidate.provider_id.clone(), candidate.model.clone());
    if seen.insert(key) {
        candidates.push(candidate);
    }
}

/// 最近一条会话选用的模型 —— 代表「用户当前在用的模型」。
async fn latest_conversation_model(
    repo: &Arc<dyn aionui_db::IConversationRepository>,
    user_id: &str,
) -> Option<ProviderWithModel> {
    let page = repo
        .list_paginated(
            user_id,
            &aionui_db::ConversationFilters {
                limit: 1,
                ..Default::default()
            },
        )
        .await
        .ok()?;
    let row = page.items.first()?;
    let raw = row.model.as_deref()?;
    serde_json::from_str(raw).ok()
}

/// 取 provider `models` JSON 数组里的首个模型 id。
fn first_provider_model(models_json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(models_json).ok()?;
    value.as_array()?.first()?.as_str().map(str::to_owned)
}
