//! Works with a model directly, without a provider's program in between: Ollama, and services that take
//! the user's API key.
//!
//! It runs as a process of its own, `deskpincer api-helper <socket>`, that `agent.rs` starts, stops and
//! listens to like any other provider. So it reaches the desktop the same way, through `mcp.rs`, and has
//! nothing but the tools it finds there. The key comes with the first message, over a pipe, because
//! other programs can read a process's arguments and environment.

mod dialect;
mod http;

pub use http::{check_key, embed, list_embedders, list_models, ollama_answers, tidy_address, Model, Trouble};

use crate::process::UnixStream;
use crate::provider::Provider;
use crate::wire::TOOLS;
use anyhow::{bail, Context, Result};
use dialect::{Call, End, Msg, Outcome, Request};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Models that get stuck go round in circles. Someone who is watching stops them sooner.
const MOST_STEPS: usize = 150;
/// Pictures kept for providers that let us forget: the last ones say how things look now.
const PICTURES: usize = 6;

/// How to reach a provider.
#[derive(Clone)]
pub struct Reach {
    pub provider: Provider,
    pub address: String,
    pub key: Option<String>,
    /// What Ollama may keep in mind, in tokens.
    pub context: u64,
}

/// What the app told us and we have not dealt with yet.
#[derive(Default)]
struct Inbox {
    texts: Vec<String>,
    stop: Option<u64>,
    load: bool,
    closed: bool,
}

type Mail = Arc<(Mutex<Inbox>, Condvar)>;

/// Why the work ended early.
enum Halt {
    Stopped,
    Failed(String),
    /// It cannot go on at all.
    Fatal(String),
}

struct Runner {
    reach: Reach,
    model: Model,
    prompt: String,
    effort: String,
    /// How many tokens a conversation may hold before old parts go.
    longest: u64,
    tools: Vec<Value>,
    history: Vec<Msg>,
    /// Someone stopped the last piece of work, which the model does not know yet.
    cut_short: bool,
    /// The model turned out not to take these.
    no_pictures: bool,
    no_effort: bool,
    spent: [u64; 3],
    used: u64,
    mail: Mail,
    say: Box<dyn Fn(Value)>,
    call: Box<dyn FnMut(&str, &Value) -> Result<Value>>,
}

impl Runner {
    fn stopped(&self) -> bool {
        let inbox = self.mail.0.lock().unwrap();
        inbox.stop.is_some() || inbox.closed
    }

    /// Sleeps unless someone stops us. Returns false if they did.
    fn wait(&self, time: Duration) -> bool {
        let end = Instant::now() + time;
        while Instant::now() < end {
            if self.stopped() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        !self.stopped()
    }

    fn take_texts(&mut self) -> bool {
        let texts = std::mem::take(&mut self.mail.0.lock().unwrap().texts);
        let any = !texts.is_empty();
        for mut text in texts {
            if std::mem::take(&mut self.cut_short) {
                text = format!("(I stopped you before you were done.)\n\n{text}");
            }
            self.history.push(Msg::User(text));
        }
        any
    }

    /// Asks the model for its next step.
    fn ask(&mut self) -> Result<dialect::Turn, Halt> {
        let mut tries = 0;
        loop {
            let request = Request {
                reach: &self.reach,
                model: &self.model,
                prompt: &self.prompt,
                effort: (!self.no_effort).then_some(self.effort.as_str()),
                pictures: !self.no_pictures && self.model.vision != Some(false),
                longest: self.longest,
                tools: &self.tools,
                history: &self.history,
            };
            let body = request.body();
            let (tx, rx) = mpsc::channel();
            let cancelled = Arc::new(AtomicBool::new(false));
            let (reach, gone) = (self.reach.clone(), cancelled.clone());
            std::thread::spawn(move || tx.send(http::ask(&reach, &body, &gone)));
            let answer = loop {
                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(answer) => break answer,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break Err(Trouble::Unreachable("the request broke off".into())),
                    Err(_) if self.stopped() => {
                        // The request ends by itself when it notices. Nobody waits for that.
                        cancelled.store(true, SeqCst);
                        return Err(Halt::Stopped);
                    }
                    Err(_) => {}
                }
            };
            let name = self.reach.provider.name();
            match answer {
                Ok(answer) => return dialect::read(self.reach.provider, answer).map_err(Halt::Failed),
                Err(Trouble::Key) => return Err(Halt::Fatal(self.reach.provider.sign_in())),
                Err(Trouble::Busy(_)) if tries < 3 => {
                    tries += 1;
                    if !self.wait(Duration::from_secs([2, 6, 15][tries - 1])) {
                        return Err(Halt::Stopped);
                    }
                }
                Err(Trouble::Busy(why)) => return Err(Halt::Failed(format!("{name} is turning away requests right now: {why}"))),
                Err(Trouble::Unreachable(why)) => return Err(Halt::Failed(format!("I cannot reach {name}: {why}"))),
                Err(Trouble::Refused(status, why)) => {
                    // Models differ in what they take, and many servers only say so when asked.
                    let about = why.to_lowercase();
                    if status == 400 && !self.no_effort && (about.contains("reasoning") || about.contains("effort")) {
                        self.no_effort = true;
                    } else if !self.no_pictures && (about.contains("image") || about.contains("vision") || about.contains("multimodal")) {
                        self.no_pictures = true;
                    } else {
                        return Err(Halt::Failed(format!("{name} refused the request (error {status}): {why}")));
                    }
                }
            }
        }
    }

