//! API keys in the login keychain. Only DeskPincer can read them without macOS asking the user first.

use anyhow::{Context, Result};
use security_framework::passwords::{delete_generic_password, get_generic_password, set_generic_password};

const SERVICE: &str = "DeskPincer API key";
const NOT_FOUND: i32 = -25300;

pub fn read(name: &str) -> Result<String> {
    let bytes = get_generic_password(SERVICE, name).context("The Keychain did not give me your API key. Allow it when macOS asks, or add the key again in the control panel")?;
    Ok(String::from_utf8(bytes)?)
}

pub fn write(name: &str, key: &str) -> Result<()> {
    set_generic_password(SERVICE, name, key.as_bytes()).context("The Keychain did not save the key")
}

pub fn remove(name: &str) -> Result<()> {
    match delete_generic_password(SERVICE, name) {
        Err(e) if e.code() != NOT_FOUND => Err(e).context("The Keychain did not remove the key"),
        _ => Ok(()),
    }
}
