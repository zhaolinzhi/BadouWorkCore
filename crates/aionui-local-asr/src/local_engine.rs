//! 本地转写引擎：以子进程调用 `sherpa-onnx-offline`。
//!
//! 不链接原生推理库 —— 运行时崩溃不影响主进程，主程序体积零增长。
//!
//! ⚠️ 参数名与输出格式来自**实测**（见设计文档「探针结论」），不是正式契约，
//!   版本间可能变化 —— 格式变化时同步更新本文件与测试 fixture。
//!
//! 实测要点：
//! - 结果是 **stdout 最后一行 JSON**（`{"text": "...", "lang": ..., …}`），
//!   stderr 是诊断噪音（配置 dump、RTF 等）。
//! - 标点不是本命令的选项，而是独立二进制
//!   `sherpa-onnx-offline-punctuation --ct-transformer=<model> "<文本>"`，
//!   它的输入是文本参数、输出是纯文本。

use std::path::PathBuf;
use std::process::Stdio;

use crate::catalog::AsrEngine;
use crate::engine::{AudioInput, TranscribeOptions, Transcriber, Transcript, TranscriptSegment};
use crate::error::LocalAsrError;

/// 引擎在磁盘上的布局。
///
/// `model_file` / `tokens_file` 是**相对 `model_dir`** 的路径；
/// `punct_model` 是**绝对路径** —— 标点模型是独立的模型目录
/// （`models/<punct-model-id>/`），与 ASR 模型不在同一层。
#[derive(Debug, Clone)]
pub struct SherpaModelLayout {
    /// 模型权重文件名。
    pub model_file: String,
    /// token 表文件名。
    pub tokens_file: String,
    /// 标点模型（绝对路径）。`None` 表示该模型自带标点，不需要标点模型。
    pub punct_model: Option<PathBuf>,
    /// 引擎种类 —— 决定命令行参数。
    pub engine: AsrEngine,
    /// SenseVoice 的语言参数（`auto`/`zh`/`en`/`ja`/`ko`/`yue`）。
    pub language_arg: Option<String>,
}

/// `sherpa-onnx-offline` 引擎。
pub struct SherpaOnnxEngine {
    /// 转写子进程入口。
    entry: PathBuf,
    /// 标点子进程入口。
    punct_entry: Option<PathBuf>,
    /// 模型所在目录。
    model_dir: PathBuf,
    /// 模型文件布局。
    layout: SherpaModelLayout,
}

impl SherpaOnnxEngine {
    /// 构造引擎。
    pub fn new(entry: PathBuf, punct_entry: Option<PathBuf>, model_dir: PathBuf, layout: SherpaModelLayout) -> Self {
        Self {
            entry,
            punct_entry,
            model_dir,
            layout,
        }
    }

    /// 组装转写命令行参数。
    ///
    /// 参数名来自实测：
    /// - paraformer：`--tokens=` `--paraformer=`
    /// - sense_voice：`--tokens=` `--sense-voice-model=` `--sense-voice-language=`
    /// - transducer：`--tokens=` `--encoder=` `--decoder=` `--joiner=`
    fn build_args(&self, audio: &std::path::Path, opts: &TranscribeOptions) -> Vec<String> {
        let tokens = self.model_dir.join(&self.layout.tokens_file);
        let model = self.model_dir.join(&self.layout.model_file);
        let mut args = vec![
            format!("--tokens={}", tokens.display()),
            format!("--num-threads={}", opts.threads.unwrap_or(4)),
        ];

        match self.layout.engine {
            AsrEngine::Paraformer => {
                args.push(format!("--paraformer={}", model.display()));
            }
            AsrEngine::SenseVoice => {
                args.push(format!("--sense-voice-model={}", model.display()));
                let language = self
                    .layout
                    .language_arg
                    .clone()
                    .or_else(|| opts.language.clone())
                    .unwrap_or_else(|| "auto".to_owned());
                args.push(format!("--sense-voice-language={language}"));
                args.push("--sense-voice-use-itn=false".to_owned());
            }
            AsrEngine::Transducer => {
                // transducer 的三个权重文件同名不同扩展 —— 这里按约定从
                // model_file 派生（`encoder.onnx` → `encoder`/`decoder`/`joiner`）。
                let stem = self
                    .layout
                    .model_file
                    .rsplit_once('.')
                    .map(|(stem, _)| stem.to_owned())
                    .unwrap_or_else(|| self.layout.model_file.clone());
                args.push(format!(
                    "--encoder={}",
                    self.model_dir.join(format!("{stem}.onnx")).display()
                ));
                args.push(format!(
                    "--decoder={}",
                    self.model_dir.join(format!("{stem}_decoder.onnx")).display()
                ));
                args.push(format!(
                    "--joiner={}",
                    self.model_dir.join(format!("{stem}_joiner.onnx")).display()
                ));
            }
        }

        // 热词：实测参数是 `--hotwords-file`，内容为一行一个词。
        if !opts.hotwords.is_empty() {
            let path = self.model_dir.join("hotwords.txt");
            if std::fs::write(&path, opts.hotwords.join("\n")).is_ok() {
                args.push(format!("--hotwords-file={}", path.display()));
            }
        }

        args.push(audio.display().to_string());
        args
    }

