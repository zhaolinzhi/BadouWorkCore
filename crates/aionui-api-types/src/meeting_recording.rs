use aionui_common::TimestampMs;
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Meeting recording — request / response DTOs
// ---------------------------------------------------------------------------

/// Body of `POST /api/meeting-recordings` — creates the recording row before
/// any audio slice is uploaded.
#[derive(Debug, Deserialize)]
pub struct CreateRecordingRequest {
    pub name: String,
    /// e.g. `audio/webm;codecs=opus`.
    pub mime_type: String,
    /// Total duration in milliseconds.
    pub duration_ms: i64,
}

/// Response of `POST /api/meeting-recordings` — the id the client uses for
/// every subsequent slice upload.
#[derive(Debug, Clone, Serialize)]
pub struct CreateRecordingResponse {
    pub id: String,
}

/// One audio slice of a recording.
#[derive(Debug, Clone, Serialize)]
pub struct RecordingChunkResponse {
    /// Zero-based slice index within the recording.
    pub index: i64,
    pub duration_ms: i64,
    /// `pending` | `transcribed` | `failed`.
    pub status: String,
    /// Transcribed text; `None` until the slice is transcribed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcription: Option<String>,
    /// Failure reason; populated only when `status` is `failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A recording with all of its slices.
#[derive(Debug, Clone, Serialize)]
pub struct MeetingRecordingResponse {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub duration_ms: i64,
    pub chunks: Vec<RecordingChunkResponse>,
    pub created_at: TimestampMs,
    pub updated_at: TimestampMs,
    /// LLM 整理后的标准书面中文；`None` 表示尚未整理。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub polished_text: Option<String>,
    /// `pending` | `running` | `done` | `failed`。
    pub polish_status: String,
}

/// Response of `POST /api/meeting-recordings/{id}/transcribe` — the walk runs
/// in the background, so this only acknowledges the request.
#[derive(Debug, Clone, Serialize)]
pub struct TranscribeRecordingResponse {
    pub id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_response_serializes_with_optional_fields_omitted() {
        let chunk = RecordingChunkResponse {
            index: 0,
            duration_ms: 50_000,
            status: "pending".into(),
            transcription: None,
            error: None,
        };
        let json = serde_json::to_value(&chunk).expect("serialize");
        assert_eq!(json["index"], 0);
        assert_eq!(json["status"], "pending");
        assert!(json.get("transcription").is_none());
        assert!(json.get("error").is_none());
    }

    #[test]
    fn recording_response_carries_its_chunks() {
        let rec = MeetingRecordingResponse {
            id: "mr_1".into(),
            name: "周会".into(),
            mime_type: "audio/webm".into(),
            duration_ms: 1000,
            chunks: vec![RecordingChunkResponse {
                index: 0,
                duration_ms: 1000,
                status: "transcribed".into(),
                transcription: Some("你好".into()),
                error: None,
            }],
            created_at: 100,
            updated_at: 200,
            polished_text: Some("你好。".into()),
            polish_status: "done".into(),
        };
        let json = serde_json::to_value(&rec).expect("serialize");
        assert_eq!(json["chunks"][0]["transcription"], "你好");
        assert_eq!(json["polished_text"], "你好。");
        assert_eq!(json["polish_status"], "done");
        assert_eq!(json["chunks"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn create_request_deserializes_from_snake_case() {
        let req: CreateRecordingRequest =
            serde_json::from_str(r#"{"name":"n","mime_type":"audio/webm","duration_ms":5}"#).expect("deserialize");
        assert_eq!(req.mime_type, "audio/webm");
        assert_eq!(req.duration_ms, 5);
    }
}
