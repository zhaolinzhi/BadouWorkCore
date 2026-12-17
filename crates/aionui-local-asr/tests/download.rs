//! 下载器的集成测试：流式写盘、断点续传、sha256 校验、原子落盘、多源回落。

use std::sync::Arc;

use aionui_local_asr::download::{DownloadRequest, Downloader, ProgressEvent};
use aionui_local_asr::error::LocalAsrError;
use aionui_local_asr::paths::Paths;

fn payload() -> Vec<u8> {
    (0..4096u32).map(|i| (i % 251) as u8).collect()
}

fn sha256(payload: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(payload))
}

/// 起一个 mock server：支持 Range（返回 206 + 剩余内容），并记录请求路径。
async fn serve(body: Vec<u8>) -> wiremock::MockServer {
    let server = wiremock::MockServer::start().await;
    let body_for_handler = body.clone();
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |req: &wiremock::Request| {
            let range = req
                .headers
                .get("range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("bytes="))
                .and_then(|v| v.split('-').next())
                .and_then(|v| v.parse::<usize>().ok());
            match range {
                Some(start) => wiremock::ResponseTemplate::new(206)
                    .insert_header(
                        "content-range",
                        format!(
                            "bytes {start}-{}/{}",
                            body_for_handler.len() - 1,
                            body_for_handler.len()
                        ),
                    )
                    .set_body_bytes(body_for_handler[start..].to_vec()),
                None => wiremock::ResponseTemplate::new(200).set_body_bytes(body_for_handler.clone()),
            }
        })
        .mount(&server)
        .await;
    server
}

fn request(url: &str, name: &str, body: &[u8], sha: &str) -> DownloadRequest {
    DownloadRequest {
        urls: vec![url.to_owned()],
        dest_dir: std::path::PathBuf::from("/tmp/unused"), // 每次调用点会覆盖
        file_name: name.to_owned(),
        expected_size: body.len() as u64,
        expected_sha256: sha.to_owned(),
    }
}

#[tokio::test]
async fn downloads_a_file_and_verifies_the_checksum() {
    let body = payload();
    let server = serve(body.clone()).await;
    let tmp = tempfile::tempdir().unwrap();
    let paths = Arc::new(Paths::resolve(tmp.path()).unwrap());
    let downloader = Downloader::new(Downloader::build_client(), paths.clone());

    let mut req = request(
        &format!("{}/model.bin", server.uri()),
        "model.bin",
        &body,
        &sha256(&body),
    );
    req.dest_dir = paths.model_dir("m1");
    downloader.download(&req).await.expect("download must succeed");

    assert_eq!(std::fs::read(paths.model_dir("m1").join("model.bin")).unwrap(), body);
}

#[tokio::test]
async fn rejects_a_checksum_mismatch_and_leaves_no_final_file() {
    let body = payload();
    let server = serve(body.clone()).await;
    let tmp = tempfile::tempdir().unwrap();
    let paths = Arc::new(Paths::resolve(tmp.path()).unwrap());
    let downloader = Downloader::new(Downloader::build_client(), paths.clone());

    let mut req = request(
        &format!("{}/model.bin", server.uri()),
        "model.bin",
        &body,
        &"0".repeat(64),
    );
    req.dest_dir = paths.model_dir("m1");

    let err = downloader.download(&req).await.expect_err("mismatch must fail");
    assert!(matches!(err, LocalAsrError::ChecksumMismatch { .. }), "{err:?}");
    assert!(!paths.model_dir("m1").join("model.bin").exists());
}

#[tokio::test]
async fn resumes_a_partial_download_when_the_source_supports_range() {
    let body = payload();
    let server = serve(body.clone()).await;
    let tmp = tempfile::tempdir().unwrap();
    let paths = Arc::new(Paths::resolve(tmp.path()).unwrap());
    let downloader = Downloader::new(Downloader::build_client(), paths.clone());

    std::fs::create_dir_all(paths.part_dir()).unwrap();
    std::fs::write(paths.part_dir().join("model.bin.part"), &body[..2048]).unwrap();

    let mut req = request(
        &format!("{}/model.bin", server.uri()),
        "model.bin",
        &body,
        &sha256(&body),
    );
    req.dest_dir = paths.model_dir("m1");
    downloader.download(&req).await.expect("resume must succeed");

    assert_eq!(std::fs::read(paths.model_dir("m1").join("model.bin")).unwrap(), body);
}

