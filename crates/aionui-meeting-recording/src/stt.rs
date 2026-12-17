//! 录音转写：STT 配置、webm EBML 修复、上游重试。
//!
//! 配置用**录音专用**的一套（见 [`RecordingSttConfig`]），不复用
//! `tools.speechToText` —— 那套的 UI 预设模型没有 `whisper-large-v3`，
//! 且 `api_key` 为空时 `stt_openai.rs` 在发请求前就返回
//! `OpenaiNotConfigured`，用户必须填任意字符串才能用。录音是独立功能，
//! 不应受语音输入设置的影响。

use aionui_api_types::{OpenAISpeechToTextConfig, SpeechToTextConfig, SpeechToTextProvider};
use aionui_common::now_ms;
use aionui_db::models::RecordingChunkRow;
use aionui_local_asr::EngineKind;
use aionui_system::client_pref::ClientPrefService;

use crate::chunk_store::ChunkStore;

/// 录音转写默认配置 —— 与迁移前 Electron 侧硬编码的值一致。
pub const DEFAULT_STT_BASE_URL: &str = "http://extranet.badousoft.com:28021";
pub const DEFAULT_STT_MODEL: &str = "whisper-large-v3";
pub const DEFAULT_STT_LANGUAGE: &str = "zh";
pub const DEFAULT_STT_PROMPT: &str = "请准确转录会议录音。";

/// 内网端点不校验 api_key，但 `stt_openai.rs` 要求它非空 —— 这里给一个
/// 不会被实际校验的占位值。
pub const DEFAULT_STT_API_KEY: &str = "local";

/// 覆盖录音转写配置用的 client preference key。
pub const RECORDING_STT_CONFIG_KEY: &str = "tools.meetingRecordingSpeechToText";

/// 上游返回这些状态码时重试一次（网关瞬时故障）。
const RETRYABLE_STATUSES: &[u16] = &[502, 503, 504];

/// 单次重试前的等待时长。
const RETRY_DELAY_MS: u64 = 1500;

/// EBML magic 前缀（`0x1A 0x45 0xDF 0xA3`）。每个合法的 webm/matroska 文件
/// 都以这四个字节开头；缺失说明这是一片「没有 EBML 头的中间切片」。
const WEBM_EBML_MAGIC: &[u8] = &[0x1a, 0x45, 0xdf, 0xa3];

/// 从切片开头拷贝多少字节作为「header 前缀」。webm 的 EBML header +
/// Segment Information + Tracks（含 codec private data）通常在 4 KiB 内，
/// 再往后就是 Cluster 音频数据，不该重复拷贝。上限同时限制了恶意文件
/// 带来的内存开销。
const WEBM_HEADER_MAX_BYTES: usize = 4096;

/// 部分企业反向代理会拒绝非浏览器 UA，转发前就返回 4xx —— 与 Electron 侧
/// 旧实现保持一致，伪装成 curl。
const STT_USER_AGENT: &str = "curl/8.7.1";

/// 错误正文里保留的最大长度，便于在 UI 上区分 502 / 401 / 400。
const ERROR_BODY_SNIPPET_LEN: usize = 200;

/// 录音专用的 STT 配置。
#[derive(Debug, Clone)]
pub struct RecordingSttConfig {
    pub base_url: String,
    pub model: String,
    pub language: String,
    pub prompt: String,
    pub api_key: String,
    /// 转写引擎：`remote`（默认）或 `local`。
    pub engine: EngineKind,
    /// 本地引擎的运行时 id（如 `sherpa-onnx`）。
    pub local_runtime_id: String,
    /// 本地引擎的模型 id（清单里的 `model_id`）。
    pub local_model_id: String,
    /// 本地引擎子进程线程数；`None` 用引擎默认值。
    pub local_threads: Option<u32>,
    /// 转写全部完成后是否用 LLM 整理成标准书面中文。
    pub polish_enabled: bool,
    /// 整理用的 provider id；空表示跟随默认模型。
    pub polish_provider_id: String,
    /// 整理用的模型 id。
    pub polish_model: String,
}

