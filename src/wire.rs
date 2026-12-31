//! How to talk to each provider: what to start it with, what to send, and what its messages mean.
//!
//! Every provider is started with its own tools, plugins and servers switched off, so that it has only
//! ours. That depends on the options of a program that changes often, and some of them ignore an
//! option they do not know. So we also watch: a provider that reaches for any other tool is stopped.

mod acp;
mod claude;
mod codex;
mod direct;

use crate::provider::Provider;
use crate::usage::Report;
use anyhow::Result;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The last one is only offered if the user has knowledge bases.
pub const TOOLS: [&str; 4] = ["look", "act", "point", "knowledge"];

/// How long a conversation may get before the provider sums it up. Every step reads all of it again, and
/// some models would otherwise go on to a million tokens.
fn longest(low: bool) -> u64 {
    if low { 60_000 } else { 160_000 }
}

pub struct Setup {
    /// This app, which the provider starts as its MCP server.
    pub bridge: PathBuf,
    pub socket: PathBuf,
    /// Where the provider starts, and where files for it can go.
    pub folder: PathBuf,
    pub prompt: String,
    /// None leaves the choice to the provider.
    pub model: Option<String>,
    pub effort: String,
    /// See `Settings::low_tokens`.
    pub low: bool,
    /// For the providers that our own helper talks to.
    pub api: Option<crate::api::Reach>,
}

#[derive(Debug, PartialEq)]
pub enum Signal {
    Send(Value),
    /// The provider began to work, perhaps on a message that came in just as it finished another.
    Active,
    Say(String),
    /// The work ended, with the reason if it failed.
    Done(Option<String>),
    /// The provider took a message in the middle of its work.
    Taken,
    /// Whose account pays for this.
    Account(String),
    /// The models as ID and title, and the one in use.
    Models(Vec<(String, String)>, String),
    Usage(Report),
    /// Worth telling the user, but the work goes on.
    Note(String),
    /// It cannot be used like this, such as when nobody is signed in.
    Fatal(String),
}

pub trait Wire: Send {
    /// The first messages, before the provider has said anything.
    fn open(&mut self) -> Vec<Signal>;
    /// A message from the user, also while the provider is starting or working.
    fn prompt(&mut self, text: String) -> Vec<Signal>;
    /// Asks the provider to stop. `Done` confirms it, now or later.
    fn interrupt(&mut self, run: u64) -> Vec<Signal>;
    /// The user is about to write something.
    fn get_ready(&mut self) -> Vec<Signal> {
        vec![]
    }
    /// How to hand over pictures apart from the result of a tool. None if they can stay in it.
    fn show(&mut self, _pictures: Vec<Value>) -> Option<Vec<Signal>> {
        None
    }
    fn receive(&mut self, message: &Value) -> Vec<Signal>;
}

/// Takes the pictures out of a tool's result if the provider would not show them to the model, and returns
/// what to send instead. The result must wait for `Signal::Taken`, or the model would go on without them.
pub fn show_apart(wire: &mut dyn Wire, result: &mut Value) -> Option<Vec<Signal>> {
    let content = result.get_mut("content")?.as_array_mut()?;
    let is_picture = |c: &Value| c["type"] == "image";
    let pictures: Vec<_> = content.iter().filter(|c| is_picture(c)).cloned().collect();
    if pictures.is_empty() {
        return None;
    }
    let signals = wire.show(pictures)?;
    content.retain(|c| !is_picture(c));
    content.push(json!({"type": "text", "text": "The picture is in the message next to this result."}));
    Some(signals)
}

/// Adds the arguments to `command` and returns what speaks the provider's language.
pub fn prepare(provider: Provider, command: &mut Command, setup: Setup) -> Result<Box<dyn Wire>> {
    command.current_dir(&setup.folder);
    Ok(match provider {
        Provider::Claude => Box::new(claude::prepare(command, &setup)),
        Provider::Codex => Box::new(codex::prepare(command, setup)),
        Provider::Antigravity | Provider::Gemini | Provider::Copilot | Provider::OpenCode => Box::new(acp::prepare(provider, command, setup)?),
        _ => Box::new(direct::prepare(provider, command, &setup)),
    })
}

fn foreign(provider: Provider, tool: &str) -> Signal {
    let tool = crate::tree::clip(tool, 60);
    Signal::Fatal(format!("I stopped {}, because it tried to use a tool that is not DeskPincer's ({tool}). Its version may be too new or too old for DeskPincer.", provider.name()))
}

fn text_of(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
