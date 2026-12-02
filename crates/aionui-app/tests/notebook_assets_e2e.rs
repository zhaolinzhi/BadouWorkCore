//! E2E tests for note images (/api/notes/{id}/assets + /api/notes/assets/…).

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::json;
use tower::ServiceExt;

use common::{body_json, build_app, json_with_token, setup_and_login};

/// Minimal valid 1x1 PNG (67 bytes).
const PNG_BYTES: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49,
    0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x00, 0x02, 0x00, 0x01, 0xE2, 0x21, 0xBC, 0x33,
    0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

/// Minimal multipart/form-data builder (same shape as file_e2e.rs).
struct Multipart {
    boundary: String,
    parts: Vec<u8>,
}

impl Multipart {
    fn new() -> Self {
        Self {
            boundary: "----TestBoundaryNoteAssets7Qw".to_owned(),
            parts: Vec::new(),
        }
    }

    fn add_file(mut self, name: &str, filename: &str, mime: &str, data: &[u8]) -> Self {
        self.parts
            .extend_from_slice(format!("--{}\r\n", self.boundary).as_bytes());
        self.parts.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\n").as_bytes(),
        );
        self.parts
            .extend_from_slice(format!("Content-Type: {mime}\r\n\r\n").as_bytes());
        self.parts.extend_from_slice(data);
        self.parts.extend_from_slice(b"\r\n");
        self
    }

    fn build(mut self) -> (String, Vec<u8>) {
        self.parts
            .extend_from_slice(format!("--{}--\r\n", self.boundary).as_bytes());
        let content_type = format!("multipart/form-data; boundary={}", self.boundary);
        (content_type, self.parts)
    }
}

fn multipart_request(uri: &str, content_type: &str, body: Vec<u8>, token: &str, csrf: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", content_type)
        .header("content-length", body.len())
        .header("authorization", format!("Bearer {token}"))
        .header("x-csrf-token", csrf)
        .header("cookie", format!("aionui-csrf-token={csrf}"))
        .body(Body::from(body))
        .unwrap()
}

/// 建一条笔记,返回它的 id。
async fn create_note(app: &mut axum::Router, token: &str, csrf: &str) -> String {
    let req = json_with_token(
        "POST",
        "/api/notes",
        json!({ "title": "带图的笔记", "content": "" }),
        token,
        csrf,
    );
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    body["data"]["id"].as_str().expect("note id").to_owned()
}

#[tokio::test]
async fn note_asset_upload_then_read_roundtrips() {
    let (mut app, services) = build_app().await;
    let (token, csrf) = setup_and_login(&mut app, &services, "admin", "StrongP@ss1").await;
    let note_id = create_note(&mut app, &token, &csrf).await;

    // 上传一张 png。
    let (content_type, body) = Multipart::new()
        .add_file("file", "shot.png", "image/png", PNG_BYTES)
        .build();
    let req = multipart_request(
        &format!("/api/notes/{note_id}/assets"),
        &content_type,
        body,
        &token,
        &csrf,
    );
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let json = body_json(resp).await;
    let rel_path = json["data"]
        .as_str()
        .expect("data must be the relative path")
        .to_owned();
    assert!(
        rel_path.starts_with(&format!("assets/{note_id}/")),
        "unexpected relative path: {rel_path}"
    );
    let file_name = rel_path.rsplit('/').next().unwrap().to_owned();

    // 用相对路径取回字节。
    let req = Request::builder()
        .method("GET")
        .uri(format!("/api/notes/assets/{note_id}/{file_name}"))
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/png");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(bytes.as_ref(), PNG_BYTES);
}

#[tokio::test]
async fn note_asset_upload_rejects_non_image_extension() {
    let (mut app, services) = build_app().await;
    let (token, csrf) = setup_and_login(&mut app, &services, "admin", "StrongP@ss1").await;
    let note_id = create_note(&mut app, &token, &csrf).await;

    let (content_type, body) = Multipart::new()
        .add_file("file", "notes.txt", "text/plain", b"hello")
        .build();
    let req = multipart_request(
        &format!("/api/notes/{note_id}/assets"),
        &content_type,
        body,
        &token,
        &csrf,
    );
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn note_asset_upload_rejects_unknown_note() {
    let (mut app, services) = build_app().await;
    let (token, csrf) = setup_and_login(&mut app, &services, "admin", "StrongP@ss1").await;

    let (content_type, body) = Multipart::new()
        .add_file("file", "shot.png", "image/png", PNG_BYTES)
        .build();
    let req = multipart_request(
        "/api/notes/nt_does_not_exist/assets",
        &content_type,
        body,
        &token,
        &csrf,
    );
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn note_asset_read_rejects_path_traversal() {
    let (mut app, services) = build_app().await;
    let (token, _csrf) = setup_and_login(&mut app, &services, "admin", "StrongP@ss1").await;

    let req = Request::builder()
        .method("GET")
        .uri("/api/notes/assets/nt_1/..%2F..%2Fsecret.png")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert!(
        resp.status().is_client_error(),
        "traversal must not succeed, got {}",
        resp.status()
    );
}

#[tokio::test]
async fn delete_note_removes_its_assets() {
    let (mut app, services) = build_app().await;
    let (token, csrf) = setup_and_login(&mut app, &services, "admin", "StrongP@ss1").await;
    let note_id = create_note(&mut app, &token, &csrf).await;

    let (content_type, body) = Multipart::new()
        .add_file("file", "shot.png", "image/png", PNG_BYTES)
        .build();
    let req = multipart_request(
        &format!("/api/notes/{note_id}/assets"),
        &content_type,
        body,
        &token,
        &csrf,
    );
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let json = body_json(resp).await;
    let rel_path = json["data"].as_str().unwrap().to_owned();
    let file_name = rel_path.rsplit('/').next().unwrap().to_owned();

    // 删笔记。
    let req = common::delete_with_token(&format!("/api/notes/{note_id}"), &token, &csrf);
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 图片也该没了。
    let req = Request::builder()
        .method("GET")
        .uri(format!("/api/notes/assets/{note_id}/{file_name}"))
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}
