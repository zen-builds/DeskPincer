//! API keys in the Windows Credential Manager, which encrypts them for the user's account.

use anyhow::{Context, Result};
use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::ERROR_NOT_FOUND;
use windows::Win32::Security::Credentials::*;

fn target(name: &str) -> HSTRING {
    HSTRING::from(format!("DeskPincer API key: {name}"))
}

pub fn read(name: &str) -> Result<String> {
    unsafe {
        let mut found = std::ptr::null_mut();
        CredReadW(&target(name), CRED_TYPE_GENERIC, None, &mut found).context("Windows did not give me your API key. Add it again in the control panel")?;
        let c = &*found;
        let bytes = if c.CredentialBlobSize == 0 { vec![] } else { std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec() };
        CredFree(found as *const _);
        Ok(String::from_utf8(bytes)?)
    }
}

pub fn write(name: &str, key: &str) -> Result<()> {
    let (target, user) = (target(name), HSTRING::from("DeskPincer"));
    let mut bytes = key.as_bytes().to_vec();
    let credential = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(PCWSTR(target.as_ptr()).0 as *mut _),
        CredentialBlobSize: bytes.len() as u32,
        CredentialBlob: bytes.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        UserName: PWSTR(PCWSTR(user.as_ptr()).0 as *mut _),
        ..Default::default()
    };
    unsafe { CredWriteW(&credential, 0) }.context("Windows did not save the key")
}

pub fn remove(name: &str) -> Result<()> {
    match unsafe { CredDeleteW(&target(name), CRED_TYPE_GENERIC, None) } {
        Err(e) if e.code() != ERROR_NOT_FOUND.to_hresult() => Err(e).context("Windows did not remove the key"),
        _ => Ok(()),
    }
}