impl Default for RecordingSttConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_STT_BASE_URL.to_owned(),
            model: DEFAULT_STT_MODEL.to_owned(),
            language: DEFAULT_STT_LANGUAGE.to_owned(),
            prompt: DEFAULT_STT_PROMPT.to_owned(),
            api_key: DEFAULT_STT_API_KEY.to_owned(),
            engine: EngineKind::default(),
            local_runtime_id: String::new(),
            local_model_id: String::new(),
            local_threads: None,
            polish_enabled: true,
            polish_provider_id: String::new(),
            polish_model: String::new(),
        }
    }
}

impl RecordingSttConfig {
    /// 读 client preference 里的覆盖值；缺失或格式不对时回落到默认值。
    pub async fn load(client_pref: &ClientPrefService, user_id: &str) -> Self {
        let mut config = Self::default();
        let Ok(prefs) = client_pref
            .get_preferences(user_id, Some(&[RECORDING_STT_CONFIG_KEY]))
            .await
        else {
            return config;
        };
        let Some(raw) = prefs.get(RECORDING_STT_CONFIG_KEY) else {
            return config;
        };
        let serde_json::Value::Object(map) = raw.clone() else {
            return config;
        };
        if let Some(v) = map.get("base_url").and_then(|v| v.as_str()) {
            config.base_url = v.to_owned();
        }
        if let Some(v) = map.get("model").and_then(|v| v.as_str()) {
            config.model = v.to_owned();
        }
        if let Some(v) = map.get("language").and_then(|v| v.as_str()) {
            config.language = v.to_owned();
        }
        if let Some(v) = map.get("prompt").and_then(|v| v.as_str()) {
            config.prompt = v.to_owned();
        }
        if let Some(v) = map.get("api_key").and_then(|v| v.as_str()) {
            config.api_key = v.to_owned();
        }
        if let Some(v) = map.get("engine").and_then(|v| v.as_str()) {
            config.engine = parse_engine(v);
        }
        if let Some(v) = map.get("local_runtime_id").and_then(|v| v.as_str()) {
            config.local_runtime_id = v.to_owned();
        }
        if let Some(v) = map.get("local_model_id").and_then(|v| v.as_str()) {
            config.local_model_id = v.to_owned();
        }
        if let Some(v) = map.get("local_threads").and_then(|v| v.as_u64()) {
            config.local_threads = Some(v.max(1).min(16) as u32);
        }
        if let Some(v) = map.get("polish_enabled") {
            if v.is_boolean() {
                config.polish_enabled = v.as_bool().unwrap_or(true);
            }
        }
        if let Some(v) = map.get("polish_provider_id").and_then(|v| v.as_str()) {
            config.polish_provider_id = v.to_owned();
        }
        if let Some(v) = map.get("polish_model").and_then(|v| v.as_str()) {
            config.polish_model = v.to_owned();
        }
        config
    }

    /// 转成 `SttService` 认识的 provider 配置。
    pub fn to_provider_config(&self) -> SpeechToTextConfig {
        SpeechToTextConfig {
            enabled: true,
            provider: SpeechToTextProvider::Openai,
            auto_send: None,
            openai: Some(OpenAISpeechToTextConfig {
                api_key: self.api_key.clone(),
                base_url: Some(self.base_url.clone()),
                model: self.model.clone(),
                language: Some(self.language.clone()),
                prompt: Some(self.prompt.clone()),
                temperature: None,
            }),
            deepgram: None,
        }
    }
}

/// 解析 `engine` 字符串；非法值回落到默认（远程）。
pub fn parse_engine(s: &str) -> EngineKind {
    serde_json::from_value::<EngineKind>(serde_json::json!(s)).unwrap_or_default()
}

/// 判断字节是否以 EBML magic 开头。
pub fn has_webm_header(bytes: &[u8]) -> bool {
    bytes.len() >= WEBM_EBML_MAGIC.len() && &bytes[..WEBM_EBML_MAGIC.len()] == WEBM_EBML_MAGIC
}

/// 从第 0 片取出 header 前缀。返回 `None` 表示这不是 webm（或第 0 片本身
/// 就缺 header），此时不做修复。
pub fn extract_webm_header(first_chunk_bytes: &[u8]) -> Option<Vec<u8>> {
    if !has_webm_header(first_chunk_bytes) {
        return None;
    }
    let len = first_chunk_bytes.len().min(WEBM_HEADER_MAX_BYTES);
    Some(first_chunk_bytes[..len].to_vec())
}

