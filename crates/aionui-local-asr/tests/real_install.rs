//! 真实下载 + 安装 + 转写的端到端测试。
//!
//! 不 mock HTTP —— 起一个本地文件服务器托管真实的模型/运行时归档，
//! 让 `Installer` 真的走一遍「下载 → sha256 校验 → tar.bz2 解压 → 就绪」，
//! 再用装好的模型转写一段真实音频。
//!
//! 需要 `ASR_MIRROR_DIR` 指向存放归档的目录（里面按 `models/` `runtimes/` 分层）。
//! ```bash
//! ASR_MIRROR_DIR=/tmp/asr-mirror cargo test -p aionui-local-asr --test real_install -- --ignored --nocapture
//! ```

use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;

use aionui_local_asr::catalog::{Catalog, CatalogArchive};
use aionui_local_asr::engine::{AudioInput, TranscribeOptions, Transcriber};
use aionui_local_asr::install::Installer;
use aionui_local_asr::paths::Paths;

/// 起一个只做静态文件的服务（够用即可，不引入新依赖）。
fn start_static_server(root: PathBuf) -> std::io::Result<(String, std::thread::JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let handle = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 4096];
            let Ok(n) = stream.read(&mut buf) else { continue };
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let Some(path) = request.split_whitespace().nth(1) else {
                continue;
            };
            let file_path = root.join(path.trim_start_matches('/'));
            let body = std::fs::read(&file_path).unwrap_or_default();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            use std::io::Write;
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    Ok((format!("http://{addr}"), handle))
}

/// 把清单里的 GitHub 地址换成本地镜像地址。
fn local_catalog(base: &str) -> Catalog {
    let raw = include_str!("../assets/catalog.json");
    let mut catalog: Catalog = serde_json::from_str(raw).expect("catalog parses");
    let retarget = |archive: &mut CatalogArchive| {
        let file = archive.url.rsplit('/').next().unwrap_or_default().to_owned();
        archive.url = format!("{base}/models/{file}");
    };
    for model in &mut catalog.models {
        retarget(&mut model.archive);
    }
    for runtime in &mut catalog.runtimes {
        let file = runtime.archive.url.rsplit('/').next().unwrap_or_default().to_owned();
        runtime.archive.url = format!("{base}/runtimes/{file}");
    }
    catalog
}

#[tokio::test]
#[ignore = "需要 ASR_MIRROR_DIR 指向真实归档目录"]
async fn downloads_installs_and_transcribes_for_real() {
    let mirror_dir = std::env::var("ASR_MIRROR_DIR").expect("set ASR_MIRROR_DIR");
    let (base, _server) = start_static_server(PathBuf::from(&mirror_dir)).expect("static server");

    let tmp = tempfile::tempdir().unwrap();
    let paths = Arc::new(Paths::resolve(tmp.path()).unwrap());
    let catalog = local_catalog(&base);
    let installer = Installer::new(
        catalog,
        paths.clone(),
        aionui_local_asr::download::Downloader::build_client(),
    );

    // 1) 运行时：下载 → 校验 → 解压 → 就绪。
    installer.install_runtime("sherpa-onnx").await.expect("runtime install");
    assert!(
        installer.runtime_is_ready("sherpa-onnx"),
        "runtime must be installed after install_runtime"
    );
    let runtime = installer.resolve_runtime("sherpa-onnx").expect("runtime resolves");
    assert!(runtime.entry.is_file(), "entry must exist: {:?}", runtime.entry);
    assert!(runtime.punct_entry.is_file(), "punct entry must exist");

    // 2) 模型 + 标点依赖。
    installer
        .install_model("paraformer-zh-small-2024-03-09")
        .await
        .expect("model install");
    assert!(
        paths.model_is_installed("paraformer-zh-small-2024-03-09"),
        "model must be installed"
    );
    assert!(
        paths.model_is_installed("punct-ct-transformer-zh-en-int8"),
        "punctuation dependency must be installed too"
    );

    // 3) 组装引擎并真的转写一段音频。
    let engine = installer
        .build_engine("paraformer-zh-small-2024-03-09", Some(4))
        .expect("engine builds from installed pieces");

    let wav = std::fs::read(std::path::Path::new(&mirror_dir).join("audio50s.wav"))
        .expect("ASR_MIRROR_DIR must contain audio50s.wav");
    let transcript = engine
        .transcribe(
            &AudioInput {
                bytes: wav,
                file_name: "050.wav".into(),
            },
            &TranscribeOptions::default(),
        )
        .await
        .expect("transcribe");

    println!("REAL TRANSCRIPT: {}", transcript.text);
    assert!(!transcript.text.trim().is_empty(), "transcript must not be empty");
    assert!(
        transcript.text.contains('，') || transcript.text.contains('。'),
        "expected punctuation in: {}",
        transcript.text
    );
}

/// `file://` 直装 —— 用户手动下载好的模型，直接从磁盘装。
#[tokio::test]
#[ignore = "需要 ASR_MIRROR_DIR 指向真实归档目录"]
async fn installs_a_model_straight_from_a_local_file() {
    let mirror_dir = std::env::var("ASR_MIRROR_DIR").expect("set ASR_MIRROR_DIR");
    let mirror = PathBuf::from(&mirror_dir);

    let tmp = tempfile::tempdir().unwrap();
    let paths = Arc::new(Paths::resolve(tmp.path()).unwrap());

    // 把清单的下载地址换成本地文件。
    let raw = include_str!("../assets/catalog.json");
    let mut catalog: Catalog = serde_json::from_str(raw).expect("catalog parses");
    for model in &mut catalog.models {
        let file = mirror
            .join("models")
            .join(model.archive.url.rsplit('/').next().unwrap_or_default());
        model.archive.url = format!("file://{}", file.display());
    }
    for runtime in &mut catalog.runtimes {
        let file = mirror
            .join("runtimes")
            .join(runtime.archive.url.rsplit('/').next().unwrap_or_default());
        runtime.archive.url = format!("file://{}", file.display());
    }

    let installer = Installer::new(
        catalog,
        paths.clone(),
        aionui_local_asr::download::Downloader::build_client(),
    );
    installer
        .install_runtime("sherpa-onnx")
        .await
        .expect("runtime install from file");
    installer
        .install_model("paraformer-zh-small-2024-03-09")
        .await
        .expect("model install from file");

    assert!(paths.model_is_installed("paraformer-zh-small-2024-03-09"));

    let engine = installer
        .build_engine("paraformer-zh-small-2024-03-09", Some(4))
        .expect("engine builds");
    let wav = std::fs::read(mirror.join("audio50s.wav")).expect("audio50s.wav");
    let transcript = engine
        .transcribe(
            &AudioInput {
                bytes: wav,
                file_name: "050.wav".into(),
            },
            &TranscribeOptions::default(),
        )
        .await
        .expect("transcribe");
    println!("FILE:// TRANSCRIPT: {}", transcript.text);
    assert!(!transcript.text.trim().is_empty());
}
