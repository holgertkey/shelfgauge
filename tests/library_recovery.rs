//! The library's recovery code end to end (V3 Phase 48.1, concept section 3.7, S36):
//! a library on a real hub makes its code on Settings → Hub, its vault follows its
//! changes, a fresh library starts a restore that the old one sees on every admin page
//! and can cancel, and a restore without a delay brings the library back with its id,
//! handle, accounts and keys and a new token, the old token refused.

mod common;

use axum::http::{Method, StatusCode};
use common::hub::{Lib, TestHub};
use shelfgauge::hub_client::store as hub_store;
use shelfgauge::hub_client::{library_keys, vault};
use shelfgauge::profiles::ProfileId;

/// The code a page shows once.
fn shown_code(body: &str) -> String {
    let start = body
        .find("<code class=\"recovery-code\">")
        .unwrap_or_else(|| panic!("no code shown: {body}"))
        + "<code class=\"recovery-code\">".len();
    body[start..].split('<').next().unwrap().to_owned()
}

/// Makes the library's recovery code on Settings → Hub.
async fn make_code(lib: &Lib) -> String {
    let reply = lib.post("/settings/hub", &[("action", "make_code")]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(reply.body.contains("shown only"), "{}", reply.body);
    assert!(
        reply
            .body
            .contains("download=\"shelfgauge-home-recovery-code.txt\"")
    );
    shown_code(&reply.body)
}

/// The vault's state on the hub, as the library's token reads it.
async fn vault_state(hub: &TestHub, lib: &Lib) -> serde_json::Value {
    let token = lib.hub_library().token.as_str().to_owned();
    let (status, body) = hub
        .api(Method::GET, "library/vault", Some(&token), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// A fresh library that starts restoring `home` from `hub` with `code`.
async fn start_restore(hub: &TestHub, code: &str) -> (Lib, common::hub::Reply) {
    let fresh = Lib::new("", "Restored");
    std::fs::write(fresh.library.config_path(), "# Mine.\n").unwrap();
    let page = fresh.get("/settings/hub").await;
    assert!(
        page.body
            .contains("Restore a library from its recovery code"),
        "{}",
        page.body
    );
    let rev = shelfgauge::config::edit::file_hash(b"# Mine.\n");
    let reply = fresh
        .post(
            "/settings/hub",
            &[
                ("action", "restore_start"),
                ("rev", &rev),
                ("hub_url", &hub.url),
                ("handle", "home"),
                ("code", code),
            ],
        )
        .await;
    (fresh, reply)
}

#[tokio::test]
async fn the_code_is_made_once_and_the_vault_follows_the_library() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let page = lib.get("/settings/hub").await;
    assert!(
        page.body.contains("The library has no recovery code yet"),
        "{}",
        page.body
    );
    assert!(vault_state(&hub, &lib).await["vault"].is_null());
    let code = make_code(&lib).await;
    assert_eq!(code.len(), 26 + 6, "{code}");
    let state = vault_state(&hub, &lib).await;
    assert_eq!(state["vault"]["rev"], 1, "{state}");
    // Never kept here: only the vault key.
    let page = lib.get("/settings/hub").await;
    assert!(!page.body.contains(&code), "the code is shown only once");
    assert!(
        page.body.contains("has a recovery code since"),
        "{}",
        page.body
    );
    // The first round makes the library's key pairs: a change, uploaded. A round with
    // nothing changed uploads nothing; a change is uploaded.
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let rev = vault_state(&hub, &lib).await["vault"]["rev"]
        .as_i64()
        .unwrap();
    assert_eq!(rev, 2, "the key pairs went into the vault");
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert_eq!(vault_state(&hub, &lib).await["vault"]["rev"], rev);
    lib.sql(
        "INSERT INTO showcase_folders (kind, path, inner, marked_at) VALUES ('dir', 'x', '', 1)",
    );
    // Until the round uploads it, the page says the vault on the hub is behind; a
    // refused upload says why.
    let page = lib.get("/settings/hub").await;
    assert!(
        page.body.contains("it goes up with the next sync"),
        "{}",
        page.body
    );
    lib.sql("UPDATE hub_vault SET error = 'the hub takes no vault this large'");
    let page = lib.get("/settings/hub").await;
    assert!(
        page.body
            .contains("the hub refused the last upload (the hub takes no vault this large)"),
        "{}",
        page.body
    );
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert_eq!(vault_state(&hub, &lib).await["vault"]["rev"], rev + 1);
    let page = lib.get("/settings/hub").await;
    assert!(
        !page.body.contains("is behind this library"),
        "{}",
        page.body
    );
    // A new code: the old one opens nothing any more.
    let newer = make_code(&lib).await;
    assert_ne!(newer, code);
    let (_fresh, reply) = start_restore(&hub, &code).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        reply
            .body
            .contains("knows no library with this handle and code"),
        "{}",
        reply.body
    );
}

#[tokio::test]
async fn a_restore_waits_and_the_running_library_cancels_it() {
    let hub = TestHub::start_with(|c| c.libraries.recovery_delay_hours = 72).await;
    let lib = Lib::registered(&hub).await;
    let code = make_code(&lib).await;
    let (fresh, reply) = start_restore(&hub, &code).await;
    assert_eq!(
        reply.location(),
        "/settings/hub?done=restore_started",
        "{}",
        reply.body
    );
    let page = fresh.get("/settings/hub?done=restore_started").await;
    assert!(
        page.body.contains("Restoring <code>@home</code>"),
        "{}",
        page.body
    );
    // Too early: the hub says when.
    let early = fresh
        .post(
            "/settings/hub",
            &[("action", "restore_finish"), ("code", &code)],
        )
        .await;
    assert_eq!(early.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(early.body.contains("come back then"), "{}", early.body);
    // The running library learns it at its round and shows it on every admin page.
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let home = lib.get("/").await;
    assert!(
        home.body
            .contains("Someone started to restore this library"),
        "{}",
        home.body
    );
    let cancelled = lib
        .post("/settings/hub", &[("action", "cancel_restore")])
        .await;
    assert_eq!(cancelled.location(), "/settings/hub?done=restore_cancelled");
    let home = lib.get("/").await;
    assert!(!home.body.contains("Someone started to restore"));
    // The fresh library is told, and forgets its restore.
    let refused = fresh
        .post(
            "/settings/hub",
            &[("action", "restore_finish"), ("code", &code)],
        )
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        refused.body.contains("no longer waiting"),
        "{}",
        refused.body
    );
    assert!(
        vault::pending_restore(&fresh.userdata.lock())
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_restored_library_is_the_same_library_with_a_new_token() {
    let hub = TestHub::start_with(|c| c.libraries.recovery_delay_hours = 0).await;
    let lib = Lib::registered(&hub).await;
    // A member with a book from the library, before the loss.
    let book = lib.book("book.txt");
    assert_eq!(lib.publish(book).await, "published");
    let publication = lib.shelf()[0].publication.unwrap().to_string();
    let (grandma, secret, one_time) = lib.invite_someone(&hub, "Grandma").await;
    let member = hub.redeem(&secret, &one_time, "grandma").await;
    lib.sync().await;
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let keypairs = "SELECT hex(seal) || hex(mail) || hex(signing) FROM hub_library_keypairs \
                    ORDER BY generation DESC LIMIT 1";
    let old_keypair: String = lib.value(keypairs);
    let old = lib.hub_library();
    let code = make_code(&lib).await;
    let (fresh, reply) = start_restore(&hub, &code).await;
    assert_eq!(
        reply.location(),
        "/settings/hub?done=restored",
        "{}",
        reply.body
    );
    let restored = fresh.hub_library();
    assert_eq!(restored.library_id, old.library_id);
    assert_eq!(restored.handle, "home");
    assert_ne!(restored.token.as_str(), old.token.as_str());
    let owner = fresh.account().unwrap();
    assert_eq!(owner.account, lib.account().unwrap().account);
    assert_eq!(owner.key, lib.account().unwrap().key);
    assert!(owner.personal.is_none());
    assert_eq!(
        hub_store::current_library_key(&fresh.userdata.lock()).unwrap(),
        hub_store::current_library_key(&lib.userdata.lock()).unwrap()
    );
    // The old token is refused, the new one works.
    let (status, _) = hub
        .api(Method::GET, "library/vault", Some(old.token.as_str()), None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(vault_state(&hub, &fresh).await["vault"].is_object());
    // The member, their book and the key pairs came back as they were.
    let account = fresh.account_of(ProfileId(grandma)).unwrap();
    assert_eq!(account.account.unwrap().to_string(), member.account);
    assert_eq!(
        fresh.shelf()[0].publication.unwrap().to_string(),
        publication
    );
    assert_eq!(fresh.value::<String>(keypairs), old_keypair);
    // The owner's notes wait for the owner's own key; no password meanwhile.
    let page = fresh.get("/settings/hub?done=restored").await;
    assert!(
        page.body.contains("Your notes after the restore"),
        "{}",
        page.body
    );
    // Starting anew waits for the first sync of the owner's account since the
    // restore: before it the generations on the hub are not known.
    let early = fresh
        .post(
            "/settings/hub",
            &[("action", "owner_anew"), ("confirm", "anew")],
        )
        .await;
    assert!(
        early.body.contains("has not read your account"),
        "{} {}",
        early.status,
        early.body
    );
    assert!(vault::owner_key_missing(&fresh.userdata.lock()).unwrap());
    // Pairing the owner's phone is refused meanwhile: it would never get the key.
    let pair = fresh.post("/profile/devices", &[("action", "pair")]).await;
    assert!(
        pair.body.contains("before you set a password or pair"),
        "{}",
        pair.body
    );
    assert!(shelfgauge::web::hub_sync::round_once(&fresh.state).await);
    assert!(fresh.account().unwrap().personal.is_none());
    // The restored library publishes the same keys: nothing differs for readers who
    // pinned them, and the member's device still reads the book.
    assert!(!library_keys::keys_differ(&fresh.userdata.lock()).unwrap());
    assert_eq!(fresh.value::<String>(keypairs), old_keypair);
    let (status, _) = hub.blob(&member.token, &publication, "manifest").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = hub
        .api(
            Method::POST,
            "sync",
            Some(&member.token),
            Some(serde_json::json!({ "records": [] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let anew = fresh
        .post("/settings/hub", &[("action", "owner_anew")])
        .await;
    assert_eq!(anew.status, StatusCode::UNPROCESSABLE_ENTITY);
    let anew = fresh
        .post(
            "/settings/hub",
            &[("action", "owner_anew"), ("confirm", "anew")],
        )
        .await;
    assert_eq!(anew.location(), "/settings/hub?done=owner_anew");
    assert!(!vault::owner_key_missing(&fresh.userdata.lock()).unwrap());
    assert!(fresh.account().unwrap().personal.is_some());
    // The vault's code still opens it: the restored library keeps it current.
    assert!(shelfgauge::web::hub_sync::round_once(&fresh.state).await);
    assert!(vault::stored(&fresh.userdata.lock()).unwrap().is_some());
}
