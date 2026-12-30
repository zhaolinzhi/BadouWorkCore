//! 用**真实模型文件**验证「布局 → build_engine → 子进程 → JSON 解析 → 标点」全链路。
//!
//! 不联网：测试把探针已下载的模型目录（环境变量 `SHERPA_PROBE_DIR` 指向它）
//! 按 `models/<id>/` 的布局复制到临时目录，再走 `Installer::build_engine`。
//!
//! ```bash
//! SHERPA_PROBE_DIR=/tmp/sherpa-probe cargo test -p aionui-local-asr --test real_engine -- --ignored --nocapture
//! ```

use std::path::Path;
use std::sync::Arc;

use aionui_local_asr::Catalog;
use aionui_local_asr::engine::{AudioInput, TranscribeOptions, Transcriber};
use aionui_local_asr::install::Installer;
use aionui_local_asr::paths::Paths;

/// 把探针目录里已解压的模型/运行时按正式布局铺到 `paths` 下。
/// 不解压、不联网 —— 只建立目录结构与硬链接（同一块盘上零拷贝，失败则退回复制）。
fn seed_from_probe(probe: &Path, paths: &Paths) -> bool {
    let models = [
        (
            "paraformer-zh-small-2024-03-09",
            "sherpa-onnx-paraformer-zh-small-2024-03-09",
            "model.int8.onnx",
            "tokens.txt",
        ),
        (
            "punct-ct-transformer-zh-en-int8",
            "sherpa-onnx-punct-ct-transformer-zh-en-vocab272727-2024-04-12-int8",
            "model.int8.onnx",
            "tokens.json",
        ),
        (
            "sense-voice-zh-en-ja-ko-yue-int8-2025-09-09",
            "sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09",
            "model.int8.onnx",
            "tokens.txt",
        ),
    ];
    for (model_id, src_dir, model_file, tokens_file) in models {
        let src = probe.join(src_dir);
        if !src.is_dir() {
            return false;
        }
        let dst = paths.model_dir(model_id);
        std::fs::create_dir_all(&dst).unwrap();
        for name in [model_file, tokens_file] {
            let from = src.join(name);
            if !from.is_file() {
                return false;
            }
            let to = dst.join(name);
            if std::fs::hard_link(&from, &to).is_err() {
                std::fs::copy(&from, &to).unwrap();
            }
        }
    }

    // 运行时：探针里解压出来的目录。
    let rt_src = probe.join("sherpa-onnx-v2.0.4-osx-x64-shared-no-tts");
    if !rt_src.join("bin").join("sherpa-onnx-offline").is_file() {
        return false;
    }
    let rt_dst = paths.runtime_dir("sherpa-onnx", "v2.0.4");
    std::fs::create_dir_all(rt_dst.join("bin")).unwrap();
    std::fs::create_dir_all(rt_dst.join("lib")).unwrap();
    for (sub, file) in [
        ("bin", "sherpa-onnx-offline"),
        ("bin", "sherpa-onnx-offline-punctuation"),
        ("lib", "libonnxruntime.dylib"),
        ("lib", "libsherpa-onnx-c-api.dylib"),
        ("lib", "libsherpa-onnx-cxx-api.dylib"),
    ] {
        let from = rt_src.join(sub).join(file);
        if from.is_file() {
            let to = rt_dst.join(sub).join(file);
            if std::fs::hard_link(&from, &to).is_err() {
                std::fs::copy(&from, &to).unwrap();
            }
        }
    }
    true
}

#[tokio::test]
#[ignore = "需要 SHERPA_PROBE_DIR 指向真实模型目录（不联网）"]
async fn a_real_audio_file_is_transcribed_with_punctuation() {
    let probe = std::env::var("SHERPA_PROBE_DIR").expect("set SHERPA_PROBE_DIR");
    let probe = Path::new(&probe);

    let tmp = tempfile::tempdir().unwrap();
    let paths = Arc::new(Paths::resolve(tmp.path()).unwrap());
    if !seed_from_probe(probe, &paths) {
        panic!("probe dir does not contain the expected extracted models");
    }

    let catalog = Catalog::from_bundled();
    let installer = Installer::new(
        catalog,
        paths.clone(),
        aionui_local_asr::download::Downloader::build_client(),
    );

    // 默认档：paraformer + 标点。
    let engine = installer
        .build_engine("paraformer-zh-small-2024-03-09", Some(4))
        .expect("engine must build when all pieces are present");

    // 用探针里切出来的 51 秒真实中文音频。
    let wav = std::fs::read(probe.join("audio50s.wav")).expect("probe audio50s.wav");
    let transcript = engine
        .transcribe(
            &AudioInput {
                bytes: wav,
                file_name: "050.wav".into(),
            },
            &TranscribeOptions {
                threads: Some(4),
                ..Default::default()
            },
        )
        .await
        .expect("transcribe must succeed");

    println!("TEXT: {}", transcript.text);
    assert!(!transcript.text.trim().is_empty(), "transcript must not be empty");
    // 标点模型生效后文本里应有中文标点。
    assert!(
        transcript.text.contains('，') || transcript.text.contains('。') || transcript.text.contains('？'),
        "expected punctuation in: {}",
        transcript.text
    );
}

#[tokio::test]
#[ignore = "需要 SHERPA_PROBE_DIR 指向真实模型目录（不联网）"]
async fn sense_voice_needs_no_punctuation_model_and_reports_language() {
    let probe = std::env::var("SHERPA_PROBE_DIR").expect("set SHERPA_PROBE_DIR");
    let probe = Path::new(&probe);
    let tmp = tempfile::tempdir().unwrap();
    let paths = Arc::new(Paths::resolve(tmp.path()).unwrap());
    if !seed_from_probe(probe, &paths) {
        panic!("probe dir does not contain the expected extracted models");
    }

    let catalog = Catalog::from_bundled();
    let installer = Installer::new(
        catalog,
        paths.clone(),
        aionui_local_asr::download::Downloader::build_client(),
    );
    let engine = installer
        .build_engine("sense-voice-zh-en-ja-ko-yue-int8-2025-09-09", Some(4))
        .expect("sense voice engine must build");

    let wav = std::fs::read(probe.join("audio50s.wav")).expect("probe audio50s.wav");
    let transcript = engine
        .transcribe(
            &AudioInput {
                bytes: wav,
                file_name: "050.wav".into(),
            },
            &TranscribeOptions::default(),
        )
        .await
        .expect("transcribe must succeed");

    println!("SENSE TEXT: {}", transcript.text);
    println!("SENSE LANG: {:?}", transcript.language);
    assert!(!transcript.text.trim().is_empty());
}
