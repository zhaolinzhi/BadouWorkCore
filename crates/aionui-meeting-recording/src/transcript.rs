//! 成品文本与整理状态的纯函数。
//!
//! `polished_text` 的语义是**这条录音的成品文本**：
//! - 分片全部转写完成 → 各片 `transcription` 按 `chunk_index` 合并写入；
//! - LLM 整理成功 → 覆盖为整理稿；
//! - 整理失败 → 保留合并原文，失败原因进 `polish_error`。
//!
//! `polish_status` 描述「文本产出到了哪一步」：
//!
//! | 状态 | 含义 | polished_text | polish_error |
//! |---|---|---|---|
//! | pending | 转写未完成，还没有文本产出 | NULL | NULL |
//! | transcribed | 合并原文已写入，尚未整理 | 合并原文 | NULL |
//! | running | LLM 整理进行中 | 合并原文（不清空） | NULL |
//! | done | 整理成功 | 整理稿 | NULL |
//! | failed | 有分片转写失败，或整理失败 | 已成功片的合并原文 | 失败原因 |
//!
//! 本模块只有纯函数与常量 —— 何时写库属于 service 层的编排。

use aionui_db::models::RecordingChunkRow;

/// 还没有任何文本产出（转写未完成）。
pub const POLISH_STATUS_PENDING: &str = "pending";
/// 合并原文已写入，尚未整理（整理未启用或未开始）。
pub const POLISH_STATUS_TRANSCRIBED: &str = "transcribed";
/// LLM 整理进行中。
pub const POLISH_STATUS_RUNNING: &str = "running";
/// 整理成功，`polished_text` 是整理稿。
pub const POLISH_STATUS_DONE: &str = "done";
/// 有分片转写失败或整理失败；原因在 `polish_error`。
pub const POLISH_STATUS_FAILED: &str = "failed";

/// 相邻分片文本之间的分隔符 —— 与前端 `transcriptSummary.ts` 的 `\n\n` 一致。
pub const SEGMENT_SEPARATOR: &str = "\n\n";

/// 单个分片失败原因在 `polish_error` 里的最大长度。
const CHUNK_ERROR_MAX_LEN: usize = 120;

/// `compute_transcript_state` 的产物：转写阶段结束后该录音应有的文本状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptState {
    /// 成品文本的第一版（合并原文）；没有任何可用转写时为 `None`。
    pub text: Option<String>,
    /// 见模块文档的状态表。
    pub status: &'static str,
    /// 仅 `failed` 时有值。
    pub error: Option<String>,
}

/// 按分片状态计算录音的文本产出状态。
///
/// 合并只取 `status == "transcribed"` 且文本非空的分片，按 `chunk_index`
/// 升序拼接。存在失败分片时整体标 `failed`（原文不完整，不该再整理），
/// 但已成功分片的文本仍然保留 —— 失败不丢内容。
pub fn compute_transcript_state(chunks: &[RecordingChunkRow]) -> TranscriptState {
    // 排序后再聚合：list_chunks 已按 chunk_index 排序，但这里不依赖调用方。
    let mut ordered: Vec<&RecordingChunkRow> = chunks.iter().collect();
    ordered.sort_by_key(|c| c.chunk_index);

    let mut segments: Vec<&str> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for chunk in &ordered {
        match chunk.status.as_str() {
            "transcribed" => {
                if let Some(text) = chunk.transcription.as_deref()
                    && !text.trim().is_empty()
                {
                    segments.push(text);
                }
            }
            "failed" => {
                let reason = chunk.error.as_deref().unwrap_or("unknown error");
                failures.push(format!(
                    "chunk {}: {}",
                    chunk.chunk_index,
                    clip(reason, CHUNK_ERROR_MAX_LEN)
                ));
            }
            _ => {} // pending —— 转写还在进行中，不算产出也不算失败
        }
    }

    if !failures.is_empty() {
        return TranscriptState {
            text: (!segments.is_empty()).then(|| segments.join(SEGMENT_SEPARATOR)),
            status: POLISH_STATUS_FAILED,
            error: Some(failures.join("; ")),
        };
    }

    if segments.is_empty() {
        // 全部片还在 pending，或转写出了空文本 —— 都没有可用的产出。
        return TranscriptState {
            text: None,
            status: POLISH_STATUS_PENDING,
            error: None,
        };
    }

    TranscriptState {
        text: Some(segments.join(SEGMENT_SEPARATOR)),
        status: POLISH_STATUS_TRANSCRIBED,
        error: None,
    }
}

