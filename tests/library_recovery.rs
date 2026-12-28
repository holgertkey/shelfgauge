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
    start_restore_as(hub, "home", code).await
}

/// A fresh library that starts restoring the library typed as `handle` from `hub`.
async fn start_restore_as(hub: &TestHub, handle: &str, code: &str) -> (Lib, common::hub::Reply) {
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
                ("handle", handle),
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
async fn a_restore_takes_the_handle_with_a_leading_mark() {
    let hub = TestHub::start_with(|c| c.libraries.recovery_delay_hours = 72).await;
    let lib = Lib::registered(&hub).await;
    let code = make_code(&lib).await;
    let (fresh, reply) = start_restore_as(&hub, " @Home ", &code).await;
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
    let home = lib.get("/bookshelf").await;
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
    let home = lib.get("/bookshelf").await;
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
    // Nobody's notes come back with the library (V3 Phase 53.4): the first admin is
    // asked to sign in on this computer again, and nothing personal is made meanwhile.
    let page = fresh.get("/settings/hub?done=restored").await;
    assert!(
        page.body
            .contains("Nobody&#39;s notes are kept on this computer"),
        "{}",
        page.body
    );
    let devices = fresh.get("/profile/devices").await;
    assert!(
        devices.body.contains("Sign in to the hub on this computer"),
        "{}",
        devices.body
    );
    let pair = fresh.post("/profile/devices", &[("action", "pair")]).await;
    assert_eq!(pair.status, StatusCode::FORBIDDEN);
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
    // A pairing link from another device of the account (here the old computer)
    // makes the new computer a device of it, with the same personal key.
    let link = lib.post("/profile/devices", &[("action", "pair")]).await;
    let (secret, one_time) = common::hub::pairing_link(&link.body, &hub.url);
    let link = format!("{}/pair#{secret}.{one_time}", hub.url);
    let signed = fresh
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
    let first = fresh.account().unwrap();
    assert!(first.on_this_computer && first.device.is_some());
    assert_eq!(first.personal, lib.account().unwrap().personal);
    let log = shelfgauge::profiles::admin_log::recent(&fresh.userdata.lock(), 10).unwrap();
    assert!(
        log.iter()
            .any(|e| e.act == shelfgauge::profiles::admin_log::Act::DeviceHereOn.as_str()),
        "{log:?}"
    );
    // The vault's code still opens it: the restored library keeps it current.
    assert!(shelfgauge::web::hub_sync::round_once(&fresh.state).await);
    assert!(vault::stored(&fresh.userdata.lock()).unwrap().is_some());
}

/// Runs the binary with `args` (and `input` on standard input) off the runtime, which
/// serves the hub meanwhile: stdout and stderr together, and whether it succeeded.
async fn shelfgauge(args: Vec<String>, input: &str) -> (bool, String) {
    let input = input.to_owned();
    tokio::task::spawn_blocking(move || {
        use std::io::Write as _;
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_shelfgauge"))
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    })
    .await
    .unwrap()
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

/// `shelfgauge recovery` does on the command line what Settings → Hub does: the code
/// (printed once), the status with a restore someone started, Cancel, and a restore
/// into a new folder that waits for the hub's delay and is finished by the same
/// command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_command_line_makes_the_code_and_restores_the_library() {
    let hub = TestHub::start().await;
    let lib = Lib::registered(&hub).await;
    let dir = lib.library.root().display().to_string();
    let (ok, out) = shelfgauge(args(&["recovery", "status", &dir]), "").await;
    assert!(ok, "{out}");
    assert!(out.contains("no recovery code yet"), "{out}");
    let (ok, out) = shelfgauge(args(&["recovery", "code", &dir]), "n\n").await;
    assert!(ok && !out.contains("Make a new code?"), "{out}");
    let code: String = out
        .lines()
        .map(str::trim)
        .find(|l| l.len() == 26 + 6 && l.chars().filter(|c| *c == '-').count() == 6)
        .unwrap_or_else(|| panic!("the code in {out}"))
        .to_owned();
    assert_eq!(vault_state(&hub, &lib).await["vault"]["rev"], 1);
    // A second code is asked about; no means nothing changes.
    let (ok, out) = shelfgauge(args(&["recovery", "code", &dir]), "n\n").await;
    assert!(ok && out.contains("Nothing was changed"), "{out}");
    let (_, out) = shelfgauge(args(&["recovery", "status", &dir]), "").await;
    assert!(out.contains("has a recovery code since"), "{out}");
    assert!(out.contains("No restore of this library waits"), "{out}");

    // A restore into a new folder waits for the hub's delay.
    let target = tempfile::tempdir().unwrap();
    let new_dir = target.path().display().to_string();
    let restore = args(&["recovery", "restore", &hub.url, "home", &new_dir]);
    let (ok, out) = shelfgauge(restore.clone(), &format!("{code}\n")).await;
    assert!(ok && out.contains("Started the restore of @home"), "{out}");
    let config = std::fs::read_to_string(format!("{new_dir}/.shelfgauge/config.toml")).unwrap();
    assert!(config.contains(&hub.url), "{config}");
    let (_, out) = shelfgauge(restore.clone(), &format!("{code}\n")).await;
    assert!(out.contains("the hub hands the library out at"), "{out}");
    // The running library sees it and cancels it; the restore is then forgotten there.
    let (_, out) = shelfgauge(args(&["recovery", "status", &dir]), "").await;
    assert!(
        out.contains("Someone started restoring this library"),
        "{out}"
    );
    let (ok, out) = shelfgauge(args(&["recovery", "cancel", &dir]), "").await;
    assert!(ok && out.contains("Cancelled the restore"), "{out}");
    let (ok, out) = shelfgauge(restore.clone(), &format!("{code}\n")).await;
    assert!(!ok && out.contains("no longer waiting on the hub"), "{out}");
    let (_, out) = shelfgauge(args(&["recovery", "forget", &new_dir]), "").await;
    assert!(out.contains("No restore waits here"), "{out}");
    // A wrong code is refused like an unknown handle.
    let (ok, out) = shelfgauge(restore.clone(), "0000-0000-0000-0000-0000-0000-00\n").await;
    assert!(!ok, "{out}");
}

/// Without a delay the command finishes the restore at once: the same library id
/// and handle with a new token, in a library that was not there before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_command_line_restores_at_once_without_a_delay() {
    let hub = TestHub::start_with(|c| c.libraries.recovery_delay_hours = 0).await;
    let lib = Lib::registered(&hub).await;
    let old = lib.hub_library();
    let dir = lib.library.root().display().to_string();
    let (ok, out) = shelfgauge(args(&["recovery", "code", &dir, "--yes"]), "").await;
    assert!(ok, "{out}");
    let code = out
        .lines()
        .map(str::trim)
        .find(|l| l.len() == 26 + 6)
        .unwrap()
        .to_owned();
    let target = tempfile::tempdir().unwrap();
    let new_dir = target.path().to_path_buf();
    let (ok, out) = shelfgauge(
        args(&[
            "recovery",
            "restore",
            &hub.url,
            "home",
            &new_dir.display().to_string(),
        ]),
        &format!("{code}\n"),
    )
    .await;
    assert!(ok && out.contains("Restored the library"), "{out}");
    let userdata = shelfgauge::annotations::store::UserData::open(
        &new_dir.join(".shelfgauge/userdata.sqlite"),
    )
    .unwrap();
    let restored = hub_store::library(&userdata.lock()).unwrap().unwrap();
    assert_eq!(restored.library_id, old.library_id);
    assert_eq!(restored.handle, "home");
    assert_ne!(restored.token.as_str(), old.token.as_str());
    // Restoring again into it is refused: it is not fresh any more.
    let (ok, out) = shelfgauge(
        args(&[
            "recovery",
            "restore",
            &hub.url,
            "home",
            &new_dir.display().to_string(),
        ]),
        &format!("{code}\n"),
    )
    .await;
    assert!(!ok && out.contains("restore into a fresh library"), "{out}");
}

