//! "This computer is my device" on My profile → Phone and devices (V3 Phase 53.4,
//! concept section 3.8, decision 19): a person signs in to their hub account on the
//! library's computer with their hub password or a pairing link from **Add a device**,
//! and while they do, this computer is one of their devices: it holds their personal
//! key and a device token, pairs their phone, lists and removes their devices, changes
//! their name, password and recovery code. Nobody else's key is kept here.
//!
//! Everything here is blocking HTTP and Argon2id: call it on a blocking thread.
//! Passwords, keys and codes are never logged.

use shelfgauge_core::keys::{KeySlots, PERSONAL_SLOT};
use shelfgauge_core::password;
use shelfgauge_core::recovery::{CODE_RANDOM_LEN, RecoveryCode};

use crate::hub::Secret;
use crate::hub_client::keys::{self, AccountKey, PersonalKey};
use crate::hub_client::store::{HubAccount, HubLibrary};
use crate::hub_client::{ClientError, HubClient, PasswordUpload, SignedIn};

/// A refusal for the person, in words.
pub(crate) type Refused = String;

/// The account's keys as the hub's copy holds them, opened with the current password.
pub(crate) struct Opened {
    /// The current password's login key; `None`: the account has no password.
    pub(crate) login_key: Option<[u8; 32]>,
    /// The account's key slots (the hub's, with this computer's personal key added).
    pub(crate) slots: KeySlots,
    /// The bundle's revision and its recovery copy's (0 without a password).
    pub(crate) rev: (i64, i64),
}

/// What a wrong password says.
const WRONG_PASSWORD: &str = "That is not your hub password.";

/// What a missing password says.
const ASK_PASSWORD: &str = "Your account has a hub password: enter it to do this.";

/// The generations of the personal key in `slots`.
fn generations(slots: &KeySlots) -> Vec<u32> {
    (slots.slots().iter())
        .filter(|s| s.kind == PERSONAL_SLOT)
        .map(|s| s.key_id)
        .collect()
}

/// The newest personal key in `slots`.
fn newest(slots: &KeySlots) -> Option<PersonalKey> {
    slots.newest_personal().map(|(key_id, key)| PersonalKey {
        key_id,
        key: AccountKey::new(*key),
    })
}

/// Reads the account's keys on the hub with the device `token` and opens them with
/// `password` (asked only when the account has one); without a password the keys
/// this computer holds stand for them.
pub(crate) fn open_current(
    client: &HubClient,
    token: &Secret,
    account: &HubAccount,
    password: &str,
) -> Result<Opened, Refused> {
    let mut held = keys::slots(&account.key, account.personal.as_ref());
    let bundle = match client.bundle(token) {
        Ok(bundle) => bundle,
        Err(ClientError::Hub { status: 404, .. }) => {
            return Ok(Opened {
                login_key: None,
                slots: held,
                rev: (0, 0),
            });
        }
        Err(e) => return Err(e.user_text()),
    };
    if password.is_empty() {
        return Err(ASK_PASSWORD.to_owned());
    }
    let p = &bundle.prelogin;
    let derived = password::derive(password, &p.salt, p.memory_kib, p.iterations)
        .map_err(|_| WRONG_PASSWORD.to_owned())?;
    let mut slots = keys::open_slots(
        &AccountKey::new(derived.wrapping_key),
        keys::BUNDLE_KIND,
        &bundle.sealed,
    )
    .ok_or_else(|| WRONG_PASSWORD.to_owned())?;
    if slots.account() != account.key.as_bytes() {
        return Err("The hub holds other keys for this account.".to_owned());
    }
    if let Some((key_id, key)) = held.newest_personal() {
        slots.add_personal(key_id, *key);
    }
    held = slots;
    Ok(Opened {
        login_key: Some(derived.login_key),
        slots: held,
        rev: (bundle.rev, bundle.recovery_rev),
    })
}

/// The Argon2id parameters for a new password on the hub: its own, never weaker than
/// the built-in minimum.
fn parameters(client: &HubClient) -> Result<(u32, u32), Refused> {
    let info = client.info().map_err(|e| e.user_text())?;
    Ok(info
        .passwords
        .map_or((password::MIN_MEMORY_KIB, password::MIN_ITERATIONS), |p| {
            (
                p.memory_kib.max(password::MIN_MEMORY_KIB),
                p.iterations.max(password::MIN_ITERATIONS),
            )
        }))
}

