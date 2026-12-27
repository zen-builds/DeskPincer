//! The user's API keys. They are kept by the system, in the macOS Keychain or the Windows Credential
//! Manager, and never in a file of ours, a log, or the arguments of a process.

use crate::platform::keys;
use crate::provider::Provider;
use anyhow::Result;
use std::collections::HashMap;
use std::sync::Mutex;

/// So that the system is asked once, as macOS may ask the user in turn.
static KNOWN: Mutex<Option<HashMap<&'static str, String>>> = Mutex::new(None);

/// May wait for the user, so not for the UI's thread.
pub fn get(provider: Provider) -> Result<String> {
    if let Some(key) = KNOWN.lock().unwrap().as_ref().and_then(|k| k.get(provider.id())) {
        return Ok(key.clone());
    }
    let key = keys::read(provider.id())?;
    KNOWN.lock().unwrap().get_or_insert_default().insert(provider.id(), key.clone());
    Ok(key)
}

pub fn set(provider: Provider, key: &str) -> Result<()> {
    keys::write(provider.id(), key)?;
    KNOWN.lock().unwrap().get_or_insert_default().insert(provider.id(), key.into());
    Ok(())
}

pub fn forget(provider: Provider) -> Result<()> {
    if let Some(known) = KNOWN.lock().unwrap().as_mut() {
        known.remove(provider.id());
    }
    keys::remove(provider.id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "writes to the real keychain"]
    fn a_key_survives_the_round_trip() {
        keys::write("test", "sk-äöü-1").unwrap();
        keys::write("test", "sk-2").unwrap();
        assert_eq!(keys::read("test").unwrap(), "sk-2");
        keys::remove("test").unwrap();
        assert!(keys::read("test").is_err());
        // Removing what is not there is fine.
        keys::remove("test").unwrap();
    }
}
