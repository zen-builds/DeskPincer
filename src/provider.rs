//! The AI programs DeskPincer can work with, and which of them are installed.
//!
//! There are two kinds. Some are programs: the user's own copy, signed in by the user. One belongs here only
//! if it can be held to DeskPincer's three tools, see `wire.rs`. The others are asked directly by our own
//! helper, see `api.rs`: Ollama on this computer, and services that take the user's API key.

use crate::process::{agent_command, find_programs};
use crate::settings::Settings;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Provider {
    Claude,
    Codex,
    Gemini,
    Copilot,
    OpenCode,
    Ollama,
    Anthropic,
    OpenAi,
    Google,
    OpenRouter,
    Custom,
}

use Provider::*;

/// In the order of the menu, which is also the order of preference until the user picks one.
pub const ALL: [Provider; 11] = [Claude, Codex, Gemini, Copilot, OpenCode, Ollama, Anthropic, OpenAi, Google, OpenRouter, Custom];
const PROGRAMS: [Provider; 5] = [Claude, Codex, Gemini, Copilot, OpenCode];

impl Provider {
    /// The name in the settings file, which is also the name of the program if it is one.
    pub fn id(self) -> &'static str {
        match self {
            Claude => "claude",
            Codex => "codex",
            Gemini => "gemini",
            Copilot => "copilot",
            OpenCode => "opencode",
            Ollama => "ollama",
            Anthropic => "anthropic",
            OpenAi => "openai",
            Google => "google",
            OpenRouter => "openrouter",
            Custom => "custom",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Claude => "Claude Code",
            Codex => "Codex",
            Gemini => "Gemini CLI",
            Copilot => "GitHub Copilot CLI",
            OpenCode => "OpenCode",
            Ollama => "Ollama",
            Anthropic => "Anthropic API",
            OpenAi => "OpenAI API",
            Google => "Google Gemini API",
            OpenRouter => "OpenRouter",
            Custom => "Custom server",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        ALL.into_iter().find(|p| p.id() == id)
    }

    /// Whether our own helper talks to it, rather than a program of its own.
    pub fn is_api(self) -> bool {
        !PROGRAMS.contains(&self)
    }

    /// What it is when it cannot be used, for the menu.
    pub fn absent(self) -> &'static str {
        match self {
            Ollama => "not running",
            p if p.is_api() => "not set up",
            _ => "not installed",
        }
    }

    /// Whether it is of no use without a key. The others in `is_api` can have one.
    pub fn needs_key(self) -> bool {
        matches!(self, Anthropic | OpenAi | Google | OpenRouter)
    }

    /// Whether the user can say where it is.
    pub fn has_address(self) -> bool {
        matches!(self, Ollama | Custom)
    }

    /// Where it is, unless the user says otherwise.
    pub fn usual_address(self) -> &'static str {
        match self {
            // Not "localhost": Windows tries that over IPv6 first, where Ollama does not listen, and loses two seconds.
            Ollama => "http://127.0.0.1:11434",
            Anthropic => "https://api.anthropic.com/v1",
            OpenAi => "https://api.openai.com/v1",
            Google => "https://generativelanguage.googleapis.com/v1beta/openai",
            OpenRouter => "https://openrouter.ai/api/v1",
            _ => "",
        }
    }

    /// What there is to say instead of a plan's limits.
    pub fn billing(self) -> Option<&'static str> {
        match self {
            Ollama => Some("Ollama runs models on your own computer, so there is no plan to use up. Its cloud models count against your Ollama account."),
            Custom => Some("What this costs is between you and your server."),
            p if p.is_api() => Some("This goes through your own API key, so the provider bills you for the tokens below. Its website shows the cost and lets you set a limit."),
            _ => None,
        }
    }

    /// Where to get the program or the key.
    pub fn site(self) -> &'static str {
        match self {
            Ollama => "ollama.com/download",
            Anthropic => "platform.claude.com/settings/keys",
            OpenAi => "platform.openai.com/api-keys",
            Google => "aistudio.google.com/apikey",
            OpenRouter => "openrouter.ai/settings/keys",
            Custom => "",
            Claude => "claude.com/claude-code",
            Codex => "developers.openai.com/codex",
            Gemini => "geminicli.com",
            Copilot => "github.com/features/copilot/cli",
            OpenCode => "opencode.ai",
        }
    }

    fn sign_in_command(self) -> &'static str {
        match self {
            Codex => "codex login",
            Copilot => "copilot login",
            OpenCode => "opencode auth login",
            _ => self.id(),
        }
    }

    pub fn missing(self) -> String {
        match self {
            Ollama => return "Ollama is not running. Open it, or get it from ollama.com/download. If it runs on another computer, set its address in the control panel under Models.".into(),
            Custom => return "Set the address of your server in the control panel under Models.".into(),
            p if p.is_api() => return format!("Add your key for the {} in the control panel under Models.", p.name()),
            _ => {}
        }
        let terminal = if cfg!(windows) { "a terminal" } else { "Terminal" };
        format!("{} is not installed. Get it from {}, then sign in by running “{}” in {terminal}.", self.name(), self.site(), self.sign_in_command())
    }

    pub fn sign_in(self) -> String {
        if self.is_api() {
            return format!("{} did not accept the key. Check it in the control panel under Models.", self.name());
        }
        let terminal = if cfg!(windows) { "a terminal" } else { "Terminal" };
        format!("{} is not signed in. Run “{}” in {terminal}, sign in, then try again.", self.name(), self.sign_in_command())
    }

    /// What `--version` says, for names that other programs use too: AWS also has a `copilot`.
    fn signature(self) -> Option<&'static str> {
        match self {
            Codex => Some("codex"),
            Copilot => Some("GitHub Copilot"),
            // These print only a number. They give their name when they start, see `wire.rs`.
            _ => None,
        }
    }

    fn is_really(self, program: &Path) -> bool {
        static KNOWN: Mutex<Option<HashMap<PathBuf, bool>>> = Mutex::new(None);
        let Some(signature) = self.signature() else { return true };
        if let Some(known) = KNOWN.lock().unwrap().as_ref().and_then(|k| k.get(program)) {
            return *known;
        }
        // No answer in time says nothing about the next try, so it is not remembered.
        let Some(version) = version(program) else { return false };
        let real = version.contains(signature);
        KNOWN.lock().unwrap().get_or_insert_default().insert(program.into(), real);
        real
    }
}