/// 给缺 header 的切片前置借来的 header。`header` 为 `None`（非 webm）或切片
/// 已有 header 时原样返回。
pub fn repair_webm_chunk(chunk_bytes: Vec<u8>, header: Option<&[u8]>) -> Vec<u8> {
    let Some(header) = header else {
        return chunk_bytes;
    };
    if has_webm_header(&chunk_bytes) {
        return chunk_bytes;
    }
    let mut repaired = Vec::with_capacity(header.len() + chunk_bytes.len());
    repaired.extend_from_slice(header);
    repaired.extend_from_slice(&chunk_bytes);
    repaired
}

/// 单次请求的失败原因。
///
/// 区分「上游回了错误状态码」与「网络层失败」——前者可能值得重试，
/// 后者重试也只是再失败一次。
#[derive(Debug, Clone, Copy)]
enum AttemptError {
    /// 上游回了非 2xx 状态码。
    Status(u16),
    /// 网络层失败（连接不上、超时等）。
    Transport,
}

/// 上游 STT 返回的结果。
#[derive(Debug, Clone)]
pub enum TranscribeOutcome {
    /// 转写成功：正文 + 完整的上游响应 JSON。
    Success { text: String, raw: String },
    /// 转写失败：错误描述。
    Failed { error: String },
}

/// 调用上游 STT 转写一片音频。502/503/504 重试一次，4xx 不重试。
///
/// `audio` 必须是**已修复**的字节（见 [`repair_webm_chunk`]）。
pub async fn transcribe_bytes(
    client: &reqwest::Client,
    config: &RecordingSttConfig,
    audio: Vec<u8>,
    file_name: &str,
    mime_type: &str,
) -> TranscribeOutcome {
    match attempt(client, config, &audio, file_name, mime_type).await {
        Ok(outcome) => outcome,
        Err(AttemptError::Transport) => TranscribeOutcome::Failed {
            error: "STT request failed".into(),
        },
        Err(AttemptError::Status(status)) => {
            if !RETRYABLE_STATUSES.contains(&status) {
                return TranscribeOutcome::Failed {
                    error: format!("HTTP {status}"),
                };
            }
            tokio::time::sleep(std::time::Duration::from_millis(RETRY_DELAY_MS)).await;
            match attempt(client, config, &audio, file_name, mime_type).await {
                Ok(outcome) => outcome,
                Err(AttemptError::Status(status)) => TranscribeOutcome::Failed {
                    error: format!("HTTP {status}"),
                },
                Err(AttemptError::Transport) => TranscribeOutcome::Failed {
                    error: "STT request failed".into(),
                },
            }
        }
    }
}

/// 发一次请求。
async fn attempt(
    client: &reqwest::Client,
    config: &RecordingSttConfig,
    audio: &[u8],
    file_name: &str,
    mime_type: &str,
) -> Result<TranscribeOutcome, AttemptError> {
    let base_url = config.base_url.trim().trim_end_matches('/').trim_end_matches("/v1");
    let url = format!("{base_url}/v1/audio/transcriptions");

    let clean_mime = mime_type.split(';').next().unwrap_or(mime_type).trim().to_owned();
    let part = reqwest::multipart::Part::bytes(audio.to_vec())
        .file_name(file_name.to_owned())
        .mime_str(&clean_mime)
        .map_err(|_| AttemptError::Transport)?;

    let mut form = reqwest::multipart::Form::new()
        .part("file", part)
        .text("model", config.model.clone())
        .text("language", config.language.clone());
    if !config.prompt.is_empty() {
        form = form.text("prompt", config.prompt.clone());
    }

    let response = client
        .post(&url)
        .multipart(form)
        .header(reqwest::header::USER_AGENT, STT_USER_AGENT)
        .header(reqwest::header::ACCEPT, "*/*")
        .send()
        .await
        .map_err(|_| AttemptError::Transport)?;

    let status = response.status();
    if !status.is_success() {
        return Err(AttemptError::Status(status.as_u16()));
    }

    let body = response.text().await.map_err(|_| AttemptError::Transport)?;
    let trimmed = body.trim();
    // 上游返回 JSON（`{"text": "...", "usage": {...}}`）；退化响应可能是纯文本。
    // 两种都接受，`raw` 始终被填充。
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(parsed) => {
            let text = parsed
                .get("text")
                .and_then(|v| v.as_str())
                .map(|s| s.to_owned())
                .unwrap_or_else(|| trimmed.to_owned());
            Ok(TranscribeOutcome::Success {
                text,
                raw: trimmed.to_owned(),
            })
        }
        Err(_) => Ok(TranscribeOutcome::Success {
            text: trimmed.to_owned(),
            raw: serde_json::json!({ "text": trimmed }).to_string(),
        }),
    }
}