/// A new password's keys and its bundle of `slots`, handed to `send`.
fn with_new_password<T>(
    client: &HubClient,
    new: &str,
    slots: &KeySlots,
    send: impl FnOnce(&PasswordUpload<'_>) -> Result<T, ClientError>,
) -> Result<T, Refused> {
    let (memory_kib, iterations) = parameters(client)?;
    let mut salt = [0u8; password::SALT_LEN];
    getrandom::fill(&mut salt).map_err(|e| e.to_string())?;
    let derived =
        password::derive(new, &salt, memory_kib, iterations).map_err(|e| e.to_string())?;
    let bundle = keys::seal_slots(
        &AccountKey::new(derived.wrapping_key),
        keys::BUNDLE_KIND,
        slots,
    )
    .map_err(|e| e.to_string())?;
    let generations = generations(slots);
    send(&PasswordUpload {
        login_key: &derived.login_key,
        salt: &salt,
        memory_kib,
        iterations,
        bundle: &bundle,
        generations: &generations,
    })
    .map_err(|e| e.user_text())
}

/// Checks a new password and its repetition.
pub(crate) fn check_new(new: &str, repeat: &str) -> Result<(), Refused> {
    if new.chars().count() < password::MIN_PASSWORD_CHARS {
        return Err(format!(
            "Use at least {} characters; a few words are easy to remember.",
            password::MIN_PASSWORD_CHARS
        ));
    }
    if new != repeat {
        return Err("The two passwords differ.".to_owned());
    }
    Ok(())
}

/// The account's address for a sign-in: `name.handle`.
fn sign_in_address(library: &HubLibrary, account: &HubAccount) -> Result<String, Refused> {
    let name = account
        .name
        .as_ref()
        .ok_or_else(|| "Your account has no name on the hub yet: sync first.".to_owned())?;
    Ok(format!("{name}.{}", library.handle))
}

/// Signs `account` in on this computer with its hub password: a new device of the
/// account, its personal key from the hub's copy of the keys (a fresh one added to
/// that copy if it has none yet). Answers the device and the key to keep.
pub(crate) fn sign_in(
    client: &HubClient,
    library: &HubLibrary,
    account: &HubAccount,
    password_text: &str,
    label: &str,
) -> Result<(SignedIn, PersonalKey), Refused> {
    let address = sign_in_address(library, account)?;
    let prelogin = client.prelogin(&address).map_err(|e| e.user_text())?;
    let derived = password::derive(
        password_text,
        &prelogin.salt,
        prelogin.memory_kib,
        prelogin.iterations,
    )
    .map_err(|_| WRONG_PASSWORD.to_owned())?;
    let device = match client.login(&address, &derived.login_key) {
        Ok(device) => device,
        Err(e) if e.code() == Some("invalid_login") => return Err(WRONG_PASSWORD.to_owned()),
        Err(e) => return Err(e.user_text()),
    };
    let done = (|| {
        let bundle = client.bundle(&device.token).map_err(|e| e.user_text())?;
        let mut slots = keys::open_slots(
            &AccountKey::new(derived.wrapping_key),
            keys::BUNDLE_KIND,
            &bundle.sealed,
        )
        .ok_or_else(|| WRONG_PASSWORD.to_owned())?;
        if slots.account() != account.key.as_bytes() {
            return Err("The hub holds other keys for this account.".to_owned());
        }
        let personal = match newest(&slots) {
            Some(personal) => personal,
            None => {
                // No device of the account made a personal key yet: this one does, and
                // the hub's copy gets it, so the other devices find it.
                let fresh = PersonalKey::generate().map_err(|e| e.to_string())?;
                slots.add_personal(fresh.key_id, *fresh.key.as_bytes());
                let resealed = keys::seal_slots(
                    &AccountKey::new(derived.wrapping_key),
                    keys::BUNDLE_KIND,
                    &slots,
                )
                .map_err(|e| e.to_string())?;
                let generations = generations(&slots);
                let upload = PasswordUpload {
                    login_key: &derived.login_key,
                    salt: &prelogin.salt,
                    memory_kib: prelogin.memory_kib,
                    iterations: prelogin.iterations,
                    bundle: &resealed,
                    generations: &generations,
                };
                client
                    .change_password(&device.token, &derived.login_key, &upload, bundle.rev)
                    .map_err(|e| e.user_text())?;
                fresh
            }
        };
        name_device(client, &device, &account.key, label);
        Ok(personal)
    })();
    match done {
        Ok(personal) => Ok((device, personal)),
        Err(text) => {
            // Not half signed in: the device just made goes.
            let _ = client.remove_device(&device.token, device.device, None);
            Err(text)
        }
    }
}

/// Signs `account` in on this computer with a pairing link from **Add a device**
/// (for an account without a password): the device, and the personal key the link
/// carried (`None` if the account had none yet).
pub(crate) fn pair(
    client: &HubClient,
    account: &HubAccount,
    link: &str,
    label: &str,
) -> Result<(SignedIn, Option<PersonalKey>), Refused> {
    const NOT_A_LINK: &str = "That is not a pairing link: copy the whole link Add a device \
                              shows on your phone.";
    let fragment = link.trim().rsplit_once('#').map(|(_, f)| f).unwrap_or("");
    let fragment = fragment.strip_prefix("pair=").unwrap_or(fragment);
    let (secret, one_time) = fragment.split_once('.').ok_or(NOT_A_LINK)?;
    let one_time =
        base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, one_time)
            .ok()
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
            .map(AccountKey::new)
            .ok_or(NOT_A_LINK)?;
    let (device, payload) = client
        .pair(&Secret::from_text(secret))
        .map_err(|e| e.user_text())?;
    let slots = keys::open_slots(&one_time, keys::PAIRING_KIND, &payload);
    match slots {
        Some(slots) if slots.account() == account.key.as_bytes() => {
            name_device(client, &device, &account.key, label);
            Ok((device, newest(&slots)))
        }
        _ => {
            let _ = client.remove_device(&device.token, device.device, None);
            Err("This pairing link is for another account.".to_owned())
        }
    }
}

