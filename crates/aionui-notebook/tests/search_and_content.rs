//! 关键词搜索与分页读正文。
//!
//! 这两条能力是给 Agent 用的：搜索用来「挑出哪条笔记」，分页读用来「长笔记按需取」。
//! 所以除了正常路径，还要盯住三件事：账号隔离（不能搜到别人的笔记）、
//! 长度边界（分页不能算错字符数）、以及查无此笔记时的错误形状。

use std::sync::Arc;

use aionui_api_types::{CreateNoteRequest, CreateNotebookRequest};
use aionui_db::{
    INoteRepository, INotebookRepository, ITagRepository, SqliteNoteRepository, SqliteNotebookRepository,
    SqliteTagRepository, init_database_memory,
};
use aionui_notebook::error::NotebookError;
use aionui_notebook::file_store::MdFileStore;
use aionui_notebook::service::NotebookService;
use aionui_notebook::workspace::WorkspaceConfig;
use tempfile::TempDir;

const USER_ALICE: &str = "user_alice";
const USER_BOB: &str = "user_bob";

async fn setup() -> (NotebookService, TempDir) {
    let db = init_database_memory().await.expect("init db");
    let pool = db.pool().clone();
    let tmp = tempfile::tempdir().unwrap();
    let workspace = WorkspaceConfig::resolve(tmp.path()).expect("workspace");
    let file_store = MdFileStore::new(tmp.path().to_path_buf());

    let notebook_repo: Arc<dyn INotebookRepository> = Arc::new(SqliteNotebookRepository::new(pool.clone()));
    let note_repo: Arc<dyn INoteRepository> = Arc::new(SqliteNoteRepository::new(pool.clone()));
    let tag_repo: Arc<dyn ITagRepository> = Arc::new(SqliteTagRepository::new(pool.clone()));

    let service = NotebookService::new(notebook_repo, note_repo, tag_repo, file_store, workspace, pool);
    (service, tmp)
}

/// 建一篇笔记，返回它的 id。
async fn seed_note(service: &NotebookService, user_id: &str, title: &str, content: &str) -> String {
    service
        .create_note(
            "",
            CreateNoteRequest {
                title: title.into(),
                content: content.into(),
                notebook_id: None,
                tags: vec![],
                summary: None,
            },
            user_id,
        )
        .await
        .unwrap()
        .id
}

/// 建一篇带**手写摘要**的笔记 —— 摘要与正文不同，用来单独验证「按摘要命中」。
async fn seed_note_with_summary(
    service: &NotebookService,
    user_id: &str,
    title: &str,
    content: &str,
    summary: &str,
) -> String {
    service
        .create_note(
            "",
            CreateNoteRequest {
                title: title.into(),
                content: content.into(),
                notebook_id: None,
                tags: vec![],
                summary: Some(summary.into()),
            },
            user_id,
        )
        .await
        .unwrap()
        .id
}

// ── 搜索 ────────────────────────────────────────────────────────

#[tokio::test]
async fn search_notes_matches_the_title() {
    let (service, _tmp) = setup().await;
    seed_note(&service, USER_ALICE, "东京旅行计划", "第一天的安排").await;
    seed_note(&service, USER_ALICE, "购物清单", "牛奶和面包").await;

    let hits = service.search_notes("东京", USER_ALICE, None).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "东京旅行计划");
    // 命中项只带 id / 标题 / 摘要 —— 不带本地路径。
    assert!(hits[0].id.starts_with("nt_"));
}

#[tokio::test]
async fn search_notes_matches_the_summary() {
    let (service, _tmp) = setup().await;
    // 关键词只在手写摘要里，标题和正文都没有 —— 命中只能来自摘要列。
    let id = seed_note_with_summary(&service, USER_ALICE, "无题", "正文里没有那个词", "手写摘要").await;

    let hits = service.search_notes("手写摘要", USER_ALICE, None).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, id);
    assert_eq!(hits[0].summary.as_deref(), Some("手写摘要"));
}

#[tokio::test]
async fn search_notes_matches_the_body_even_when_the_metadata_does_not() {
    let (service, _tmp) = setup().await;
    let id = seed_note(&service, USER_ALICE, "无题", "这里提到了量子纠缠").await;

    let hits = service.search_notes("量子纠缠", USER_ALICE, None).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, id);
}

#[tokio::test]
async fn search_notes_respects_the_limit() {
    let (service, _tmp) = setup().await;
    for i in 0..5 {
        seed_note(&service, USER_ALICE, &format!("计划 {i}"), "同样的关键词在这里").await;
    }

    let hits = service.search_notes("关键词", USER_ALICE, Some(2)).await.unwrap();
    assert_eq!(hits.len(), 2);
}

#[tokio::test]
async fn search_notes_with_a_blank_keyword_returns_nothing() {
    let (service, _tmp) = setup().await;
    seed_note(&service, USER_ALICE, "计划", "正文").await;

    let hits = service.search_notes("   ", USER_ALICE, None).await.unwrap();
    assert!(hits.is_empty(), "a blank keyword must not mean 'everything'");
}