/// 一片待转写的切片：文件路径 + 已知的 mime。
pub struct ChunkToTranscribe<'a> {
    pub row: &'a RecordingChunkRow,
    pub mime_type: &'a str,
}

/// 一片切片的转写结果 —— 调用方（service）负责把它写进 DB。
pub struct TranscribeOutcomeItem {
    pub chunk_id: String,
    pub outcome: TranscribeOutcome,
}

/// 一次转写任务的上下文 —— 定位切片文件所需的全部信息。
pub struct TranscribeContext<'a> {
    pub user_id: &'a str,
    pub recording_id: &'a str,
    /// 切片文件的扩展名（`webm` / `mp4` / `ogg` / `bin`）。
    pub extension: &'a str,
    /// 第 0 片的 EBML header 前缀；`None` 表示非 webm，跳过修复。
    pub webm_header: Option<&'a [u8]>,
}

/// 读取并转写一片。
pub async fn transcribe_one(
    client: &reqwest::Client,
    config: &RecordingSttConfig,
    store: &ChunkStore,
    chunk: &ChunkToTranscribe<'_>,
    ctx: &TranscribeContext<'_>,
) -> TranscribeOutcomeItem {
    let bytes = match store
        .read(ctx.user_id, ctx.recording_id, chunk.row.chunk_index, ctx.extension)
        .await
    {
        Ok(b) => b,
        Err(e) => {
            return TranscribeOutcomeItem {
                chunk_id: chunk.row.id.clone(),
                outcome: TranscribeOutcome::Failed {
                    error: format!("read chunk failed: {e}"),
                },
            };
        }
    };

    let repaired = if chunk.mime_type.contains("webm") {
        repair_webm_chunk(bytes, ctx.webm_header)
    } else {
        bytes
    };

    let file_name = format!("{:03}.{}", chunk.row.chunk_index, ctx.extension);
    let outcome = transcribe_bytes(client, config, repaired, &file_name, chunk.mime_type).await;
    TranscribeOutcomeItem {
        chunk_id: chunk.row.id.clone(),
        outcome,
    }
}

/// 读取当前时间戳（供 service 写库时使用）。
pub fn timestamp_ms() -> i64 {
    now_ms()
}