    fn run(&mut self, call: &Call) -> Outcome {
        let failed = |text: String| Outcome { id: call.id.clone(), name: call.name.clone(), text, pictures: vec![], failed: true };
        if !TOOLS.contains(&call.name.as_str()) {
            return failed(format!("There is no tool called {:?}. You have {}.", call.name, self.tools.iter().filter_map(|t| t["name"].as_str()).collect::<Vec<_>>().join(", ")));
        }
        let args = match &call.args {
            Ok(args) => args,
            Err(e) => return failed(format!("The arguments are not valid JSON: {e}")),
        };
        match (self.call)(&call.name, args) {
            Err(e) => failed(format!("{e:#}")),
            Ok(result) => {
                let parts = || result["content"].as_array().into_iter().flatten();
                Outcome {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    text: parts().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
                    pictures: parts().filter_map(|p| p["data"].as_str()).map(Into::into).collect(),
                    failed: result["isError"] == json!(true),
                }
            }
        }
    }

    fn count(&mut self, t: &dialect::Turn) {
        self.used = t.tokens.iter().sum();
        for (sum, n) in self.spent.iter_mut().zip(t.tokens) {
            *sum += n;
        }
        let [fresh, cached, output] = self.spent;
        (self.say)(json!({"type": "usage", "fresh": fresh, "cached": cached, "output": output, "context": self.used, "window": self.model.window}));
    }

    /// Works on what the user wrote until the model has nothing more to do. Returns what went wrong, if anything.
    fn work(&mut self) -> Result<Option<String>, Halt> {
        let name = self.reach.provider.name();
        for _ in 0..MOST_STEPS {
            if self.stopped() {
                return Err(Halt::Stopped);
            }
            // The newest Claude models insist on an unchanged history and shorten it themselves.
            if !self.model.compacts {
                dialect::forget(&mut self.history, PICTURES, self.used > self.longest);
            }
            let turn = self.ask()?;
            self.count(&turn);
            if !turn.text.trim().is_empty() {
                (self.say)(json!({"type": "say", "text": turn.text.trim()}));
            }
            match turn.end {
                // An unfinished answer may hold half a tool call, so it is left out.
                End::Declined => return Ok(Some(format!("{name} declined to do this."))),
                End::CutOff => return Ok(Some(format!("{name} reached its limit for one answer. Say “go on” to continue."))),
                End::Normal => {}
            }
            if turn.summed_up {
                self.history.clear();
            }
            let silent = turn.calls.is_empty() && turn.text.trim().is_empty();
            self.history.push(Msg::Model(turn.raw));
            if turn.calls.is_empty() {
                if self.take_texts() {
                    continue;
                }
                return Ok(silent.then(|| format!("{} gave an empty answer. Try again, or choose another model.", self.model.title)));
            }
            let outcomes = turn.calls.iter().map(|c| self.run(c)).collect();
            self.history.push(Msg::Tools(outcomes));
            self.take_texts();
        }
        Ok(Some("This is taking very many steps, so I paused. Say “go on” to continue.".into()))
    }