/// 截断到 `max` 个 char，并在截断处补省略号。
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(index: i64, status: &str, transcription: Option<&str>, error: Option<&str>) -> RecordingChunkRow {
        RecordingChunkRow {
            id: format!("rc_{index}"),
            recording_id: "mr_x".into(),
            chunk_index: index,
            file_path: format!("chunks/{index:03}.webm"),
            duration_ms: 0,
            transcription: transcription.map(str::to_owned),
            raw: None,
            status: status.to_owned(),
            error: error.map(str::to_owned),
            user_id: "user_alice".into(),
            created_at: 1,
            updated_at: 2,
        }
    }

    #[test]
    fn merges_transcribed_chunks_in_index_order() {
        // 乱序传入，验证按 chunk_index 而不是数组顺序拼接。
        let state = compute_transcript_state(&[
            chunk(2, "transcribed", Some("第二段"), None),
            chunk(0, "transcribed", Some("第一段"), None),
            chunk(1, "transcribed", Some(""), None),
        ]);
        assert_eq!(state.status, POLISH_STATUS_TRANSCRIBED);
        assert_eq!(state.text.as_deref(), Some("第一段\n\n第二段"));
        assert_eq!(state.error, None);
    }

    #[test]
    fn no_transcribed_chunk_stays_pending() {
        let state = compute_transcript_state(&[chunk(0, "pending", None, None)]);
        assert_eq!(state.status, POLISH_STATUS_PENDING);
        assert_eq!(state.text, None);
        assert_eq!(state.error, None);
    }

    #[test]
    fn empty_slice_is_pending() {
        let state = compute_transcript_state(&[]);
        assert_eq!(state.status, POLISH_STATUS_PENDING);
        assert_eq!(state.text, None);
    }

    #[test]
    fn transcription_that_is_only_whitespace_produces_no_text() {
        // 旧数据里存在「转写成功但文本为空」的行 —— 不能当成可用产出。
        let state = compute_transcript_state(&[chunk(0, "transcribed", Some("   "), None)]);
        assert_eq!(state.status, POLISH_STATUS_PENDING);
        assert_eq!(state.text, None);
    }

    #[test]
    fn a_failed_chunk_marks_failed_but_keeps_successful_text() {
        let state = compute_transcript_state(&[
            chunk(0, "transcribed", Some("已有的内容"), None),
            chunk(1, "failed", None, Some("HTTP 502")),
        ]);
        assert_eq!(state.status, POLISH_STATUS_FAILED);
        assert_eq!(state.text.as_deref(), Some("已有的内容"));
        assert_eq!(state.error.as_deref(), Some("chunk 1: HTTP 502"));
    }

    #[test]
    fn failure_without_text_has_no_text() {
        let state = compute_transcript_state(&[chunk(0, "failed", None, Some("read failed"))]);
        assert_eq!(state.status, POLISH_STATUS_FAILED);
        assert_eq!(state.text, None);
        assert_eq!(state.error.as_deref(), Some("chunk 0: read failed"));
    }

    #[test]
    fn missing_error_message_falls_back_to_unknown() {
        let state = compute_transcript_state(&[chunk(3, "failed", None, None)]);
        assert_eq!(state.error.as_deref(), Some("chunk 3: unknown error"));
    }

    #[test]
    fn long_failure_reasons_are_clipped() {
        let long = "x".repeat(500);
        let state = compute_transcript_state(&[chunk(0, "failed", None, Some(&long))]);
        let error = state.error.expect("failed state carries an error");
        // 前缀 "chunk 0: " 之外，原因本身被截到上限并补省略号。
        let prefix = "chunk 0: ";
        assert!(error.starts_with(prefix), "got {error}");
        assert!(error.ends_with('…'), "got {error}");
        assert!(
            error.chars().count() <= prefix.len() + CHUNK_ERROR_MAX_LEN + 1,
            "got {error}"
        );
    }
}
