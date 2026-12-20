//! The hub stays optional (V3 concept section 3.8, S38): a library without `[hub] url`
//! serves every page of the library and of the admin group, the reader, search, notes
//! and the export, and its background round runs, while no hub client makes a single
//! call. Kept in a test binary of its own: the count of calls is per process.

mod common;

use axum::http::StatusCode;
use common::hub::Lib;
use shelfgauge::logging::LogFormat;

#[tokio::test]
async fn a_library_without_a_hub_works_and_makes_no_network_call() {
    let lib = Lib::new("", "Home");
    let capture = common::Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch(
        "shelfgauge=debug",
        LogFormat::Text,
        false,
    ));
    let book = lib.book("book.txt");

    // Notes and a reading position, as the reader writes them.
    let mark = lib
        .json(
            &format!("/book/{book}/annotations"),
            serde_json::json!({ "block": "b2" }),
        )
        .await;
    assert_eq!(mark.status, StatusCode::CREATED, "{}", mark.body);
    let position = lib
        .json(
            &format!("/book/{book}/position"),
            serde_json::json!({ "block": "b3" }),
        )
        .await;
    assert_eq!(position.status, StatusCode::NO_CONTENT, "{}", position.body);

    let pages = [
        "/".to_owned(),
        "/authors".to_owned(),
        "/folder".to_owned(),
        format!("/book/{book}"),
        format!("/book/{book}/read"),
        format!("/book/{book}/find?q=the"),
        format!("/book/{book}/annotations"),
        format!("/book/{book}/hub"),
        "/search?q=the".to_owned(),
        "/errors".to_owned(),
        "/stats".to_owned(),
        "/books?format=txt".to_owned(),
        "/duplicates".to_owned(),
        "/scan/status".to_owned(),
        "/sidebar/authors".to_owned(),
        "/sidebar/folder".to_owned(),
        "/profiles".to_owned(),
        "/profile".to_owned(),
        "/profile/devices".to_owned(),
        "/showcase".to_owned(),
        "/explore".to_owned(),
        "/settings".to_owned(),
        "/settings/server".to_owned(),
        "/settings/hub".to_owned(),
        "/settings/readers".to_owned(),
        "/settings/auto-letters".to_owned(),
        "/dashboard".to_owned(),
        "/dashboard/hub".to_owned(),
        "/dashboard/readers".to_owned(),
        "/dashboard/letters".to_owned(),
        "/dashboard/log".to_owned(),
        "/settings/profiles".to_owned(),
    ];
    for page in &pages {
        let reply = lib.get(page).await;
        assert!(
            reply.status == StatusCode::OK || reply.status.is_redirection(),
            "{page}: {} {}",
            reply.status,
            reply.body
        );
    }
    let export = lib.post("/dashboard/export", &[]).await;
    assert!(
        export.status.is_success() || export.status.is_redirection(),
        "{} {}",
        export.status,
        export.body
    );
    let exported = std::fs::read_dir(lib.library.annotations_dir())
        .unwrap()
        .count();
    assert!(exported > 0, "the export wrote nothing");

    // The background round finds no hub and does nothing.
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);

    assert_eq!(shelfgauge::hub_client::calls_made(), 0);
    let log = capture.text();
    assert!(
        !log.lines().any(|l| l.contains("shelfgauge::hub_client")),
        "{log}"
    );
}

#[tokio::test]
async fn settings_make_a_copy_of_the_library_beside_its_folder() {
    let lib = Lib::new("", "Home");
    let page = lib.get("/settings/server").await;
    assert!(
        page.body.contains("Make a copy of the library"),
        "{}",
        page.body
    );
    let reply = lib.post("/settings/copy", &[]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(reply.body.contains("The copy is made: "), "{}", reply.body);
    let parent = lib.root().parent().unwrap();
    let folder = lib
        .root()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let made: Vec<_> = std::fs::read_dir(parent)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!("shelfgauge-{}-", folder.replace('.', "_")))
        })
        .collect();
    assert_eq!(made.len(), 1, "{made:?}");
    let copy = shelfgauge::copy::check(&made[0]);
    std::fs::remove_file(&made[0]).unwrap();
    let names: Vec<_> = copy.unwrap().entries.into_iter().map(|(n, _)| n).collect();
    for name in [".shelfgauge/library.db", ".shelfgauge/userdata.sqlite"] {
        assert!(names.iter().any(|n| n == name), "{name} in {names:?}");
    }
    assert!(
        !names.iter().any(|n| n.starts_with(".shelfgauge/covers/")),
        "{names:?}"
    );
    assert_eq!(shelfgauge::hub_client::calls_made(), 0);
}

#[tokio::test]
async fn a_library_once_on_a_hub_calls_nothing_while_its_address_is_out_of_the_config() {
    // Registered once, then `[hub] url` taken out of config.toml by hand.
    let lib = Lib::new("", "Home");
    lib.userdata
        .lock()
        .execute(
            "INSERT INTO hub_library (id, hub_url, library_id, handle, token, created_at)
             VALUES (1, 'http://127.0.0.1:1/', zeroblob(16), 'home', 'token', 0)",
            [],
        )
        .unwrap();
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let book = lib.book("book.txt");
    let mark = lib
        .json(
            &format!("/book/{book}/annotations"),
            serde_json::json!({ "block": "b2" }),
        )
        .await;
    assert_eq!(mark.status, StatusCode::CREATED, "{}", mark.body);
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert_eq!(shelfgauge::hub_client::calls_made(), 0);
}
