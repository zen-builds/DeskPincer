use crate::provider::Provider;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Who does the thinking, see `provider.rs`. None uses the first one that is installed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// A Claude Code model alias: sonnet, opus or haiku.
    pub model: String,
    /// The models chosen for the other providers. One that is not here uses its own default.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, String>,
    pub effort: String,
    /// Uses fewer tokens where it can, at the price of some detail.
    pub low_tokens: bool,
    /// Replaces our own system prompt, see `agent.rs`. None uses ours, also when a new version improves it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// What the user wants the AI to know or do besides, added to the end of the system prompt.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub instructions: String,
    /// The folders the user can ask about, see `knowledge`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub knowledge: Vec<crate::knowledge::Base>,
    pub hotkey: String,
    /// Whether moving the mouse, clicking or typing stops the agent. Esc always does.
    pub takeover: bool,
    /// Whether to install new releases by itself, see `update.rs`.
    pub auto_update: bool,
    /// The chosen speech model, see `voice.rs`. None until the user picks one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice_model: Option<String>,
    /// The microphone to use, by the system's ID for it. None follows the system's choice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice_input: Option<String>,
    pub voice_hotkey: String,
    /// Such as "en" or "de"; "auto" works it out from the recording.
    pub voice_language: String,
    /// The voice that reads replies out, see `speech.rs`. None keeps quiet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    /// For voices that offer several, which one.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub speaker_voices: BTreeMap<String, String>,
    /// The `voice.json` of each voice that the user agreed to, word for word.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub trusted_speakers: BTreeMap<String, String>,
    /// The microphone cannot hear the voice, so it can stay on meanwhile.
    pub headphones: bool,
    /// Another whisper-server to use, such as one built for the graphics card.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub whisper_path: Option<PathBuf>,
    /// Set only if DeskPincer cannot find Claude Code by itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_path: Option<PathBuf>,
    /// The same for the other providers.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_paths: BTreeMap<String, PathBuf>,
    /// Where Ollama or a custom server is, if not in the usual place.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub addresses: BTreeMap<String, String>,
    /// The providers with a saved API key. The keys themselves are never in this file, see `secrets.rs`.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub keys: BTreeSet<String>,
    /// How many tokens Ollama may keep in mind. More takes more memory.
    pub ollama_context: u64,
}

/// Together they have to fit into a command line, which Windows limits to 32,767 UTF-16 units.
pub const LONGEST_PROMPT: usize = 16_000;
pub const LONGEST_INSTRUCTIONS: usize = 8_000;

/// Text for the system prompt as it can be saved, or what is wrong with it.
pub fn tidy_prompt(text: &str, longest: usize) -> std::result::Result<String, String> {
    // No program can be started with a NUL in what it is given, and the others mean nothing to an AI.
    let text: String = text.replace("\r\n", "\n").chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect();
    let text = text.trim();
    let long = text.encode_utf16().count();
    if long > longest {
        return Err(format!("That is too long: {long} characters, and at most {longest} fit. Nothing was saved."));
    }
    Ok(text.into())
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            provider: None,
            model: "sonnet".into(),
            models: BTreeMap::new(),
            effort: "medium".into(),
            low_tokens: false,
            system_prompt: None,
            instructions: String::new(),
            knowledge: vec![],
            hotkey: "ctrl+alt+Space".into(),
            takeover: false,
            auto_update: true,
            voice_model: None,
            voice_input: None,
            voice_hotkey: "ctrl+alt+KeyV".into(),
            voice_language: "auto".into(),
            speaker: None,
            speaker_voices: BTreeMap::new(),
            trusted_speakers: BTreeMap::new(),
            headphones: false,
            whisper_path: None,
            claude_path: None,
            provider_paths: BTreeMap::new(),
            addresses: BTreeMap::new(),
            keys: BTreeSet::new(),
            ollama_context: 32_768,
        }
    }
}

impl Settings {
    pub fn model_for(&self, provider: Provider) -> Option<String> {
        if provider == Provider::Claude { Some(self.model.clone()) } else { self.models.get(provider.id()).cloned() }
    }

