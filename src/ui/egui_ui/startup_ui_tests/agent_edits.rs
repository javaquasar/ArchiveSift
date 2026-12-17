use super::*;
use crate::agent_control::transport;
use crate::models::{ScrapedImage, ScrapedItem};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const SIZE: egui::Vec2 = egui::vec2(1900.0, 1400.0);

fn gallery(db: &Database, title: &str, images: usize) -> i64 {
    let url = format!("https://example.test/galleries/{}", title.replace(' ', "-"));
    db.upsert_scraped_item(&ScrapedItem {
        site_key: "example".into(),
        page_url: url.clone(),
        title: title.into(),
        raw_html: String::new(),
        images: (0..images)
            .map(|index| ScrapedImage {
                source_url: format!("{url}/image-{index}.jpg"),
                preview_url: None,
                alt_text: None,
                width: None,
                height: None,
                sort_order: index as i64,
                local_file_path: None,
            })
            .collect(),
        attributes: Vec::new(),
    })
    .unwrap()
    .page_id
}

fn connect(app: &mut DesktopApp, context: &egui::Context) -> Zeroizing<String> {
    let ctx = context.clone();
    let (session, token) = AgentSession::start(
        app.window.config.clone(),
        Arc::clone(&app.queue_service),
        &app.agent_profile,
        app.window.log.clone(),
        Arc::new(move || ctx.request_repaint()),
    )
    .unwrap();
    session.service().activate(false);
    app.agent_session = Some(session);
    app.window.agent_access.enabled = true;
    app.set_agent_library_edit_permission(true);
    assert!(app.window.agent_access.library_edits);
    token
}

fn set_rating(app: &DesktopApp, token: &str, page_id: i64, rating: Option<u8>) {
    let args = json!({"page_id":page_id,"rating":rating});
    let response = transport::call(
        &app.agent_profile,
        token,
        "archivesift_set_page_rating",
        args.clone(),
    )
    .unwrap();
    assert_eq!(response.result, Some(args));
}

fn settled(app: &mut DesktopApp, context: &egui::Context) -> egui::FullOutput {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let output = render(app, context, SIZE, Vec::new());
        if !app.window.running
            && rendered_text(&output)
                .iter()
                .any(|(label, _)| label == "Results (3)")
        {
            return output;
        }
        assert!(Instant::now() < deadline, "image search did not settle");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn assert_gallery_ratings(output: &egui::FullOutput, first: &str, filled: usize) {
    let text = rendered_text(output);
    let first_title = text
        .iter()
        .filter(|(label, _)| label == "Rating target" || label == "Other gallery")
        .min_by(|(_, a), (_, b)| a.min.x.total_cmp(&b.min.x))
        .unwrap();
    assert_eq!(first_title.0, first);
    assert_eq!(
        text.iter()
            .filter(|(label, _)| label == "Rating target")
            .count(),
        2
    );
    assert_eq!(
        text.iter().filter(|(label, _)| label == "★").count(),
        filled
    );
}

#[test]
fn agent_ratings_reorder_open_galleries_ignore_delayed_results_and_reload_after_overflow() {
    let (mut app, _root, context) = test_app(true);
    let db = Database::new(&app.window.config.database_path);
    db.initialize().unwrap();
    let target = gallery(&db, "Rating target", 2);
    let other = gallery(&db, "Other gallery", 1);
    SearchService::new(db.clone())
        .set_page_rating(other, Some(3))
        .unwrap();
    let token = connect(&mut app, &context);

    let output = render(&mut app, &context, SIZE, Vec::new());
    let output = click_label(&mut app, &context, &output, "Search");
    let output = click_label(&mut app, &context, &output, "Newest");
    let output = click_label(&mut app, &context, &output, "Highest rating");
    let _ = click_label(&mut app, &context, &output, "Apply filters");
    assert_gallery_ratings(&settled(&mut app, &context), "Other gallery", 3);

    let SearchRefresh::Query(query) = app.window.search_refresh() else {
        panic!("expected image search")
    };
    assert_eq!(query.rating.sort, crate::models::RatingSort::Highest);
    let mut stale = SearchService::new(db.clone())
        .search_images_page(&query, None, 120)
        .unwrap();
    Arc::make_mut(&mut stale.items[0].page).title = "Delayed old result".into();
    let old_seq = app.window.search_seq;
    let old_search = QueryCancellation::default();
    app.search_cancellation = Some((old_seq, old_search.clone()));
    app.window.running = true;
    assert!(app
        .state_tx
        .send(WorkerState::SearchFinished {
            seq: old_seq,
            append: false,
            result: Ok(stale),
        })
        .is_ok());

    set_rating(&app, &token, target, Some(5));
    let updated = settled(&mut app, &context);
    assert!(old_search.is_cancelled());
    assert!(app.window.search_seq > old_seq);
    assert!(!rendered_text(&updated)
        .iter()
        .any(|(label, _)| label == "Delayed old result"));
    assert_gallery_ratings(&updated, "Rating target", 13);

    // Keep the frame loop idle while enough distinct commits accumulate to overflow.
    set_rating(&app, &token, target, None);
    for index in 0..70 {
        let page = gallery(&db, &format!("Overflow fixture {index}"), 0);
        set_rating(&app, &token, page, Some(1));
    }
    let reloaded = settled(&mut app, &context);
    assert_gallery_ratings(&reloaded, "Other gallery", 3);
}

#[test]
fn agent_library_switch_drops_queued_edits_for_matching_ids_in_another_library() {
    let (mut app, root, context) = test_app(true);
    let original = Database::new(&app.window.config.database_path);
    original.initialize().unwrap();
    let old_page = gallery(&original, "Original gallery", 1);
    let token = connect(&mut app, &context);
    let old = Arc::clone(app.agent_session.as_ref().unwrap().service());
    set_rating(&app, &token, old_page, Some(5));

    let mut settings = app.window.config.clone();
    settings.database_path = root.path().join("other.sqlite3").to_string_lossy().into();
    let other = Database::new(&settings.database_path);
    other.initialize().unwrap();
    let new_page = gallery(&other, "New gallery", 1);
    assert_eq!(new_page, old_page);
    app.finish_storage_settings(Ok(settings));
    app.poll_agent_access();
    assert!(!old.allow_library_edits());
    assert!(app.agent_session.is_none());
    assert_eq!(
        transport::call(
            &app.agent_profile,
            &token,
            "archivesift_set_page_rating",
            json!({"page_id":new_page,"rating":2})
        )
        .unwrap_err(),
        AgentError::NotRunning,
    );
    assert_eq!(
        original.search_images(&SearchQuery::default()).unwrap()[0]
            .page
            .rating,
        Some(5)
    );
    assert_eq!(
        other.search_images(&SearchQuery::default()).unwrap()[0]
            .page
            .rating,
        None
    );
    let replacement = connect(&mut app, &context);
    let current = Arc::clone(app.agent_session.as_ref().unwrap().service());
    assert_ne!(replacement.as_str(), token.as_str());
    app.set_agent_library_edit_permission(false);
    let denied = transport::call(
        &app.agent_profile,
        &replacement,
        "archivesift_set_page_rating",
        json!({"page_id":new_page,"rating":2}),
    )
    .unwrap();
    assert_eq!(denied.error, Some(AgentError::PermissionDenied));
    assert!(!current.allow_library_edits());
    assert_eq!(denied.result, None::<Value>);
}
