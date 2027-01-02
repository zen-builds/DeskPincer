//! Reaching a provider: where to send what, what goes wrong, and which models there are.

use super::Reach;
use crate::provider::Provider;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

/// How long Ollama keeps a model in memory that nobody uses.
pub const KEEP: &str = "15m";
const LARGEST: u64 = 64_000_000;
/// A model on this computer may first have to be loaded, and then thinks as slowly as it does.
const PATIENCE: Duration = Duration::from_secs(900);
const QUICK: Duration = Duration::from_secs(20);
/// A kept connection that turns out to be closed says so well within this time.
const STALE: Duration = Duration::from_secs(2);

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

fn new_client(here: bool) -> ureq::Agent {
    let tls = TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build();
    let mut config = ureq::Agent::config_builder()
        .tls_config(tls)
        .http_status_as_error(false)
        // A redirect could take the key somewhere else.
        .max_redirects(0)
        .max_redirects_will_error(false)
        .user_agent("DeskPincer");
    if here {
        config = config.proxy(None);
    }
    config.build().new_agent()
}

/// Shared, because it keeps connections open. Setting up a new one for each step takes time.
fn client(address: &str) -> &'static ureq::Agent {
    static HERE: OnceLock<ureq::Agent> = OnceLock::new();
    static ELSEWHERE: OnceLock<ureq::Agent> = OnceLock::new();
    let here = is_here(address);
    if here { &HERE } else { &ELSEWHERE }.get_or_init(|| new_client(here))
}

