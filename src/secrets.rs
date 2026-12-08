//! Secrets live in Windows Credential Manager (Generic credentials named
//! `lantern:<name>`, "Local computer" persistence). Never in files or logs.
//!
//! A credential holds at most 2560 bytes, i.e. 1280 UTF-16 characters. Entra
//! refresh tokens can be longer, so long secrets are stored in parts:
//! `lantern:<name>` holds `parts=N`, `lantern:<name>.1` … `.N` the pieces.

use anyhow::{bail, Context, Result};
use keyring_core::{CredentialStore, Entry};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Secret {
    /// Discord bot token
    #[value(name = "discord-token")]
    Discord,
    /// WhatsApp Cloud API access token
    #[value(name = "whatsapp-token")]
    WhatsApp,
    /// Microsoft Graph refresh token (written by `lantern graph-login`)
    #[value(skip)]
    GraphRefresh,
}

impl Secret {
    pub fn name(self) -> &'static str {
        match self {
            Secret::Discord => "discord-token",
            Secret::WhatsApp => "whatsapp-token",
            Secret::GraphRefresh => "graph-refresh-token",
        }
    }

    pub fn target(self) -> String {
        format!("lantern:{}", self.name())
    }
}

fn store() -> Result<Arc<CredentialStore>> {
    static STORE: OnceLock<Result<Arc<CredentialStore>, String>> = OnceLock::new();
    STORE
        .get_or_init(|| {
            windows_native_keyring_store::Store::new()
                .map(|s| s as Arc<CredentialStore>)
                .map_err(|e| e.to_string())
        })
        .clone()
        .map_err(|e| anyhow::anyhow!("Windows Credential Manager unavailable: {e}"))
}

/// Characters per credential part (UTF-16: 2000 of the 2560 bytes allowed).
const PART_CHARS: usize = 1000;

fn entry(name: &str) -> Result<Entry> {
    let target = format!("lantern:{name}");
    let mods = HashMap::from([("target", target.as_str()), ("persistence", "Local")]);
    Entry::new_in_store_with_modifiers(&store()?, "lantern", name, &mods)
        .with_context(|| format!("cannot open credential {target}"))
}

fn read(name: &str) -> Result<Option<String>> {
    match entry(name)?.get_password() {
        Ok(s) => Ok(Some(s)),
        Err(keyring_core::Error::NoEntry) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read credential lantern:{name}")),
    }
}

fn parts_count(header: &str) -> Option<usize> {
    header.strip_prefix("parts=")?.parse().ok()
}

pub fn get(secret: Secret) -> Result<Option<String>> {
    get_named(secret.name())
}

fn get_named(name: &str) -> Result<Option<String>> {
    let Some(head) = read(name)? else {
        return Ok(None);
    };
    let Some(n) = parts_count(&head) else {
        return Ok(Some(head));
    };
    let mut value = String::new();
    for i in 1..=n {
        match read(&format!("{name}.{i}"))? {
            Some(p) => value.push_str(&p),
            None => bail!("credential lantern:{name} is incomplete (part {i} of {n} missing)"),
        }
    }
    Ok(Some(value))
}

/// Like [`get`], with a hint on how to set it when missing.
pub fn require(secret: Secret) -> Result<String> {
    match get(secret)? {
        Some(s) => Ok(s),
        None if secret == Secret::GraphRefresh => {
            bail!("not signed in to Microsoft Graph: run `lantern graph-login`")
        }
        None => bail!(
            "no {} stored: run `lantern set-secret {}`",
            secret.name(),
            secret.name()
        ),
    }
}

fn write(name: &str, value: &str) -> Result<()> {
    entry(name)?
        .set_password(value)
        .with_context(|| format!("cannot write credential lantern:{name}"))
}

fn remove(name: &str) -> Result<bool> {
    match entry(name)?.delete_credential() {
        Ok(()) => Ok(true),
        Err(keyring_core::Error::NoEntry) => Ok(false),
        Err(e) => Err(e).with_context(|| format!("cannot delete credential lantern:{name}")),
    }
}

pub fn set(secret: Secret, value: &str) -> Result<()> {
    set_named(secret.name(), value)
}

fn set_named(name: &str, value: &str) -> Result<()> {
    let value = value.trim();
    if value.is_empty() {
        bail!("refusing to store an empty secret");
    }
    let chars: Vec<char> = value.chars().collect();
    delete_named(name)?; // drop any older, longer value's parts
    if chars.len() <= PART_CHARS {
        return write(name, value);
    }
    let pieces: Vec<String> = chars.chunks(PART_CHARS).map(|c| c.iter().collect()).collect();
    for (i, p) in pieces.iter().enumerate() {
        write(&format!("{name}.{}", i + 1), p)?;
    }
    // Header last: a reader never sees a header without its parts.
    write(name, &format!("parts={}", pieces.len()))
}

pub fn delete(secret: Secret) -> Result<bool> {
    delete_named(secret.name())
}

fn delete_named(name: &str) -> Result<bool> {
    if let Some(n) = read(name)?.as_deref().and_then(parts_count) {
        for i in 1..=n {
            remove(&format!("{name}.{i}"))?;
        }
    }
    remove(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_are_namespaced() {
        assert_eq!(Secret::Discord.target(), "lantern:discord-token");
        assert_eq!(Secret::WhatsApp.target(), "lantern:whatsapp-token");
        assert_eq!(Secret::GraphRefresh.target(), "lantern:graph-refresh-token");
    }

    #[test]
    fn long_values_roundtrip_through_credential_manager() {
        // Real Credential Manager, throwaway name, cleaned up afterwards.
        let name = format!("unit-test-{}", std::process::id());
        let long: String = (0..3500).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
        set_named(&name, &long).unwrap();
        assert_eq!(get_named(&name).unwrap().as_deref(), Some(long.as_str()));
        set_named(&name, "short").unwrap();
        assert_eq!(get_named(&name).unwrap().as_deref(), Some("short"));
        assert_eq!(read(&format!("{name}.1")).unwrap(), None, "old parts removed");
        assert!(delete_named(&name).unwrap());
        assert_eq!(get_named(&name).unwrap(), None);
    }

    #[test]
    fn part_headers_parse() {
        assert_eq!(parts_count("parts=3"), Some(3));
        assert_eq!(parts_count("0.AXoA-not-a-header"), None);
    }
}
