//! LLM 整理：把口语/方言转写文本整理成标准书面中文。
//!
//! 本模块是**能力层的纯函数与一次 HTTP 调用**，不含业务编排 ——
//! 「何时整理、整理失败如何降级」属于领域层（`aionui-meeting-recording` 的 service）。

use serde_json::{Value, json};

use crate::error::LocalAsrError;

/// 整理请求 —— 调用方需要自备 base_url / key / model。
#[derive(Debug, Clone)]
pub struct PolishRequest {
    /// 已含 `/v1` 或完整 endpoint 的地址。
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// 原始转写文本（整段拼接后的）。
    pub raw_text: String,
    /// 语言提示，如 `zh`。
    pub language: Option<String>,
}

impl PolishRequest {
    /// 把可能的完整 endpoint 收敛成 `{base}/chat/completions`。
    pub fn resolve_url(&self) -> String {
        let trimmed = self.base_url.trim().trim_end_matches('/');
        if trimmed.ends_with("/chat/completions") {
            trimmed.to_owned()
        } else if trimmed.ends_with("/v1") {
            format!("{trimmed}/chat/completions")
        } else {
            format!("{trimmed}/v1/chat/completions")
        }
    }

    /// 组装 messages。
    pub fn messages(&self) -> Vec<Value> {
        build_polish_messages(&self.raw_text, self.language.as_deref().unwrap_or("zh"))
    }
}

/// 整理指令。
///
/// 关键约束：**只整理表达，不做摘要、不删减信息** —— 会议记录的价值
/// 恰恰在于完整，摘要会丢掉决策依据。
pub fn polish_system_prompt() -> String {
    "你是一个会议记录整理助手。请把用户提供的口语文本整理成标准书面中文。\n\
     要求：\n\
     1. 修正错别字、同音字误写；\n\
     2. 补齐标点，使句子结构完整；\n\
     3. 把方言口语（如粤语、四川话用字）转写为对应的标准书面中文表达；\n\
     4. 保留全部信息与原意，不得摘要、不得删减内容；\n\
     5. 只输出整理后的文本，不要添加任何解释、标题或前后缀。"
        .to_owned()
}

/// 组装 messages 数组。
pub fn build_polish_messages(raw_text: &str, language: &str) -> Vec<Value> {
    // language 当前只用于未来差异化指令；prompt 固定。
    let _ = language;
    vec![
        json!({ "role": "system", "content": polish_system_prompt() }),
        json!({ "role": "user", "content": raw_text }),
    ]
}

/// 从 OpenAI 兼容响应里取整理后的文本。
pub fn extract_polished_text(body: &Value) -> Option<String> {
    body.get("choices")?
        .as_array()?
        .first()?
        .get("message")?
        .get("content")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// 发起一次整理调用。
pub async fn polish(client: &reqwest::Client, req: &PolishRequest) -> Result<String, LocalAsrError> {
    let body = json!({
        "model": req.model,
        "messages": req.messages(),
        "stream": false,
    });

    let response = client
        .post(req.resolve_url())
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {}", req.api_key))
        .json(&body)
        .send()
        .await
        .map_err(|e| LocalAsrError::Download(format!("polish request failed: {e}")))?;

    let status = response.status();
    if !status.is_success() {
        return Err(LocalAsrError::Download(format!("polish HTTP {status}")));
    }
    let parsed: Value = response
        .json()
        .await
        .map_err(|e| LocalAsrError::Download(format!("polish response was not JSON: {e}")))?;

    extract_polished_text(&parsed)
        .ok_or_else(|| LocalAsrError::InvalidRequest("polish response carried no usable text".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_prompt_forbids_summarizing() {
        let p = polish_system_prompt();
        assert!(p.contains("不得摘要"), "prompt must forbid summarizing");
        assert!(
            p.contains("标准书面中文"),
            "prompt must ask for standard written Chinese"
        );
        assert!(p.contains("方言"), "prompt must mention dialects");
    }

    #[test]
    fn messages_carry_the_raw_transcript_as_the_user_turn() {
        let msgs = build_polish_messages("原始转写文本", "zh");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user");
        assert!(msgs[1]["content"].as_str().unwrap().contains("原始转写文本"));
    }

    #[test]
    fn the_response_is_taken_from_choices_content() {
        let body = json!({ "choices": [{ "message": { "content": "整理后的文本" } }] });
        assert_eq!(extract_polished_text(&body).as_deref(), Some("整理后的文本"));
    }

    #[test]
    fn a_malformed_response_is_an_error() {
        assert!(extract_polished_text(&json!({})).is_none());
        assert!(extract_polished_text(&json!({ "choices": [] })).is_none());
        assert!(extract_polished_text(&json!({ "choices": [{ "message": { "content": "  " } }] })).is_none());
    }

    #[test]
    fn the_url_is_normalized() {
        let base = |v: &str| PolishRequest {
            base_url: v.into(),
            api_key: "k".into(),
            model: "m".into(),
            raw_text: "t".into(),
            language: None,
        };
        assert_eq!(
            base("https://a.test/v1").resolve_url(),
            "https://a.test/v1/chat/completions"
        );
        assert_eq!(
            base("https://a.test").resolve_url(),
            "https://a.test/v1/chat/completions"
        );
        assert_eq!(
            base("https://a.test/v1/chat/completions/").resolve_url(),
            "https://a.test/v1/chat/completions"
        );
    }
}