#[tokio::test]
async fn search_notes_does_not_leak_across_users() {
    let (service, _tmp) = setup().await;
    seed_note(&service, USER_ALICE, "Alice 的秘密", "量子纠缠").await;

    let bob_hits = service.search_notes("量子纠缠", USER_BOB, None).await.unwrap();
    assert!(bob_hits.is_empty(), "another account's notes must stay invisible");

    let alice_hits = service.search_notes("量子纠缠", USER_ALICE, None).await.unwrap();
    assert_eq!(alice_hits.len(), 1);
}

#[tokio::test]
async fn search_notes_ignores_like_wildcards_in_the_keyword() {
    let (service, _tmp) = setup().await;
    seed_note(&service, USER_ALICE, "普通笔记", "正文").await;

    // `%` 是 LIKE 的通配符：不被转义的话它会命中所有笔记。
    let hits = service.search_notes("%", USER_ALICE, None).await.unwrap();
    assert!(hits.is_empty(), "'%' must be matched literally");
}

// ── 分页读正文 ─────────────────────────────────────────────────────

#[tokio::test]
async fn content_page_returns_the_requested_slice() {
    let (service, _tmp) = setup().await;
    let id = seed_note(&service, USER_ALICE, "长笔记", "0123456789").await;

    let page = service
        .get_note_content_page(&id, USER_ALICE, 2, Some(3))
        .await
        .unwrap();
    assert_eq!(page.content, "234");
    assert_eq!(page.offset, 2);
    assert_eq!(page.length, 3);
    assert_eq!(page.total_chars, 10);
    assert!(page.has_more);
    assert_eq!(page.title, "长笔记");
}

#[tokio::test]
async fn content_page_last_slice_reports_no_more() {
    let (service, _tmp) = setup().await;
    let id = seed_note(&service, USER_ALICE, "长笔记", "0123456789").await;

    let page = service
        .get_note_content_page(&id, USER_ALICE, 8, Some(5))
        .await
        .unwrap();
    assert_eq!(page.content, "89");
    assert_eq!(page.length, 2, "the page is shorter than requested at the end");
    assert!(!page.has_more);
}

#[tokio::test]
async fn content_page_offset_past_the_end_returns_an_empty_page() {
    let (service, _tmp) = setup().await;
    let id = seed_note(&service, USER_ALICE, "短笔记", "abc").await;

    let page = service
        .get_note_content_page(&id, USER_ALICE, 99, Some(10))
        .await
        .unwrap();
    assert_eq!(page.content, "");
    assert_eq!(page.offset, 3, "the offset is clamped to the body length");
    assert!(!page.has_more);
}

#[tokio::test]
async fn content_page_counts_characters_not_bytes() {
    let (service, _tmp) = setup().await;
    // 「量子纠缠」是 4 个字符、12 个字节。切页必须按字符切，不能把多字节字符劈开。
    let id = seed_note(&service, USER_ALICE, "中文", "量子纠缠量子纠缠").await;

    let page = service
        .get_note_content_page(&id, USER_ALICE, 0, Some(4))
        .await
        .unwrap();
    assert_eq!(page.content, "量子纠缠");
    assert_eq!(page.total_chars, 8);
    assert!(page.has_more);

    let page = service
        .get_note_content_page(&id, USER_ALICE, 4, Some(4))
        .await
        .unwrap();
    assert_eq!(page.content, "量子纠缠");
    assert!(!page.has_more);
}

#[tokio::test]
async fn content_page_of_an_unknown_note_is_not_found() {
    let (service, _tmp) = setup().await;
    let err = service
        .get_note_content_page("nt_does_not_exist", USER_ALICE, 0, Some(10))
        .await
        .unwrap_err();
    assert!(matches!(err, NotebookError::NoteNotFound(_)));
}

#[tokio::test]
async fn content_page_of_another_users_note_is_not_found() {
    let (service, _tmp) = setup().await;
    let id = seed_note(&service, USER_ALICE, "Alice 的秘密", "正文").await;

    let err = service
        .get_note_content_page(&id, USER_BOB, 0, Some(10))
        .await
        .unwrap_err();
    assert!(matches!(err, NotebookError::NoteNotFound(_)));
}

// ── 移动分类 ─────────────────────────────────────────────────────

#[tokio::test]
async fn moving_a_note_to_another_notebook_keeps_the_body() {
    let (service, _tmp) = setup().await;
    let nb = service
        .create_notebook(
            CreateNotebookRequest {
                name: "工作".into(),
                description: None,
            },
            USER_ALICE,
        )
        .await
        .unwrap();
    let id = seed_note(&service, USER_ALICE, "计划", "正文").await;

    let moved = service
        .update_note(
            &id,
            aionui_api_types::UpdateNoteRequest {
                title: None,
                content: None,
                notebook_id: Some(Some(nb.id.clone())),
                tags: None,
                summary: None,
                star: None,
            },
            USER_ALICE,
        )
        .await
        .unwrap();
    assert_eq!(moved.notebook_id.as_deref(), Some(nb.id.as_str()));

    // 换分类不该动正文。
    let page = service
        .get_note_content_page(&id, USER_ALICE, 0, Some(10))
        .await
        .unwrap();
    assert_eq!(page.content, "正文");
}