fn version(program: &Path) -> Option<String> {
    let mut child = agent_command(program).arg("--version").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let end = Instant::now() + Duration::from_secs(8);
    while child.try_wait().ok()?.is_none() {
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut text = String::new();
    child.stdout.take()?.take(4096).read_to_string(&mut text).ok()?;
    Some(text)
}

pub type Found = Vec<(Provider, Option<PathBuf>)>;

/// Looks for every provider. Takes a moment, so not for the UI's thread.
pub fn scan(settings: &Settings) -> Found {
    let paths = find_programs(&PROGRAMS.map(Provider::id));
    let ready = |p: Provider| match p {
        Ollama => crate::api::ollama_answers(&settings.address(p)),
        Custom => !settings.address(p).is_empty(),
        p => settings.keys.contains(p.id()),
    };
    let us = std::env::current_exe().ok();
    let ours = ALL.into_iter().filter(|p| p.is_api()).map(|p| (p, us.clone().filter(|_| ready(p))));
    PROGRAMS
        .into_iter()
        .zip(paths)
        .map(|(p, path)| {
            // The user's own word counts without a check.
            let path = settings.program(p).filter(|p| p.is_file()).or_else(|| path.filter(|path| p.is_really(path)));
            (p, path)
        })
        .chain(ours)
        .collect()
}

/// The user's choice, or else the first one that is installed.
pub fn choose(settings: &Settings, found: &Found) -> Provider {
    let first = || found.iter().find(|(_, path)| path.is_some()).map(|(p, _)| *p);
    settings.provider.as_deref().and_then(Provider::from_id).or_else(first).unwrap_or(Claude)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_choice_stands_and_otherwise_the_first_installed_is_used() {
        let found: Found = vec![(Claude, None), (Codex, Some("/x/codex".into())), (Gemini, Some("/x/gemini".into()))];
        let mut settings = Settings::default();
        assert_eq!(choose(&settings, &found), Codex);
        settings.provider = Some("gemini".into());
        assert_eq!(choose(&settings, &found), Gemini);
        // Not installed any more: say so rather than send the screen to someone else.
        settings.provider = Some("copilot".into());
        assert_eq!(choose(&settings, &found), Copilot);
        assert_eq!(choose(&Settings::default(), &vec![]), Claude);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_namesake_is_not_taken_for_the_real_thing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("deskpincer-provider-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (file, says, real) in [("aws", "copilot version: v1.34.0", false), ("github", "GitHub Copilot CLI 1.0.129.", true)] {
            let path = dir.join(file);
            std::fs::write(&path, format!("#!/bin/sh\necho '{says}'\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(Copilot.is_really(&path), real);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