/// Whether a restore waits is the hub's to say, not this computer's clock: with a clock
/// behind the hub's a restore without a delay still finishes at once, and with one far
/// ahead a restore with a delay still waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_clock_does_not_decide_whether_a_restore_waits() {
    use shelfgauge::hub_client::{HubClient, HubUrl};
    for (delay, clock, waits) in [(0, -3600, false), (72, 100 * 3600, true)] {
        let hub = TestHub::start_with(|c| c.libraries.recovery_delay_hours = delay).await;
        let lib = Lib::registered(&hub).await;
        let code = make_code(&lib).await;
        let url = hub.url.clone();
        let started = tokio::task::spawn_blocking(move || {
            let target = tempfile::tempdir().unwrap();
            let userdata = shelfgauge::annotations::store::UserData::open(
                &target.path().join("userdata.sqlite"),
            )
            .unwrap();
            let client = HubClient::new(HubUrl::parse(&url).unwrap());
            let code = shelfgauge_core::recovery::RecoveryCode::parse(&code).unwrap();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            let started = vault::start_restore(&userdata, &client, "home", &code, now + clock);
            let kept = vault::pending_restore(&userdata.lock()).unwrap();
            (started.unwrap(), kept.is_some())
        })
        .await
        .unwrap();
        if waits {
            assert!(
                matches!(started, (vault::Started::Waiting(_), true)),
                "{started:?}"
            );
        } else {
            assert_eq!(started, (vault::Started::Restored, false));
        }
    }
}