    /// 解析子进程 stdout 为 [`Transcript`]。
    ///
    /// 实测：stdout 的**最后一行是 JSON**，取其中的 `text` 字段。
    /// 解析失败时回落到「最后一行非空纯文本」。
    fn parse_stdout(&self, stdout: &str) -> Transcript {
        let last = stdout
            .lines()
            .rfind(|line| !line.trim().is_empty())
            .unwrap_or("")
            .trim();

        let (text, language) = match serde_json::from_str::<serde_json::Value>(last) {
            Ok(value) => {
                let text = value.get("text").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                let language = value
                    .get("lang")
                    .and_then(|v| v.as_str())
                    .map(|l| l.trim_matches(|c| c == '<' || c == '|' || c == '>').to_owned())
                    .filter(|l| !l.is_empty());
                (text, language)
            }
            Err(_) => (last.to_owned(), None),
        };

        Transcript {
            text: text.clone(),
            segments: vec![TranscriptSegment {
                start_ms: 0,
                end_ms: 0,
                text,
                speaker: None,
            }],
            language,
            raw: stdout.to_owned(),
        }
    }

    /// 调标点子进程补标点。失败时原样返回（不丢文本）。
    async fn add_punctuation(&self, text: &str, timeout_secs: u64) -> String {
        let Some(punct_entry) = self.punct_entry.as_ref() else {
            return text.to_owned();
        };
        let Some(model) = self.layout.punct_model.as_ref() else {
            return text.to_owned();
        };
        if text.trim().is_empty() {
            return text.to_owned();
        }
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(timeout_secs.min(60)),
            tokio::process::Command::new(punct_entry)
                .arg(format!("--ct-transformer={}", model.display()))
                .arg(text)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output(),
        )
        .await;

        match result {
            Ok(Ok(out)) if out.status.success() => {
                let punctuated = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                if punctuated.is_empty() {
                    text.to_owned()
                } else {
                    punctuated
                }
            }
            _ => {
                tracing::warn!("local asr punctuation failed; keeping raw text");
                text.to_owned()
            }
        }
    }
}