/// Whether the other side closed the connection.
fn hung_up(e: &ureq::Error) -> bool {
    use std::io::ErrorKind::*;
    matches!(e, ureq::Error::Io(e) if matches!(e.kind(), UnexpectedEof | ConnectionReset | ConnectionAborted | BrokenPipe | NotConnected))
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
    let mut headers = vec![];
    if let Some(key) = &reach.key {
        headers.push(if reach.provider == Provider::Anthropic { ("x-api-key", key.clone()) } else { ("authorization", format!("Bearer {key}")) });
    }
    if reach.provider == Provider::Anthropic {
        headers.push(("anthropic-version", "2023-06-01".into()));
        headers.push(("anthropic-beta", "compact-2026-01-12".into()));
    }
    let once = |client: &ureq::Agent| {
        let connect = Some(QUICK.min(patience));
        match body {
            Some(body) => {
                let r = client.post(&url).config().timeout_connect(connect).timeout_global(Some(patience)).build();
                headers.iter().fold(r, |r, (k, v)| r.header(*k, v)).header("content-type", "application/json").send(body)
            }
            None => {
                let r = client.get(&url).config().timeout_connect(connect).timeout_global(Some(patience)).build();
                headers.iter().fold(r, |r, (k, v)| r.header(*k, v)).call()
            }
        }
    };
    let begun = Instant::now();
    let answer = match once(client(&url)) {
        // The server may close a kept connection just as we use it. A new one settles that.
        Err(e) if hung_up(&e) && begun.elapsed() < STALE => once(&new_client(is_here(&url))),
        answer => answer,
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

/// Has Ollama load the model, if it is not in memory yet. It must ask for as much room as the requests
/// do, or Ollama loads it again for those.
pub fn load(reach: &Reach, model: &Model) {
    let mut body = json!({"model": model.id, "messages": [], "stream": false, "keep_alive": KEEP});
    if let Some(n) = ollama_holds(reach, model) {
        body["options"] = json!({"num_ctx": n});
    }
    // If this fails, the request itself will say why.
    let _ = send(reach, "/api/chat", Some(&body.to_string()), PATIENCE);
}

/// Whether Ollama is there. Quick, because it is asked whenever the menu opens.
pub fn ollama_answers(address: &str) -> bool {
    let quick = Duration::from_millis(if is_here(address) { 700 } else { 2500 });
    client(address).get(format!("{address}/api/version")).config().timeout_global(Some(quick)).build().call().is_ok_and(|a| a.status().is_success())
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
        Provider::DeepSeek => Ok(list(&get(reach, "/models")?, |m, v| {
            m.title = v["name"].as_str().unwrap_or(&m.id).into();
            m.window = v["context_window"].as_u64();
            m.vision = v["input_modalities"].as_array().map(|l| l.iter().any(|x| x == "image"));
            true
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

/// The models that turn text into numbers for its meaning.
pub fn list_embedders(reach: &Reach) -> Vec<String> {
    let tags = get(reach, "/api/tags").unwrap_or_default();
    let names = tags["models"].as_array().into_iter().flatten().filter_map(|m| m["name"].as_str());
    let can = |name: &&str| {
        let about = send(reach, "/api/show", Some(&json!({"model": name}).to_string()), QUICK).and_then(read).unwrap_or_default();
        about["capabilities"].as_array().is_some_and(|c| c.iter().any(|x| x == "embedding"))
    };
    names.filter(can).map(Into::into).collect()
}

/// The meaning of each text as numbers. Each list has length 1, so that comparing two is a mere product.
pub fn embed(reach: &Reach, model: &str, texts: &[String]) -> Result<Vec<Vec<f32>>, Trouble> {
    let body = json!({"model": model, "input": texts, "truncate": true, "keep_alive": KEEP});
    let answer = read(send(reach, "/api/embed", Some(&body.to_string()), PATIENCE)?)?;
    let list = |v: &Value| {
        let v: Vec<f32> = v.as_array()?.iter().map(|n| n.as_f64().map(|n| n as f32)).collect::<Option<_>>()?;
        let long = v.iter().map(|n| n * n).sum::<f32>().sqrt();
        (long > 0.0).then(|| v.iter().map(|n| n / long).collect())
    };
    let all: Option<Vec<Vec<f32>>> = answer["embeddings"].as_array().and_then(|a| a.iter().map(list).collect());
    all.filter(|a| a.len() == texts.len()).ok_or_else(|| Trouble::Refused(200, "the answer has no embeddings".into()))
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
        // The larger one cannot see pictures.
        Provider::DeepSeek => &["deepseek-flash"],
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

    #[test]
    fn connections_are_kept_and_a_closed_one_is_replaced() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let reach = Reach { provider: Provider::Custom, address: format!("http://{}", listener.local_addr().unwrap()), key: None, context: 0 };
        let server = std::thread::spawn(move || {
            // How many requests each connection brings. The first hangs up on its third instead of answering.
            let mut brought = vec![];
            for answers in [2, 1] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut requests = 0;
                while requests <= answers {
                    let (mut line, mut length) = (String::new(), 0);
                    while reader.read_line(&mut line).unwrap() > 2 {
                        if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                            length = n.trim().parse().unwrap();
                        }
                        line.clear();
                    }
                    reader.read_exact(&mut vec![0; length]).unwrap();
                    requests += 1;
                    if requests <= answers {
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{{}}").unwrap();
                    }
                    if answers == 1 {
                        break;
                    }
                }
                brought.push(requests);
            }
            brought
        });
        for _ in 0..3 {
            assert_eq!(ask(&reach, "{}", &AtomicBool::new(false)), Ok(json!({})));
        }
        assert_eq!(server.join().unwrap(), [3, 1]);
    }

    /// What a kept connection saves. Without a key, so it costs nothing and gets no further than the door.
    #[test]
    #[ignore = "asks real services"]
    fn time_connections() {
        let of = |provider: Provider| {
            move || {
                let reach = Reach { provider, address: provider.usual_address().into(), key: None, context: 0 };
                let url = format!("{}/models", reach.address);
                let kept = new_client(false);
                let time = |client: &ureq::Agent| {
                    let begun = Instant::now();
                    client.get(&url).call().unwrap().body_mut().read_to_string().unwrap();
                    begun.elapsed().as_secs_f64() * 1000.0
                };
                time(&kept);
                let mut pairs = vec![];
                for n in 0..40 {
                    // Taking turns at going first, so that neither gains from it.
                    let first = (n % 2 == 0).then(|| time(&new_client(false)));
                    let again = time(&kept);
                    pairs.push((first.unwrap_or_else(|| time(&new_client(false))), again));
                }
                let median = |mut v: Vec<f64>| {
                    v.sort_by(f64::total_cmp);
                    (v[v.len() / 2 - 1] + v[v.len() / 2]) / 2.0
                };
                println!(
                    "{}: new {:.0} ms, kept {:.0} ms, saved {:.0} ms (medians), quicker in {}/{}", provider.name(),
                    median(pairs.iter().map(|p| p.0).collect()), median(pairs.iter().map(|p| p.1).collect()), median(pairs.iter().map(|p| p.0 - p.1).collect()),
                    pairs.iter().filter(|p| p.1 < p.0).count(), pairs.len()
                );
            }
        };
        let all = [Provider::Anthropic, Provider::OpenAi, Provider::Google].map(|p| std::thread::spawn(of(p)));
        all.into_iter().for_each(|t| t.join().unwrap());
    }
}
