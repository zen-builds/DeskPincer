//! Reaching a provider: where to send what, what goes wrong, and which models there are.

use super::Reach;
use crate::provider::Provider;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Duration;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

const LARGEST: u64 = 64_000_000;
/// A model on this computer may first have to be loaded, and then thinks as slowly as it does.
const PATIENCE: Duration = Duration::from_secs(900);
const QUICK: Duration = Duration::from_secs(20);

#[derive(Debug, PartialEq)]
pub enum Trouble {
    /// The key is missing, wrong or not allowed to do this.
    Key,
    /// Worth another try in a moment.
    Busy(String),
    Refused(u16, String),
    Unreachable(String),
}

impl Trouble {
    pub fn explain(&self, provider: Provider) -> String {
        let name = provider.name();
        match self {
            Trouble::Key => provider.sign_in(),
            Trouble::Unreachable(_) if provider == Provider::Ollama => provider.missing(),
            Trouble::Unreachable(why) => format!("I cannot reach {name}: {why}"),
            Trouble::Busy(why) => format!("{name} is busy. Try again in a moment. ({why})"),
            Trouble::Refused(status, why) => format!("{name} answered with error {status}: {why}"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Model {
    pub id: String,
    pub title: String,
    /// None if nobody says.
    pub vision: Option<bool>,
    pub window: Option<u64>,
    /// Claude: takes adaptive thinking, an effort, and sums up long conversations by itself.
    pub adaptive: bool,
    pub effort: bool,
    pub compacts: bool,
}

impl Model {
    pub fn named(id: &str) -> Self {
        Model { id: id.into(), title: id.into(), vision: None, window: None, adaptive: false, effort: false, compacts: false }
    }

    /// For the menu.
    pub fn label(&self) -> String {
        if self.vision == Some(false) { format!("{} (cannot see pictures)", self.title) } else { self.title.clone() }
    }
}

fn host(address: &str) -> &str {
    let rest = address.split_once("://").map_or(address, |(_, r)| r);
    let rest = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let rest = rest.rsplit_once('@').map_or(rest, |(_, h)| h);
    if rest.starts_with('[') { rest.split_inclusive(']').next().unwrap_or(rest) } else { rest.split(':').next().unwrap_or(rest) }
}

fn is_here(address: &str) -> bool {
    matches!(host(address), "localhost" | "127.0.0.1" | "[::1]")
}

/// The address as the user meant it, or what is wrong with it.
pub fn tidy_address(provider: Provider, typed: &str, with_key: bool) -> Result<String> {
    let typed = typed.trim();
    if typed.is_empty() {
        return Ok(String::new());
    }
    let address = if typed.contains("://") {
        typed.to_string()
    } else if is_here(typed) || provider == Provider::Ollama {
        format!("http://{typed}")
    } else {
        format!("https://{typed}")
    };
    let address = address.trim_end_matches('/').to_string();
    if !(address.starts_with("http://") || address.starts_with("https://")) || host(&address).is_empty() || address.contains(char::is_whitespace) || address.contains('@') {
        bail!("“{typed}” is not an address I can use. It should look like http://localhost:1234/v1.");
    }
    if with_key && address.starts_with("http://") && !is_here(&address) {
        bail!("Your key would go over the network unprotected. Use an address that starts with https://, or leave out the key.");
    }
    Ok(address)
}

fn client(address: &str, patience: Duration) -> ureq::Agent {
    let tls = TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build();
    let mut config = ureq::Agent::config_builder()
        .tls_config(tls)
        .http_status_as_error(false)
        // A redirect could take the key somewhere else.
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_connect(Some(QUICK.min(patience)))
        .timeout_global(Some(patience))
        .user_agent("DeskPincer");
    if is_here(address) {
        config = config.proxy(None);
    }
    config.build().new_agent()
}

fn reason(body: &str, status: u16) -> String {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    // Google wraps its errors in a list.
    let v = if v.is_array() { &v[0] } else { &v };
    let said = v["error"]["message"].as_str().or(v["error"].as_str()).or(v["message"].as_str()).unwrap_or(body).trim();
    if said.is_empty() { format!("error {status}, with no reason given") } else { crate::tree::clip(said, 300) }
}

fn send(reach: &Reach, path: &str, body: Option<&str>, patience: Duration) -> Result<ureq::Body, Trouble> {
    let url = format!("{}{path}", reach.address);
    if reach.key.is_some() && url.starts_with("http://") && !is_here(&url) {
        return Err(Trouble::Unreachable("the address must start with https:// to protect your key".into()));
    }
    let client = client(&url, patience);
    let mut headers = vec![];
    if let Some(key) = &reach.key {
        headers.push(if reach.provider == Provider::Anthropic { ("x-api-key", key.clone()) } else { ("authorization", format!("Bearer {key}")) });
    }
    if reach.provider == Provider::Anthropic {
        headers.push(("anthropic-version", "2023-06-01".into()));
        headers.push(("anthropic-beta", "compact-2026-01-12".into()));
    }
    let answer = match body {
        Some(body) => headers.iter().fold(client.post(&url), |r, (k, v)| r.header(*k, v)).header("content-type", "application/json").send(body),
        None => headers.iter().fold(client.get(&url), |r, (k, v)| r.header(*k, v)).call(),
    };
    let mut answer = answer.map_err(|e| Trouble::Unreachable(e.to_string()))?;
    let status = answer.status().as_u16();
    if (200..300).contains(&status) {
        return Ok(answer.into_body());
    }
    let why = reason(&answer.body_mut().with_config().limit(100_000).read_to_string().unwrap_or_default(), status);
    Err(match status {
        401 | 403 => Trouble::Key,
        // Google says this about a wrong key.
        400 if why.to_lowercase().contains("api key") => Trouble::Key,
        // No credit left does not get better by waiting.
        429 if why.contains("quota") || why.contains("billing") => Trouble::Refused(status, why),
        408 | 429 | 500.. => Trouble::Busy(why),
        _ => Trouble::Refused(status, why),
    })
}

fn get(reach: &Reach, path: &str) -> Result<Value, Trouble> {
    read(send(reach, path, None, QUICK)?)
}

fn read(body: ureq::Body) -> Result<Value, Trouble> {
    let text = body.into_with_config().limit(LARGEST).read_to_string().map_err(|e| Trouble::Unreachable(e.to_string()))?;
    serde_json::from_str(&text).map_err(|_| Trouble::Refused(200, "the answer is not JSON. Check the address".into()))
}

/// Sends a request made by `dialect.rs`. `gone` means that nobody waits for the answer any more.
pub fn ask(reach: &Reach, body: &str, gone: &AtomicBool) -> Result<Value, Trouble> {
    let path = match reach.provider {
        Provider::Ollama => "/api/chat",
        Provider::Anthropic => "/messages",
        Provider::OpenAi => "/responses",
        _ => "/chat/completions",
    };
    let body = send(reach, path, Some(body), PATIENCE)?;
    if reach.provider != Provider::Ollama {
        return read(body);
    }
    // Ollama stops working on an answer when we hang up, so this one comes in pieces.
    let broke = |e: std::io::Error| Trouble::Unreachable(e.to_string());
    let (mut whole, mut content, mut thinking, mut calls) = (Value::Null, String::new(), String::new(), vec![]);
    for line in BufReader::new(body.into_with_config().limit(LARGEST).reader()).lines() {
        if gone.load(SeqCst) {
            return Err(Trouble::Unreachable("stopped".into()));
        }
        let Ok(mut piece) = serde_json::from_str::<Value>(&line.map_err(broke)?) else { continue };
        if let Some(e) = piece["error"].as_str() {
            return Err(Trouble::Refused(500, e.into()));
        }
        content += piece["message"]["content"].as_str().unwrap_or_default();
        thinking += piece["message"]["thinking"].as_str().unwrap_or_default();
        if let Some(more) = piece["message"]["tool_calls"].as_array_mut() {
            calls.append(more);
        }
        if piece["done"] == json!(true) {
            whole = piece;
        }
    }
    if whole.is_null() {
        return Err(Trouble::Unreachable("the answer broke off".into()));
    }
    whole["message"] = json!({"role": "assistant", "content": content});
    if !thinking.is_empty() {
        whole["message"]["thinking"] = json!(thinking);
    }
    if !calls.is_empty() {
        whole["message"]["tool_calls"] = json!(calls);
    }
    Ok(whole)
}

/// Whether Ollama is there. Quick, because it is asked whenever the menu opens.
pub fn ollama_answers(address: &str) -> bool {
    let quick = Duration::from_millis(if is_here(address) { 700 } else { 2500 });
    client(address, quick).get(format!("{address}/api/version")).call().is_ok_and(|a| a.status().is_success())
}

/// Ollama's own models that run on its servers. They always have their full size.
fn in_the_cloud(id: &str) -> bool {
    id.ends_with("cloud")
}

/// How many tokens Ollama should make room for. None leaves it to Ollama.
pub fn ollama_holds(reach: &Reach, model: &Model) -> Option<u64> {
    (!in_the_cloud(&model.id) && !reach.address.contains("//ollama.com")).then(|| model.window.map_or(reach.context, |w| w.min(reach.context)))
}

/// Whether the key is good, where listing the models does not already tell.
pub fn check_key(reach: &Reach) -> Result<(), Trouble> {
    if reach.provider == Provider::OpenRouter { get(reach, "/key").map(drop) } else { Ok(()) }
}

pub fn list_models(reach: &Reach) -> Result<Vec<Model>, Trouble> {
    match reach.provider {
        Provider::Ollama => ollama_models(reach),
        Provider::Anthropic => Ok(list(&get(reach, "/models?limit=1000")?, |m, v| {
            let can = |path: &str| v["capabilities"].pointer(path).is_some_and(|c| c["supported"] == json!(true));
            m.title = v["display_name"].as_str().unwrap_or(&m.id).into();
            m.window = v["max_input_tokens"].as_u64();
            m.vision = v["capabilities"]["image_input"]["supported"].as_bool();
            m.adaptive = can("/thinking/types/adaptive");
            m.effort = can("/effort");
            m.compacts = can("/context_management/compact_20260112");
            true
        })),
        Provider::OpenRouter => Ok(list(&get(reach, "/models")?, |m, v| {
            let has = |list: &Value, what: &str| list.as_array().is_some_and(|l| l.iter().any(|x| x == what));
            m.title = v["name"].as_str().unwrap_or(&m.id).into();
            m.window = v["context_length"].as_u64();
            m.vision = Some(has(&v["architecture"]["input_modalities"], "image"));
            has(&v["supported_parameters"], "tools")
        })),
        // These list everything they have, with nothing but names to go by.
        provider => {
            let mut models = list(&get(reach, "/models")?, |m, _| {
                if let Some(id) = m.id.strip_prefix("models/") {
                    (m.title, m.id) = (id.into(), id.to_string());
                }
                provider == Provider::Custom || chats(&m.id)
            });
            if provider == Provider::OpenAi {
                models.sort_by(|a, b| b.id.cmp(&a.id));
            }
            Ok(models)
        }
    }
}

fn chats(id: &str) -> bool {
    const OTHERS: [&str; 19] = [
        "embed", "tts", "audio", "realtime", "transcribe", "whisper", "image", "dall-e", "moderation", "sora", "veo", "imagen", "instruct", "babbage", "davinci",
        "search", "aqa", "live", "robotics",
    ];
    !OTHERS.iter().any(|o| id.contains(o))
}

/// Reads the list that all but Ollama agree on. `look` fills in the rest and says whether the model is of use.
fn list(answer: &Value, look: impl Fn(&mut Model, &Value) -> bool) -> Vec<Model> {
    let each = answer["data"].as_array().into_iter().flatten();
    each.filter_map(|v| {
        let mut m = Model::named(v["id"].as_str()?);
        look(&mut m, v).then_some(m)
    })
    .collect()
}

fn ollama_models(reach: &Reach) -> Result<Vec<Model>, Trouble> {
    let tags = get(reach, "/api/tags")?;
    let names: Vec<_> = tags["models"].as_array().into_iter().flatten().filter_map(|m| m["name"].as_str()).collect();
    let mut models = vec![];
    for name in names {
        let about = send(reach, "/api/show", Some(&json!({"model": name}).to_string()), QUICK).and_then(read);
        // One model that cannot be read must not hide the others.
        let Ok(about) = about else { continue };
        models.extend(ollama_model(name, &about));
    }
    // Those that can see come first.
    models.sort_by_key(|m| m.vision != Some(true));
    Ok(models)
}

/// None if it cannot use tools, without which it is of no use here.
fn ollama_model(name: &str, about: &Value) -> Option<Model> {
    let can = |what: &str| about["capabilities"].as_array().is_some_and(|c| c.iter().any(|x| x == what));
    can("tools").then(|| Model {
        title: name.trim_end_matches(":latest").into(),
        vision: Some(can("vision")),
        window: about["model_info"].as_object().and_then(|i| i.iter().find(|(k, _)| k.ends_with(".context_length"))).and_then(|(_, v)| v.as_u64()),
        ..Model::named(name)
    })
}

/// What to use until the user picks one: capable, but not the most expensive.
pub fn favourite(provider: Provider, models: &[Model]) -> Option<&Model> {
    let wanted: &[&str] = match provider {
        Provider::Anthropic => &["claude-sonnet"],
        Provider::OpenAi => &["terra", "sol", "gpt-5"],
        Provider::Google => &["pro-latest", "flash-latest", "flash"],
        Provider::OpenRouter => &["anthropic/claude-sonnet"],
        _ => &[],
    };
    wanted.iter().find_map(|w| models.iter().find(|m| m.id.contains(w))).or_else(|| models.first())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_understood_and_keys_protected() {
        let tidy = |typed: &str, key| tidy_address(Provider::Custom, typed, key).ok();
        assert_eq!(tidy(" localhost:1234/v1/ ", true).as_deref(), Some("http://localhost:1234/v1"));
        assert_eq!(tidy("example.com/v1", true).as_deref(), Some("https://example.com/v1"));
        assert_eq!(tidy("http://192.168.1.5:8000/v1", false).as_deref(), Some("http://192.168.1.5:8000/v1"));
        assert_eq!(tidy_address(Provider::Ollama, "192.168.1.5:11434", false).unwrap(), "http://192.168.1.5:11434");
        for (bad, key) in [("http://192.168.1.5/v1", true), ("file:///etc/passwd", false), ("http://", false), ("http://localhost@evil.example/v1", true), ("a b", false)] {
            assert_eq!(tidy(bad, key), None, "{bad}");
        }
        assert!(is_here("http://[::1]:80/x") && !is_here("http://localhost.evil.example/"));
        let reach = Reach { provider: Provider::Custom, address: "http://192.0.2.1".into(), key: Some("k".into()), context: 0 };
        assert!(matches!(get(&reach, "/models"), Err(Trouble::Unreachable(why)) if why.contains("https")));
    }

    #[test]
    fn only_models_that_can_use_tools_count() {
        let about = json!({"capabilities": ["completion", "tools", "vision"], "model_info": {"general.x": 1, "qwen3vl.context_length": 262144}});
        let m = ollama_model("qwen3-vl:latest", &about).unwrap();
        assert!(m.title == "qwen3-vl" && m.id == "qwen3-vl:latest" && m.vision == Some(true) && m.window == Some(262_144));
        assert!(ollama_model("x", &json!({"capabilities": ["completion"]})).is_none());
        assert!(chats("gpt-6.1-terra") && !chats("gpt-image-2") && !chats("text-embedding-3-large"));
        let reach = Reach { provider: Provider::Ollama, address: "http://localhost:11434".into(), key: None, context: 32_768 };
        assert_eq!(ollama_holds(&reach, &m), Some(32_768));
        assert_eq!(ollama_holds(&reach, &Model::named("big:cloud")), None);
    }

    #[test]
    fn errors_are_put_in_words() {
        assert_eq!(reason(r#"{"error": {"message": "No such model"}}"#, 404), "No such model");
        assert_eq!(reason(r#"[{"error": {"message": "Bad"}}]"#, 400), "Bad");
        assert_eq!(reason(r#"{"error": "model not found"}"#, 404), "model not found");
        assert!(reason("", 500).contains("500"));
    }
}