#[async_trait::async_trait]
impl Transcriber for SherpaOnnxEngine {
    async fn transcribe(&self, audio: &AudioInput, opts: &TranscribeOptions) -> Result<Transcript, LocalAsrError> {
        // 先检查模型就绪，避免 spawn 一个必然失败的子进程。
        for name in [&self.layout.tokens_file, &self.layout.model_file] {
            if !self.model_dir.join(name).is_file() {
                return Err(LocalAsrError::NotInstalled(format!("model file {name}")));
            }
        }
        if let Some(punct) = self.layout.punct_model.as_ref().filter(|p| !p.is_file()) {
            return Err(LocalAsrError::NotInstalled(format!(
                "punctuation model {}",
                punct.display()
            )));
        }
        if !self.entry.is_file() {
            return Err(LocalAsrError::NotInstalled(self.entry.display().to_string()));
        }

        // 音频落盘为临时文件：sherpa-onnx 吃文件路径，不吃 stdin。
        let tmp_audio = std::env::temp_dir().join(format!(
            "aionui-asr-{}-{}.wav",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(&tmp_audio, &audio.bytes).map_err(|e| LocalAsrError::FileIo {
            path: tmp_audio.display().to_string(),
            source: e,
        })?;

        let args = self.build_args(&tmp_audio, opts);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(opts.timeout_secs),
            tokio::process::Command::new(&self.entry)
                .args(&args)
                .stdin(Stdio::null())
                .stderr(Stdio::piped())
                .output(),
        )
        .await;

        // 无论成败都清掉临时音频。
        let _ = std::fs::remove_file(&tmp_audio);

        let output = match result {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                return Err(LocalAsrError::Download(format!("spawn failed: {e}")));
            }
            Err(_) => {
                return Err(LocalAsrError::Download(format!(
                    "engine timed out after {}s",
                    opts.timeout_secs
                )));
            }
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(LocalAsrError::Download(format!(
                "engine exited with {}: {}",
                output.status,
                stderr.trim()
            )));
        }

        let mut transcript = self.parse_stdout(&String::from_utf8_lossy(&output.stdout));
        // 标点：模型自带标点时（SenseVoice）跳过，否则走标点子进程。
        if self.layout.punct_model.is_some() {
            let punctuated = self.add_punctuation(&transcript.text, opts.timeout_secs).await;
            if !punctuated.is_empty() {
                transcript.text = punctuated.clone();
                if let Some(segment) = transcript.segments.first_mut() {
                    segment.text = punctuated;
                }
            }
        }
        Ok(transcript)
    }

    fn kind(&self) -> &'static str {
        "local"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine_with(model_dir: PathBuf) -> SherpaOnnxEngine {
        SherpaOnnxEngine::new(
            PathBuf::from("/nonexistent/sherpa-onnx-offline"),
            Some(PathBuf::from("/nonexistent/sherpa-onnx-offline-punctuation")),
            model_dir,
            SherpaModelLayout {
                model_file: "model.int8.onnx".into(),
                tokens_file: "tokens.txt".into(),
                punct_model: Some(PathBuf::from("/models/punct/model.onnx")),
                engine: AsrEngine::Paraformer,
                language_arg: None,
            },
        )
    }

    #[test]
    fn paraformer_args_match_the_measured_cli() {
        let engine = engine_with(PathBuf::from("/models"));
        let args = engine.build_args(
            std::path::Path::new("/tmp/a.wav"),
            &TranscribeOptions {
                threads: Some(4),
                ..Default::default()
            },
        );
        assert!(args.contains(&"--tokens=/models/tokens.txt".to_owned()));
        assert!(args.contains(&"--paraformer=/models/model.int8.onnx".to_owned()));
        assert!(args.contains(&"--num-threads=4".to_owned()));
        assert_eq!(args.last().unwrap(), "/tmp/a.wav");
    }

    #[test]
    fn sense_voice_args_carry_the_language() {
        let mut engine = engine_with(PathBuf::from("/models"));
        engine.layout.engine = AsrEngine::SenseVoice;
        engine.layout.language_arg = Some("auto".into());
        let args = engine.build_args(std::path::Path::new("/tmp/a.wav"), &TranscribeOptions::default());
        assert!(args.contains(&"--sense-voice-model=/models/model.int8.onnx".to_owned()));
        assert!(args.contains(&"--sense-voice-language=auto".to_owned()));
        assert!(!args.iter().any(|a| a.starts_with("--paraformer")));
    }

    #[test]
    fn the_json_line_is_parsed() {
        let engine = engine_with(PathBuf::from("/models"));
        let stdout = "Creating recognizer ...\n{\"lang\": \"<|zh|>\", \"text\": \"你好世界\", \"tokens\": []}\n";
        let transcript = engine.parse_stdout(stdout);
        assert_eq!(transcript.text, "你好世界");
        assert_eq!(transcript.language.as_deref(), Some("zh"));
        assert!(transcript.raw.contains("你好世界"));
    }

    #[test]
    fn a_plain_text_last_line_falls_back_to_raw_text() {
        let engine = engine_with(PathBuf::from("/models"));
        let transcript = engine.parse_stdout("noise\n你好世界\n");
        assert_eq!(transcript.text, "你好世界");
        assert_eq!(transcript.language, None);
    }

    #[test]
    fn an_empty_stdout_yields_empty_text() {
        let engine = engine_with(PathBuf::from("/models"));
        let transcript = engine.parse_stdout("");
        assert_eq!(transcript.text, "");
    }
}