/// Names this computer on the person's list of devices; a failure leaves it unnamed.
fn name_device(client: &HubClient, device: &SignedIn, key: &AccountKey, label: &str) {
    match keys::seal_device_name(key, label) {
        Ok(sealed) => {
            if let Err(e) = client.rename_device(&device.token, device.device, &sealed) {
                tracing::info!(error = %e, "cannot name this computer's device");
            }
        }
        Err(e) => tracing::info!(error = %e, "cannot name this computer's device"),
    }
}

/// A new password for the account of the device `token`: its first, or in place of
/// the current one (`current`, asked then).
pub(crate) fn set_password(
    client: &HubClient,
    token: &Secret,
    account: &HubAccount,
    current: &str,
    new: &str,
) -> Result<(), Refused> {
    let opened = open_current(client, token, account, current)?;
    with_new_password(client, new, &opened.slots, |upload| {
        match &opened.login_key {
            None => client.first_password(token, upload),
            Some(login_key) => client.change_password(token, login_key, upload, opened.rev.0),
        }
    })
}

/// A new recovery code of the account of the device `token`: the hub's copy of its
/// keys sealed under it (the old code opens nothing any more). Answers the code.
pub(crate) fn new_recovery_code(
    client: &HubClient,
    token: &Secret,
    account: &HubAccount,
    current: &str,
) -> Result<RecoveryCode, Refused> {
    let opened = open_current(client, token, account, current)?;
    let mut random = [0u8; CODE_RANDOM_LEN];
    getrandom::fill(&mut random).map_err(|e| e.to_string())?;
    let code = RecoveryCode::from_random(random);
    let mut nonce = [0u8; shelfgauge_core::publication::NONCE_LEN];
    getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
    let keys = code.keys();
    let sealed = keys.seal(&opened.slots, nonce);
    client
        .set_recovery(
            token,
            opened.login_key.as_ref(),
            &keys.login_key,
            &sealed,
            &generations(&opened.slots),
            opened.rev.1,
        )
        .map_err(|e| e.user_text())?;
    Ok(code)
}