    pub fn set_model(&mut self, provider: Provider, model: &str) {
        if provider == Provider::Claude {
            self.model = model.into();
        } else {
            self.models.insert(provider.id().into(), model.into());
        }
    }

    /// Where to reach a provider that our helper talks to.
    pub fn address(&self, provider: Provider) -> String {
        self.addresses.get(provider.id()).filter(|_| provider.has_address()).cloned().unwrap_or_else(|| provider.usual_address().into())
    }

    /// The same with the key, if there is one. May wait for the user, see `secrets.rs`.
    pub fn reach(&self, provider: Provider) -> Result<crate::api::Reach> {
        let key = if self.keys.contains(provider.id()) { Some(crate::secrets::get(provider)?) } else { None };
        Ok(crate::api::Reach { provider, address: self.address(provider), key, context: self.ollama_context.max(4096) })
    }

    /// Where the user says the provider's program is.
    pub fn program(&self, provider: Provider) -> Option<PathBuf> {
        let path = if provider == Provider::Claude { self.claude_path.as_ref() } else { self.provider_paths.get(provider.id()) };
        path.map(|p| crate::process::behind(p))
    }

    /// Also the provider's working folder, so it starts somewhere with none of the user's files.
    pub fn folder() -> Result<PathBuf> {
        let dir = crate::process::settings_folder()?;
        // The app's earlier name. Settings and voice models move along.
        let old = dir.with_file_name("DeskCaptain");
        if !dir.exists() && old.exists() {
            let _ = std::fs::rename(old, &dir);
        }
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// The settings, and what to tell the user if their file could not be used.
    pub fn load() -> (Self, Option<String>) {
        match Self::folder() {
            Ok(dir) => Self::load_from(&dir),
            Err(e) => (Self::default(), Some(format!("The settings folder is not available ({e}). Using the defaults."))),
        }
    }

    fn load_from(dir: &Path) -> (Self, Option<String>) {
        let file = dir.join("settings.json");
        let problem = match std::fs::read(&file) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(settings) => return (settings, None),
                Err(e) => e.to_string(),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Self::default(), None),
            Err(e) => e.to_string(),
        };
        // Choosing a model writes the file again, which must not cost the user what they wrote.
        let _ = std::fs::copy(&file, dir.join("settings.broken.json"));
        (Self::default(), Some(format!("settings.json has a mistake ({problem}). Using the defaults. A copy is in settings.broken.json.")))
    }

    pub fn save(&self) -> Result<()> {
        Ok(std::fs::write(Self::folder()?.join("settings.json"), serde_json::to_vec_pretty(self)?)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_is_tidied() {
        assert_eq!(tidy_prompt("  a\r\n\tb\0\u{1b} \n", 10).unwrap(), "a\n\tb");
        assert_eq!(tidy_prompt(" \n ", 10).unwrap(), "");
        assert!(tidy_prompt("12345", 5).is_ok() && tidy_prompt("123456", 5).is_err());
        assert!(tidy_prompt("🦀🦀🦀", 5).is_err(), "Windows counts each of these twice");
    }

    #[test]
    fn a_broken_file_is_reported_and_kept() {
        let dir = std::env::temp_dir().join(format!("deskpincer-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(Settings::load_from(&dir).1.is_none(), "a missing file is normal");
        std::fs::write(dir.join("settings.json"), r#"{"model": "opus"}"#).unwrap();
        let (settings, note) = Settings::load_from(&dir);
        assert!(settings.model == "opus" && settings.effort == "medium" && settings.auto_update && note.is_none());
        assert!(!settings.low_tokens);
        std::fs::write(dir.join("settings.json"), r#"{"auto_update": false, "low_tokens": true}"#).unwrap();
        let settings = Settings::load_from(&dir).0;
        assert!(!settings.auto_update && settings.low_tokens);
        let broken = r#"{"model": "opus",}"#;
        std::fs::write(dir.join("settings.json"), broken).unwrap();
        let (settings, note) = Settings::load_from(&dir);
        assert!(settings.model == "sonnet" && note.is_some());
        assert_eq!(std::fs::read_to_string(dir.join("settings.broken.json")).unwrap(), broken);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