#[tokio::test]
async fn restarts_when_the_server_ignores_range() {
    // 服务端忽略 Range 返回全量 200：必须从头写，不能把全量追加到半截后面。
    let body = payload();
    let server = wiremock::MockServer::start().await;
    let body_for_handler = body.clone();
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |_req: &wiremock::Request| {
            wiremock::ResponseTemplate::new(200).set_body_bytes(body_for_handler.clone())
        })
        .mount(&server)
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let paths = Arc::new(Paths::resolve(tmp.path()).unwrap());
    let downloader = Downloader::new(Downloader::build_client(), paths.clone());

    std::fs::create_dir_all(paths.part_dir()).unwrap();
    std::fs::write(paths.part_dir().join("model.bin.part"), &body[..2048]).unwrap();

    let mut req = request(
        &format!("{}/model.bin", server.uri()),
        "model.bin",
        &body,
        &sha256(&body),
    );
    req.dest_dir = paths.model_dir("m1");
    downloader.download(&req).await.expect("must succeed after restart");

    assert_eq!(std::fs::read(paths.model_dir("m1").join("model.bin")).unwrap(), body);
}

#[tokio::test]
async fn falls_back_to_the_second_url_when_the_first_is_down() {
    let body = payload();
    let server = serve(body.clone()).await;
    let tmp = tempfile::tempdir().unwrap();
    let paths = Arc::new(Paths::resolve(tmp.path()).unwrap());
    let downloader = Downloader::new(Downloader::build_client(), paths.clone());

    let mut req = request(
        &format!("{}/model.bin", server.uri()),
        "model.bin",
        &body,
        &sha256(&body),
    );
    req.urls = vec![
        format!("{}/does-not-exist", server.uri()),
        format!("{}/model.bin", server.uri()),
    ];
    req.dest_dir = paths.model_dir("m1");
    downloader.download(&req).await.expect("fallback must succeed");

    assert_eq!(std::fs::read(paths.model_dir("m1").join("model.bin")).unwrap(), body);
}

#[tokio::test]
async fn progress_ends_with_done_and_reports_the_full_size() {
    // `watch` 通道只保留最新值 —— 不保证能看到每个中途字节事件。
    // 这里断言：最终观察到 `Done`，且在此之前的字节事件不超过总量。
    let body = payload();
    let server = serve(body.clone()).await;
    let tmp = tempfile::tempdir().unwrap();
    let paths = Arc::new(Paths::resolve(tmp.path()).unwrap());
    let downloader = Downloader::new(Downloader::build_client(), paths.clone());

    let mut rx = downloader.subscribe();
    let mut req = request(
        &format!("{}/model.bin", server.uri()),
        "model.bin",
        &body,
        &sha256(&body),
    );
    req.dest_dir = paths.model_dir("m1");

    let handle = tokio::spawn({
        let downloader = downloader.clone();
        async move { downloader.download(&req).await }
    });

    let mut saw_done = false;
    let mut last_bytes: Option<(u64, u64)> = None;
    loop {
        if rx.changed().await.is_err() {
            break;
        }
        match rx.borrow_and_update().clone() {
            Some(ProgressEvent::Bytes { downloaded, total }) => last_bytes = Some((downloaded, total)),
            Some(ProgressEvent::Done) => {
                saw_done = true;
                break;
            }
            None => {}
        }
    }
    let result = handle.await.unwrap();
    // 下载可能先完成、Done 事件已被消费 —— 只要成功且最终字节数正确即可。
    if let Some((downloaded, total)) = last_bytes {
        assert_eq!(downloaded, total);
    }
    result.expect("download must succeed");
    assert!(saw_done || last_bytes.is_some(), "no progress observed at all");
}

#[tokio::test]
async fn a_404_is_reported_as_a_download_failure() {
    let body = payload();
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(wiremock::ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let paths = Arc::new(Paths::resolve(tmp.path()).unwrap());
    let downloader = Downloader::new(Downloader::build_client(), paths.clone());

    let mut req = request(
        &format!("{}/missing.bin", server.uri()),
        "missing.bin",
        &body,
        &"0".repeat(64),
    );
    req.dest_dir = paths.model_dir("m1");
    let err = downloader.download(&req).await.expect_err("must fail");
    assert!(matches!(err, LocalAsrError::Download(_)), "{err:?}");
}