    /// Waits for messages and works on them, until the app goes away. The reason if it cannot go on.
    fn serve(&mut self) -> Option<String> {
        let mail = self.mail.clone();
        loop {
            {
                let mut inbox = mail.1.wait_while(mail.0.lock().unwrap(), |i| i.texts.is_empty() && i.stop.is_none() && !i.load && !i.closed).unwrap();
                if inbox.closed {
                    return None;
                }
                if let Some(run) = inbox.stop.take() {
                    drop(inbox);
                    (self.say)(json!({"type": "stopped", "run": run}));
                    continue;
                }
                if std::mem::take(&mut inbox.load) {
                    // A request may come meanwhile. Ollama has it wait for the same model.
                    let (reach, model) = (self.reach.clone(), self.model.clone());
                    std::thread::spawn(move || http::load(&reach, &model));
                }
                if inbox.texts.is_empty() {
                    continue;
                }
            }
            self.take_texts();
            (self.say)(json!({"type": "active"}));
            match self.work() {
                // Confirmed above.
                Err(Halt::Stopped) => self.cut_short = true,
                Err(Halt::Fatal(why)) => return Some(why),
                Err(Halt::Failed(why)) => (self.say)(json!({"type": "done", "why": why})),
                Ok(why) => (self.say)(json!({"type": "done", "why": why})),
            }
        }
    }
}

/// The app's side of `mcp.rs`.
struct Desk {
    to: UnixStream,
    from: BufReader<UnixStream>,
    next: u64,
}

impl Desk {
    fn open(socket: &str) -> Result<Self> {
        let to = UnixStream::connect(socket)?;
        let mut desk = Desk { from: BufReader::new(to.try_clone()?), to, next: 0 };
        desk.ask("initialize", json!({"protocolVersion": "2025-06-18"}))?;
        Ok(desk)
    }

    fn ask(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next += 1;
        writeln!(self.to, "{}", json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params}))?;
        let mut line = String::new();
        while self.from.read_line(&mut line)? > 0 {
            let mut m: Value = serde_json::from_str(&line)?;
            line.clear();
            if m["id"] == json!(self.next) {
                return if m["error"].is_null() { Ok(m["result"].take()) } else { bail!("{}", m["error"]["message"].as_str().unwrap_or("The tool did not answer.")) };
            }
        }
        bail!("DeskPincer is gone.")
    }
}

/// Which model to use: the user's choice, or a sensible one. Also says if the choice is no longer offered.
fn pick(provider: Provider, models: &[Model], wanted: Option<&str>) -> (Option<Model>, bool) {
    if let Some(m) = models.iter().find(|m| Some(m.id.as_str()) == wanted) {
        return (Some(m.clone()), false);
    }
    // Some servers do not list what they have.
    if let Some(wanted) = wanted.filter(|_| provider == Provider::Custom) {
        return (Some(Model::named(wanted)), false);
    }
    (http::favourite(provider, models).cloned(), wanted.is_some())
}

