//! Our own helper, which talks to Ollama and to services that take an API key, see `api.rs`.

use super::{longest, text_of, Setup, Signal, Wire};
use crate::provider::Provider;
use crate::usage::{Report, Tokens};
use serde_json::{json, Value};
use std::process::Command;

pub struct Direct {
    provider: Provider,
    /// The first message. Taken when it is sent, as it holds the key.
    start: Value,
    /// The stop that is not confirmed yet. Whatever ends before that is what was stopped.
    stopping: Option<u64>,
}

pub fn prepare(provider: Provider, command: &mut Command, setup: &Setup) -> Direct {
    command.arg("api-helper").arg(text_of(&setup.socket));
    let reach = setup.api.as_ref();
    let start = json!({
        "type": "start",
        "provider": provider.id(),
        "address": reach.map(|r| r.address.clone()).unwrap_or_else(|| provider.usual_address().into()),
        "key": reach.and_then(|r| r.key.clone()),
        "context": reach.map(|r| r.context),
        "model": setup.model,
        "prompt": setup.prompt,
        "effort": setup.effort,
        "longest": longest(setup.low),
    });
    Direct { provider, start, stopping: None }
}

impl Wire for Direct {
    fn open(&mut self) -> Vec<Signal> {
        vec![Signal::Send(self.start.take())]
    }

    fn prompt(&mut self, text: String) -> Vec<Signal> {
        vec![Signal::Send(json!({"type": "user", "text": text}))]
    }

    fn interrupt(&mut self, run: u64) -> Vec<Signal> {
        self.stopping = Some(run);
        vec![Signal::Send(json!({"type": "stop", "run": run}))]
    }

    fn get_ready(&mut self) -> Vec<Signal> {
        // Only a model on this computer has to be loaded first.
        if self.provider == Provider::Ollama { vec![Signal::Send(json!({"type": "load"}))] } else { vec![] }
    }

    fn receive(&mut self, m: &Value) -> Vec<Signal> {
        let text = |key: &str| m[key].as_str().unwrap_or_default().to_string();
        match m["type"].as_str() {
            Some("ready") => {
                let pair = |p: &Value| Some((p[0].as_str()?.to_string(), p[1].as_str()?.to_string()));
                let models = m["models"].as_array().into_iter().flatten().filter_map(pair).collect();
                let account = if self.provider == Provider::Ollama { "Using Ollama".into() } else if self.provider.needs_key() { format!("Using your key for the {}", self.provider.name()) } else { "Using your own server".into() };
                vec![Signal::Account(account), Signal::Models(models, text("model"))]
            }
            Some("stopped") if m["run"].as_u64() == self.stopping => {
                self.stopping = None;
                vec![Signal::Done(None)]
            }
            Some("active") => vec![Signal::Active],
            Some("say") => vec![Signal::Say(text("text"))],
            Some("done") if self.stopping.is_none() => vec![Signal::Done(m["why"].as_str().map(Into::into))],
            Some("usage") => {
                let n = |key: &str| m[key].as_u64().unwrap_or(0);
                vec![
                    Signal::Usage(Report::Total(Tokens { fresh: n("fresh"), cached: n("cached"), output: n("output") })),
                    Signal::Usage(Report::Context(n("context"), m["window"].as_u64())),
                ]
            }
            Some("note") => vec![Signal::Note(text("text"))],
            Some("fatal") => vec![Signal::Fatal(text("why"))],
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_not_in_the_arguments_and_a_stop_counts_once() {
        let api = crate::api::Reach { provider: Provider::OpenAi, address: "https://x".into(), key: Some("sk-secret".into()), context: 1 };
        let setup = Setup { bridge: "/app".into(), socket: "/sock".into(), folder: "/dir".into(), prompt: "P".into(), model: None, effort: "low".into(), low: false, api: Some(api) };
        let mut command = Command::new("x");
        let mut w = prepare(Provider::OpenAi, &mut command, &setup);
        assert!(!format!("{command:?}").contains("sk-secret"));
        assert!(matches!(&w.open()[..], [Signal::Send(m)] if m["key"] == "sk-secret"));
        assert!(w.start.is_null());
        w.interrupt(3);
        // It ended by itself just before it heard of the stop.
        assert!(w.receive(&json!({"type": "done"})).is_empty());
        assert_eq!(w.receive(&json!({"type": "stopped", "run": 3})), [Signal::Done(None)]);
        assert_eq!(w.receive(&json!({"type": "done", "why": "Broke"})), [Signal::Done(Some("Broke".into()))]);
    }
}
