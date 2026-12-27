//! 路由层的集成测试。
//!
//! service 层的测试锁住了业务规则；这里锁住的是**路由本身**：新加的两个端点
//! 挂在哪、返回什么形状，以及 `/api/notes/search` 与 `/api/notes/{id}` 同时存在时
//! 静态路径仍然优先（matchit 按静态 > 参数匹配，但这条要有人看着）。

use std::sync::Arc;

use aionui_api_types::{CreateNoteRequest, CreateNotebookRequest};
use aionui_auth::CurrentUser;
use aionui_db::{
    INoteRepository, INotebookRepository, ITagRepository, SqliteNoteRepository, SqliteNotebookRepository,
    SqliteTagRepository, init_database_memory,
};
use aionui_notebook::assets::AssetStore;
use aionui_notebook::file_store::MdFileStore;
use aionui_notebook::routes::notebook_routes;
use aionui_notebook::service::NotebookService;
use aionui_notebook::state::NotebookRouterState;
use aionui_notebook::workspace::WorkspaceConfig;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use serde_json::Value;
use tempfile::TempDir;
use tower::ServiceExt;

const TEST_USER: &str = "system_default_user";

/// 造一个带鉴权中间件的 router：中间件只负责把 `CurrentUser` 放进 extensions。
async fn build_router() -> (Router, NotebookService, TempDir) {
    let db = init_database_memory().await.expect("init db");
    let pool = db.pool().clone();
    let tmp = tempfile::tempdir().unwrap();
    let workspace = WorkspaceConfig::resolve(tmp.path()).expect("workspace");
    let file_store = MdFileStore::new(tmp.path().to_path_buf());

    let notebook_repo: Arc<dyn INotebookRepository> = Arc::new(SqliteNotebookRepository::new(pool.clone()));
    let note_repo: Arc<dyn INoteRepository> = Arc::new(SqliteNoteRepository::new(pool.clone()));
    let tag_repo: Arc<dyn ITagRepository> = Arc::new(SqliteTagRepository::new(pool.clone()));

    let service = NotebookService::new(
        notebook_repo,
        note_repo,
        tag_repo,
        file_store.clone(),
        workspace.clone(),
        pool,
    );
    let state = NotebookRouterState {
        service: Arc::new(service.clone()),
        workspace: Arc::new(workspace),
        file_store: Arc::new(file_store),
        asset_store: Arc::new(AssetStore::new(tmp.path().to_path_buf())),
    };

    let router = notebook_routes(state).layer(axum::middleware::from_fn(
        |mut req: Request<Body>, next: Next| async move {
            req.extensions_mut().insert(CurrentUser::local_default());
            next.run(req).await
        },
    ));

    (router, service, tmp)
}

/// 发起一次请求并把响应体解析成 JSON。
async fn call(router: &Router, uri: &str) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .expect("router response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, json)
}

#[tokio::test]
async fn search_endpoint_returns_the_compact_hit_shape() {
    let (router, service, _tmp) = build_router().await;
    service
        .create_note(
            "",
            CreateNoteRequest {
                title: "东京旅行计划".into(),
                content: "第一天的安排".into(),
                notebook_id: None,
                tags: vec![],
                summary: None,
            },
            TEST_USER,
        )
        .await
        .unwrap();

    let (status, body) = call(&router, "/api/notes/search?q=%E4%B8%9C%E4%BA%AC").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], Value::Bool(true));
    let hits = body["data"]["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["title"], Value::String("东京旅行计划".into()));
    // 命中项不带本地路径。
    assert!(hits[0].get("file_path").is_none());
}

#[tokio::test]
async fn search_endpoint_with_a_blank_keyword_returns_no_hits() {
    let (router, _service, _tmp) = build_router().await;

    let (status, body) = call(&router, "/api/notes/search?q=").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body["data"]["hits"].as_array().expect("hits array").is_empty());
}

#[tokio::test]
async fn content_endpoint_returns_the_requested_page() {
    let (router, service, _tmp) = build_router().await;
    let note = service
        .create_note(
            "",
            CreateNoteRequest {
                title: "长笔记".into(),
                content: "0123456789".into(),
                notebook_id: None,
                tags: vec![],
                summary: None,
            },
            TEST_USER,
        )
        .await
        .unwrap();

    let (status, body) = call(&router, &format!("/api/notes/{}/content?offset=2&length=3", note.id)).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["content"], Value::String("234".into()));
    assert_eq!(body["data"]["offset"], Value::from(2));
    assert_eq!(body["data"]["length"], Value::from(3));
    assert_eq!(body["data"]["total_chars"], Value::from(10));
    assert_eq!(body["data"]["has_more"], Value::Bool(true));
}

#[tokio::test]
async fn content_endpoint_of_an_unknown_note_is_not_found() {
    let (router, _service, _tmp) = build_router().await;

    let (status, _body) = call(&router, "/api/notes/nt_missing/content").await;

    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// 静态路径优先于参数路径：`/api/notes/search` 不能被 `/api/notes/{id}` 吃掉。
#[tokio::test]
async fn search_path_is_not_shadowed_by_the_id_route() {
    let (router, _service, _tmp) = build_router().await;

    let (status, body) = call(&router, "/api/notes/search?q=anything").await;

    assert_eq!(status, StatusCode::OK);
    // 命中搜索的形状（`hits`），而不是单条笔记的形状。
    assert!(body["data"].get("hits").is_some());
    assert!(body["data"].get("title").is_none());
}

/// 笔记本列表是「分类」那一条工具要用的数据源。
#[tokio::test]
async fn notebooks_endpoint_lists_the_categories() {
    let (router, service, _tmp) = build_router().await;
    service
        .create_notebook(
            CreateNotebookRequest {
                name: "工作".into(),
                description: Some("工作相关".into()),
            },
            TEST_USER,
        )
        .await
        .unwrap();

    let (status, body) = call(&router, "/api/notebooks").await;

    assert_eq!(status, StatusCode::OK);
    let notebooks = body["data"]["notebooks"].as_array().expect("notebooks array");
    assert_eq!(notebooks.len(), 1);
    assert_eq!(notebooks[0]["name"], Value::String("工作".into()));
    assert!(notebooks[0]["id"].as_str().is_some());
}

/// 响应必须真的落到 axum 上（类型不匹配时这里会 500 而不是 200）。
#[tokio::test]
async fn search_endpoint_answers_with_a_typed_body() {
    let (router, service, _tmp) = build_router().await;
    service
        .create_note(
            "",
            CreateNoteRequest {
                title: "T".into(),
                content: "正文".into(),
                notebook_id: None,
                tags: vec![],
                summary: None,
            },
            TEST_USER,
        )
        .await
        .unwrap();

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/notes/search?q=%E6%AD%A3%E6%96%87")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("router response");

    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get("content-type").is_some());
    let _unused: Response = response;
}