/// The `api-helper` subcommand.
pub fn helper(socket: &str) -> Result<()> {
    let say = |m: Value| {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{m}").and_then(|_| out.flush());
    };
    let mut first = String::new();
    std::io::stdin().read_line(&mut first)?;
    let start: Value = serde_json::from_str(&first)?;
    let text = |key: &str| start[key].as_str().unwrap_or_default().to_string();
    let provider = Provider::from_id(&text("provider")).context("unknown provider")?;
    let context = start["context"].as_u64().unwrap_or(32_768);
    let reach = Reach { provider, address: text("address"), key: start["key"].as_str().map(Into::into), context };

    let mail = Mail::default();
    let post = mail.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(|l| l.ok()) {
            let Ok(m) = serde_json::from_str::<Value>(&line) else { continue };
            let mut inbox = post.0.lock().unwrap();
            match m["type"].as_str() {
                Some("user") => inbox.texts.extend(m["text"].as_str().map(Into::into)),
                Some("stop") => inbox.stop = m["run"].as_u64(),
                Some("load") => inbox.load = true,
                _ => {}
            }
            post.1.notify_all();
        }
        post.0.lock().unwrap().closed = true;
        post.1.notify_all();
        // The app is gone, or wants us gone. Nothing here is worth finishing.
        std::thread::sleep(Duration::from_millis(500));
        std::process::exit(0);
    });

    let fatal = |why: String| {
        say(json!({"type": "fatal", "why": why}));
        Ok(())
    };
    let models = match list_models(&reach) {
        Ok(models) => models,
        // A server of the user's own may not offer a list.
        Err(Trouble::Refused(..)) if provider == Provider::Custom => vec![],
        Err(e) => return fatal(e.explain(provider)),
    };
    let wanted = start["model"].as_str();
    let (model, gone) = pick(provider, &models, wanted);
    let Some(mut model) = model else {
        return fatal(match provider {
            Provider::Ollama => "Ollama has no model that can use tools yet. Get one that can also see, such as with “ollama pull qwen3-vl”, then choose it in the control panel under Models.".into(),
            _ => format!("Choose a model for {} in the control panel under Models.", provider.name()),
        });
    };
    if gone {
        say(json!({"type": "note", "text": format!("{} no longer offers the model {}, so it uses {}.", provider.name(), wanted.unwrap_or_default(), model.id)}));
    }
    let mut longest = start["longest"].as_u64().unwrap_or(160_000);
    if provider == Provider::Ollama {
        let holds = http::ollama_holds(&reach, &model);
        longest = longest.min(holds.or(model.window).unwrap_or(longest) * 3 / 4);
        model.window = holds.or(model.window);
    }
    if let Some(window) = model.window {
        longest = longest.min(window * 3 / 4);
    }
    say(json!({"type": "ready", "model": model.id, "models": models.iter().map(|m| json!([m.id, m.label()])).collect::<Vec<_>>()}));

    let mut desk = Desk::open(socket)?;
    let tools = desk.ask("tools/list", json!({}))?["tools"].as_array().cloned().unwrap_or_default();
    let mut prompt = text("prompt");
    if model.vision == Some(false) {
        prompt += "\n\nYou cannot see pictures. Go by the list of controls, never ask for a screenshot, and tell the user if a task needs eyes.";
    }
    let mut runner = Runner {
        reach, model, prompt, effort: text("effort"), longest, tools, history: vec![], cut_short: false, no_pictures: false, no_effort: false,
        spent: [0; 3], used: 0, mail, say: Box::new(say),
        call: Box::new(move |name, args| desk.ask("tools/call", json!({"name": name, "arguments": args}))),
    };
    match runner.serve() {
        Some(why) => fatal(why),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;

    /// Answers each request with the next of these, and keeps what was asked.
    fn server(answers: Vec<(u16, String, u64)>) -> (String, Arc<Mutex<Vec<(String, Value)>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(vec![]));
        let log = asked.clone();
        std::thread::spawn(move || {
            for (status, answer, delay) in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut head, mut line, mut length) = (String::new(), String::new(), 0);
                while reader.read_line(&mut line).unwrap() > 2 {
                    if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                    head += &std::mem::take(&mut line);
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                log.lock().unwrap().push((head, serde_json::from_slice(&body).unwrap_or(Value::Null)));
                std::thread::sleep(Duration::from_millis(delay));
                let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}", answer.len());
            }
        });
        (address, asked)
    }

    fn runner(provider: Provider, address: String) -> (Runner, Arc<Mutex<Vec<Value>>>) {
        let said = Arc::new(Mutex::new(vec![]));
        let log = said.clone();
        let runner = Runner {
            reach: Reach { provider, address, key: Some("sk-secret".into()), context: 8192 },
            model: Model::named("m"), prompt: "P".into(), effort: "low".into(), longest: 100_000,
            tools: vec![json!({"name": "look", "description": "Looks", "inputSchema": {"type": "object"}})],
            history: vec![], cut_short: false, no_pictures: false, no_effort: false, spent: [0; 3], used: 0, mail: Mail::default(),
            say: Box::new(move |m| log.lock().unwrap().push(m)),
            call: Box::new(|name, _| Ok(json!({"content": [{"type": "text", "text": format!("{name}: PELICAN")}, {"type": "image", "data": "AAAA"}]}))),
        };
        (runner, said)
    }

    fn ollama(message: Value) -> String {
        // It streams, so the answer comes in lines.
        format!("{}\n{}\n", json!({"message": message, "done": false}), json!({"message": {"role": "assistant", "content": ""}, "done": true, "done_reason": "stop", "prompt_eval_count": 10, "eval_count": 3}))
    }

    #[test]
    fn it_uses_a_tool_and_answers() {
        let call = json!({"role": "assistant", "content": "", "tool_calls": [{"function": {"name": "look", "arguments": {}}}, {"function": {"name": "shell", "arguments": {}}}]});
        let (address, asked) = server(vec![(200, ollama(call), 0), (200, ollama(json!({"role": "assistant", "content": "PELICAN"})), 0)]);
        let (mut r, said) = runner(Provider::Ollama, address);
        r.history.push(Msg::User("What is there?".into()));
        assert!(matches!(r.work(), Ok(None)));
        let asked = asked.lock().unwrap();
        assert!(asked[0].0.starts_with("POST /api/chat "), "{}", asked[0].0);
        assert_eq!(asked[0].1["options"]["num_ctx"], json!(8192));
        let sent = asked[1].1["messages"].as_array().unwrap();
        assert_eq!(sent[3], json!({"role": "tool", "tool_name": "look", "content": "look: PELICAN"}));
        assert!(sent[4]["content"].as_str().unwrap().contains("no tool called"), "only our tools can run");
        assert_eq!(sent[5]["images"], json!(["AAAA"]));
        let said = said.lock().unwrap();
        assert!(said.contains(&json!({"type": "say", "text": "PELICAN"})));
        assert_eq!(said.last().map(|m| m["type"].clone()), Some(json!("say")));
        assert!(said.iter().any(|m| m["type"] == "usage" && m["fresh"] == 20 && m["output"] == 6));
    }

    #[test]
    fn a_model_is_loaded_ahead_with_the_same_room() {
        let (address, asked) = server(vec![(200, ollama(json!({"role": "assistant", "content": ""})), 0)]);
        let (r, _) = runner(Provider::Ollama, address);
        http::load(&r.reach, &r.model);
        let asked = asked.lock().unwrap();
        assert!(asked[0].1["messages"] == json!([]) && asked[0].1["options"]["num_ctx"] == json!(8192));
    }

    #[test]
    fn it_learns_what_a_model_does_not_take() {
        let answer = json!({"choices": [{"message": {"role": "assistant", "content": "Hi"}, "finish_reason": "stop"}]}).to_string();
        let (address, asked) = server(vec![(400, json!({"error": {"message": "This model does not support image input"}}).to_string(), 0), (200, answer, 0)]);
        let (mut r, _) = runner(Provider::Custom, address);
        r.history = vec![Msg::User("Go".into()), Msg::Tools(vec![Outcome { id: "1".into(), name: "look".into(), text: "t".into(), pictures: vec!["AAAA".into()], failed: false }])];
        assert!(matches!(r.work(), Ok(None)));
        let asked = asked.lock().unwrap();
        assert!(asked[0].0.contains("Bearer sk-secret"));
        assert!(asked[0].1.to_string().contains("AAAA") && !asked[1].1.to_string().contains("AAAA"));
    }

    #[test]
    fn deepseek_says_which_models_can_see() {
        let list = json!({"object": "list", "data": [
            {"id": "deepseek-v4-pro", "name": "DeepSeek-V4-Pro", "context_window": 1048576, "input_modalities": ["text"]},
            {"id": "deepseek-flash", "name": "DeepSeek-V4.1-Flash", "context_window": 1048576, "input_modalities": ["text", "image"]},
            {"id": "deepseek-new"},
        ]});
        let (address, asked) = server(vec![(200, list.to_string(), 0)]);
        let (r, _) = runner(Provider::DeepSeek, address);
        let models = list_models(&r.reach).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(asked.lock().unwrap()[0].0.contains("Bearer sk-secret"));
        assert_eq!(models.iter().map(|m| m.vision).collect::<Vec<_>>(), [Some(false), Some(true), None]);
        assert_eq!(models[1].window, Some(1_048_576));
        assert_eq!(pick(Provider::DeepSeek, &models, None).0.unwrap().title, "DeepSeek-V4.1-Flash");
    }

    #[test]
    fn a_stop_does_not_wait_for_the_model_and_a_bad_key_ends_it() {
        let (address, _) = server(vec![(200, ollama(json!({"role": "assistant", "content": "late"})), 3000)]);
        let (mut r, said) = runner(Provider::Ollama, address);
        let mail = r.mail.clone();
        mail.0.lock().unwrap().texts.push("Go".into());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            mail.0.lock().unwrap().stop = Some(7);
            std::thread::sleep(Duration::from_millis(300));
            mail.0.lock().unwrap().closed = true;
            mail.1.notify_all();
        });
        let begun = Instant::now();
        assert!(r.serve().is_none());
        assert!(begun.elapsed() < Duration::from_secs(2));
        assert_eq!(*said.lock().unwrap(), [json!({"type": "active"}), json!({"type": "stopped", "run": 7})]);
        // The next message says what happened.
        r.mail.0.lock().unwrap().texts.push("Go on".into());
        r.take_texts();
        assert!(matches!(r.history.last(), Some(Msg::User(t)) if t.starts_with("(I stopped you")));

        let (address, _) = server(vec![(401, "{}".into(), 0)]);
        let (mut r, _) = runner(Provider::OpenAi, address);
        r.history.push(Msg::User("Go".into()));
        assert!(matches!(r.work(), Err(Halt::Fatal(why)) if why.contains("did not accept the key")));
    }

    #[test]
    fn the_choice_of_model_stands() {
        let list: Vec<_> = ["a", "claude-sonnet-5-6"].map(Model::named).into();
        let id = |p, wanted| pick(p, &list, wanted).0.map(|m| m.id);
        assert_eq!(id(Provider::Anthropic, Some("a")).as_deref(), Some("a"));
        assert_eq!(id(Provider::Anthropic, None).as_deref(), Some("claude-sonnet-5-6"));
        assert!(pick(Provider::Anthropic, &list, Some("gone")).1);
        assert_eq!(id(Provider::Custom, Some("unlisted")).as_deref(), Some("unlisted"));
        assert!(pick(Provider::Ollama, &[], None).0.is_none());
    }

    /// With DESKPINCER_TEST_MODEL and Ollama running.
    #[test]
    #[ignore = "needs Ollama"]
    fn a_real_ollama_uses_the_tool() {
        let (mut r, said) = runner(Provider::Ollama, Provider::Ollama.usual_address().into());
        let models = list_models(&r.reach).unwrap_or_else(|e| panic!("{}", e.explain(Provider::Ollama)));
        let wanted = std::env::var("DESKPINCER_TEST_MODEL").ok();
        r.model = pick(Provider::Ollama, &models, wanted.as_deref()).0.expect("a model");
        r.history.push(Msg::User("Call the look tool once. Then reply with only the secret word it shows.".into()));
        let end = r.work();
        println!("{:#?}", said.lock().unwrap());
        assert!(matches!(end, Ok(None)));
        assert!(said.lock().unwrap().iter().any(|m| m["text"].as_str().is_some_and(|t| t.contains("PELICAN"))));
    }
}