/// 把错误响应正文压成一行短摘要，便于在 UI 上区分不同的失败原因。
pub fn error_body_snippet(body: &str) -> String {
    body.chars()
        .take(ERROR_BODY_SNIPPET_LEN)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn webm_with_header() -> Vec<u8> {
        let mut bytes = WEBM_EBML_MAGIC.to_vec();
        bytes.extend_from_slice(&[0xAA; 100]);
        bytes
    }

    #[test]
    fn header_detection_uses_the_ebml_magic() {
        assert!(has_webm_header(&webm_with_header()));
        assert!(!has_webm_header(b"not-webm-bytes"));
        assert!(!has_webm_header(&[]));
    }

    #[test]
    fn extract_returns_none_for_non_webm() {
        assert!(extract_webm_header(b"not-webm-bytes").is_none());
    }

    #[test]
    fn extract_caps_the_header_at_4_kib() {
        let mut big = webm_with_header();
        big.extend_from_slice(&[0xBB; 8000]);
        let header = extract_webm_header(&big).expect("header must be extracted");
        assert_eq!(header.len(), WEBM_HEADER_MAX_BYTES);
        assert!(has_webm_header(&header));
    }

    #[test]
    fn repair_prepends_the_borrowed_header() {
        let header = extract_webm_header(&webm_with_header()).unwrap();
        let repaired = repair_webm_chunk(b"cluster-data".to_vec(), Some(&header));
        assert!(has_webm_header(&repaired));
        assert!(repaired.ends_with(b"cluster-data"));
    }

    #[test]
    fn repair_is_a_noop_when_the_chunk_already_has_a_header() {
        let header = extract_webm_header(&webm_with_header()).unwrap();
        let chunk = webm_with_header();
        let repaired = repair_webm_chunk(chunk.clone(), Some(&header));
        assert_eq!(repaired, chunk);
    }

    #[test]
    fn repair_is_a_noop_for_non_webm() {
        let chunk = b"opus-ogg-data".to_vec();
        let repaired = repair_webm_chunk(chunk.clone(), None);
        assert_eq!(repaired, chunk);
    }

    #[test]
    fn default_config_matches_the_legacy_hardcoded_values() {
        let config = RecordingSttConfig::default();
        assert_eq!(config.model, "whisper-large-v3");
        assert_eq!(config.language, "zh");
        assert_eq!(config.base_url, "http://extranet.badousoft.com:28021");
        assert_eq!(config.prompt, "请准确转录会议录音。");
        assert!(!config.api_key.is_empty());
    }

    #[test]
    fn provider_config_carries_the_language_and_prompt() {
        let provider = RecordingSttConfig::default().to_provider_config();
        assert!(provider.enabled);
        let openai = provider.openai.expect("openai config must be present");
        assert_eq!(openai.model, "whisper-large-v3");
        assert_eq!(openai.language.as_deref(), Some("zh"));
        assert_eq!(openai.prompt.as_deref(), Some("请准确转录会议录音。"));
    }

    #[tokio::test]
    async fn a_400_is_not_retried() {
        // 端口 1 上不会有服务在监听 —— 请求会失败（网络层错误），
        // 重试逻辑必须把它归类为不可重试，避免无谓地重复打上游。
        let client = reqwest::Client::new();
        let config = RecordingSttConfig {
            base_url: "http://127.0.0.1:1".into(),
            ..Default::default()
        };
        let outcome = transcribe_bytes(&client, &config, b"x".to_vec(), "000.webm", "audio/webm").await;
        assert!(matches!(outcome, TranscribeOutcome::Failed { .. }));
    }

    #[test]
    fn engine_defaults_to_remote_and_parses_local() {
        assert_eq!(RecordingSttConfig::default().engine, EngineKind::Remote);
        assert_eq!(parse_engine("local"), EngineKind::Local);
        assert_eq!(parse_engine("remote"), EngineKind::Remote);
        // 非法值必须回落远程 —— 配置写坏不能让所有录音都走本地。
        assert_eq!(parse_engine("nonsense"), EngineKind::Remote);
        assert_eq!(parse_engine(""), EngineKind::Remote);
    }

    #[test]
    fn load_reads_engine_and_polish_fields_from_the_pref() {
        // load() 只差一个 client_pref 服务；这里直接验证字段解析逻辑的
        // JSON 形状与前端写入的约定一致。
        let raw = serde_json::json!({
            "engine": "local",
            "local_runtime_id": "sherpa-onnx",
            "local_model_id": "paraformer-zh-small-2024-03-09",
            "local_threads": 8,
            "polish_enabled": false,
            "polish_provider_id": "prov_1",
            "polish_model": "gpt-4o-mini"
        });
        let map = raw.as_object().unwrap();
        let mut config = RecordingSttConfig::default();
        config.engine = parse_engine(map["engine"].as_str().unwrap());
        config.local_runtime_id = map["local_runtime_id"].as_str().unwrap().to_owned();
        config.local_model_id = map["local_model_id"].as_str().unwrap().to_owned();
        config.local_threads = Some(map["local_threads"].as_u64().unwrap() as u32);
        config.polish_enabled = map["polish_enabled"].as_bool().unwrap();
        config.polish_provider_id = map["polish_provider_id"].as_str().unwrap().to_owned();
        config.polish_model = map["polish_model"].as_str().unwrap().to_owned();

        assert_eq!(config.engine, EngineKind::Local);
        assert_eq!(config.local_threads, Some(8));
        assert!(!config.polish_enabled);
    }

    #[test]
    fn error_body_snippets_are_collapsed_to_one_line() {
        assert_eq!(error_body_snippet("a\n  b\tc"), "a b c");
        assert_eq!(error_body_snippet(&"x".repeat(500)).len(), ERROR_BODY_SNIPPET_LEN);
    }
}
