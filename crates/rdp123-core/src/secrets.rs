//! Password storage backed by the macOS Keychain.
//!
//! Secrets are keyed by `(SERVICE, account)` where `account` is a connection's
//! stable id. `set_generic_password` is create-or-update in one call.

use anyhow::{anyhow, Context, Result};
use security_framework::item::{ItemClass, ItemSearchOptions, Limit};
use security_framework::passwords::{
    delete_generic_password, get_generic_password, set_generic_password,
};
use zeroize::{Zeroize, Zeroizing};

const SERVICE: &str = "ch.asd123.rdp123";
const GATEWAY_SERVICE: &str = "ch.asd123.rdp123.rd-gateway";
#[cfg(not(test))]
const WORKSPACES: &str = "ch.asd123.rdp123.workspaces";
#[cfg(test)]
const WORKSPACES: &str = "ch.asd123.rdp123.test.workspaces";
/// Service name used by builds before the bundle-identifier change; entries
/// found under it are migrated on first read.
const LEGACY_SERVICE: &str = "ch.rdp123.app";

/// `errSecItemNotFound` from `<Security/SecBase.h>`: no matching Keychain item.
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

pub(crate) fn workspace_keys() -> Result<Vec<uuid::Uuid>> {
    let items = ItemSearchOptions::new()
        .class(ItemClass::generic_password())
        .service(WORKSPACES)
        .load_attributes(true)
        .limit(Limit::All)
        .search();
    match items {
        Ok(items) => items
            .iter()
            .map(|item| {
                let attributes = item.simplify_dict().context("Invalid Keychain item.")?;
                Ok(uuid::Uuid::parse_str(
                    attributes.get("acct").context("Missing account key.")?,
                )?)
            })
            .collect(),
        Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn workspace_data(key: uuid::Uuid) -> Result<Zeroizing<Vec<u8>>> {
    Ok(Zeroizing::new(get_generic_password(
        WORKSPACES,
        &key.to_string(),
    )?))
}

pub(crate) fn save_workspace(key: uuid::Uuid, bytes: &[u8]) -> Result<()> {
    Ok(set_generic_password(WORKSPACES, &key.to_string(), bytes)?)
}

pub(crate) fn delete_workspace(key: uuid::Uuid) -> Result<()> {
    delete_if_present(WORKSPACES, &key.to_string())
}

fn delete_if_present(service: &str, account: &str) -> Result<()> {
    match delete_generic_password(service, account) {
        Ok(()) => Ok(()),
        Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Restore the previous entries if either a later write or the profile save fails.
pub fn save_with_credentials<T>(
    pc: Option<(&str, &str)>,
    gateway: Option<(&str, &str)>,
    save: impl FnOnce() -> Result<T>,
) -> Result<T> {
    with_password(SERVICE, pc, || {
        with_password(GATEWAY_SERVICE, gateway, save)
    })
}

fn with_password<T>(
    service: &str,
    change: Option<(&str, &str)>,
    save: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let Some((account, password)) = change.filter(|(_, password)| !password.is_empty()) else {
        return save();
    };
    let previous = load_from_service(service, account)?.map(Zeroizing::new);
    set_generic_password(service, account, password.as_bytes())?;
    save().map_err(|error| {
        let rollback = match previous {
            Some(old) => set_generic_password(service, account, old.as_bytes()),
            None => delete_generic_password(service, account),
        };
        match rollback {
            Ok(()) => error,
            Err(reason) => error.context(format!("Could not undo Keychain change: {reason}")),
        }
    })
}

#[test]
#[ignore = "Uses temporary macOS Keychain entries"]
fn failed_profile_save_restores_both_credentials() {
    let id = uuid::Uuid::new_v4().to_string();
    store_password(&id, "before").unwrap();
    let result: Result<()> =
        save_with_credentials(Some((&id, "after")), Some((&id, "gateway")), || {
            Err(anyhow!("profile save failed"))
        });
    let pc = load_password(&id);
    let gateway = load_gateway_password(&id);
    delete_password(&id).unwrap();
    delete_gateway_password(&id).unwrap();
    assert!(result.is_err());
    assert_eq!(pc.unwrap().as_deref(), Some("before"));
    assert_eq!(gateway.unwrap(), None);
}

/// Store or overwrite the password for `account`.
///
/// Update in place so a failed write cannot delete the previous password.
pub fn store_password(account: &str, password: &str) -> Result<()> {
    set_generic_password(SERVICE, account, password.as_bytes())?;
    Ok(())
}

pub fn load_gateway_password(account: &str) -> Result<Option<String>> {
    load_from_service(GATEWAY_SERVICE, account)
}

pub fn store_gateway_password(account: &str, password: &str) -> Result<()> {
    set_generic_password(GATEWAY_SERVICE, account, password.as_bytes())?;
    Ok(())
}

pub fn delete_gateway_password(account: &str) -> Result<()> {
    delete_if_present(GATEWAY_SERVICE, account)
}

/// Load the password for `account`, or `None` if there is no entry.
///
/// Entries stored by older builds under [`LEGACY_SERVICE`] are migrated to the
/// current service name on first read.
pub fn load_password(account: &str) -> Result<Option<String>> {
    if let Some(password) = load_from_service(SERVICE, account)? {
        return Ok(Some(password));
    }
    let Some(password) = load_from_service(LEGACY_SERVICE, account)? else {
        return Ok(None);
    };
    set_generic_password(SERVICE, account, password.as_bytes())?;
    let _ = delete_generic_password(LEGACY_SERVICE, account);
    Ok(Some(password))
}

/// Copy a saved password to an independent Keychain entry, if one exists.
pub fn copy_password(source: &str, destination: &str) -> Result<bool> {
    let Some(password) = load_password(source)?.map(Zeroizing::new) else {
        return Ok(false);
    };
    store_password(destination, &password)?;
    Ok(true)
}

fn load_from_service(service: &str, account: &str) -> Result<Option<String>> {
    match get_generic_password(service, account) {
        // `from_utf8` moves the bytes into the String (no stray copy); a lossy
        // conversion would silently corrupt the password into a baffling
        // "logon failed", so report it instead.
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(password) => Ok(Some(password)),
            Err(e) => {
                let mut bytes = e.into_bytes();
                bytes.zeroize();
                Err(anyhow!(
                    "the stored password is not valid text; delete it in Settings and save it again"
                ))
            }
        },
        Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Delete the password for `account`, including an entry an older build left
/// under [`LEGACY_SERVICE`] that [`load_password`] would otherwise bring back.
/// Missing entries are treated as success.
pub fn delete_password(account: &str) -> Result<()> {
    delete_if_present(SERVICE, account)?;
    delete_if_present(LEGACY_SERVICE, account)
}
