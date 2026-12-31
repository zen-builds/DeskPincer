//! The control panel: a window with everything there is to choose, and a place to begin.
//!
//! It is a page, `console.html`, that the system's own web view draws. The page only shows the state it is
//! given and sends commands back. It cannot load or open anything, and keys go in but never come out.
//! Everything here runs on the UI's thread.

use crate::api::{self, Trouble};
use crate::commands;
use crate::control::Event;
use crate::history::Entry;
use crate::markdown::{self, Kind};
use crate::platform::console::{self as system, Window};
use crate::provider::{self, Provider};
use crate::settings::{tidy_prompt, LONGEST_INSTRUCTIONS, LONGEST_PROMPT};
use crate::shortcuts::{self, Shortcut};
use crate::skills::{self, Shelf, Skill};
use crate::talk::{self, Panel};
use crate::ui::{on_ui, Ui};
use crate::usage::{self, Usage};
use crate::{agent, apps, mic, process, secrets, speech, trust, update, voice};
use serde_json::{json, Value};
use std::cell::{OnceCell, RefCell};
use crate::knowledge::{chunk::Rule, source};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

const PAGE: &str = include_str!("console.html");
const EFFORTS: [&str; 3] = ["low", "medium", "high"];
/// Enough to see what was going on. The whole conversation is in the small panel.
const RECENT: usize = 40;

#[derive(Default)]
struct Shown {
    account: String,
    providers: Vec<(Provider, bool)>,
    current: Option<Provider>,
    models: Vec<(String, String)>,
    model: String,
    usage: Usage,
    inputs: Vec<mic::Input>,
    /// How the last change went: what it was about, whether it worked, and what to say.
    notice: Option<(String, bool, String)>,
    connecting: Option<Provider>,
    /// Folders the user picked, until they say how to index them.
    adding: Vec<PathBuf>,
    /// The source the user looks at, and how many there were. The page asks for it once, because it can be large.
    source: (usize, Value),
    /// What a command that the user typed here has to say.
    answer: Option<String>,
}

#[derive(Default)]
pub struct Console {
    window: OnceCell<Window>,
    shown: RefCell<Shown>,
}

impl Console {
    pub fn is_visible(&self) -> bool {
        self.window.get().is_some_and(Window::is_visible)
    }

    pub fn window(&self) -> Option<&Window> {
        self.window.get()
    }

    /// ID and title of each model, and the one in use.
    pub fn models(&self) -> (Vec<(String, String)>, String) {
        let s = self.shown.borrow();
        (s.models.clone(), s.model.clone())
    }

    /// Each provider and whether it is ready to use, and the one in use.
    pub fn providers(&self) -> (Vec<(Provider, bool)>, Option<Provider>) {
        let s = self.shown.borrow();
        (s.providers.clone(), s.current)
    }

    /// Keeps what the page shows. Called with every event.
    pub fn note(&self, e: &Event) {
        let mut s = self.shown.borrow_mut();
        match e {
            Event::Account(text) => s.account = text.clone(),
            Event::Providers(list, current) => (s.providers, s.current) = (list.clone(), Some(*current)),
            Event::Models(list, current) => (s.models, s.model) = (list.clone(), current.clone()),
            Event::Usage(now) => s.usage = now.clone(),
            _ => {}
        }
    }

    fn tell(&self, about: &str, ok: bool, text: impl Into<String>) {
        self.shown.borrow_mut().notice = Some((about.into(), ok, text.into()));
    }
}

/// Opens the control panel, or brings it to the front.
pub fn open(ui: &Ui) {
    let console = ui.console();
    if console.window.get().is_none() {
        let page = PAGE.replace("{{MARK}}", &format!("data:image/png;base64,{}", base64(include_bytes!("../icons/mark.png"))));
        match Window::new(ui, &page, |message| on_ui(move |ui| obey(ui, &message))) {
            Ok(w) => drop(console.window.set(w)),
            Err(e) => return ui.say(format!("The control panel did not open: {e:#}. Everything is also in the menu: right-click the DeskPincer icon.")),
        }
    }
    {
        let mut s = console.shown.borrow_mut();
        s.inputs = mic::inputs();
        s.adding.clear();
        s.notice = None;
        s.answer = None;
    }
    ui.talk().agent.look_for_providers();
    ui.talk().agent.get_ready();
    ui.talk().agent.knowledge.look_for_embedders();
    if let Some(w) = console.window.get() {
        w.show();
    }
    refresh(ui);
}

pub fn hide(ui: &Ui) {
    if let Some(w) = ui.console().window.get() {
        w.hide();
    }
}

/// Shows what a command has to say, above the text field it was typed in.
pub fn explain(ui: &Ui, text: String) {
    ui.console().shown.borrow_mut().answer = Some(text);
    refresh(ui);
}

/// The AI needs the screen, and the small panel shows how it goes.
pub fn clear_the_way(ui: &Ui) {
    if ui.console().is_visible() {
        hide(ui);
        ui.appear();
        ui.let_go();
    }
}

/// Esc was pressed over one of our windows while another app has the keyboard.
pub fn dismiss(ui: &Ui) {
    if ui.console().is_visible() { hide(ui) } else { ui.escape() }
}

/// The user is talking to their documents in the control panel, so it stayed open.
static CHATTING: AtomicBool = AtomicBool::new(false);

/// Closes the control panel if it only stayed open for that, because the AI needs the screen now.
pub fn make_way() {
    if CHATTING.swap(false, SeqCst) {
        on_ui(|ui| {
            hide(ui);
            ui.appear();
            ui.let_go();
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}

/// Shows the document that a citation leads to, with the cited words marked.
pub fn show_source(ui: &Ui, link: &str) {
    if !ui.console().is_visible() {
        open(ui);
    }
    let Some((number, quote)) = markdown::source(link) else { return };
    let source = match ui.talk().agent.knowledge.source(number) {
        Ok(s) => s,
        Err(e) => {
            ui.console().tell("busy", false, format!("{e:#}"));
            return refresh(ui);
        }
    };
    // A long PDF takes a moment.
    std::thread::spawn(move || {
        let mut view = source::view(&source, &quote);
        view["number"] = json!(number.to_string());
        on_ui(move |ui| {
            {
                let shown = &mut ui.console().shown.borrow_mut().source;
                *shown = (shown.0 + 1, view);
            }
            refresh(ui);
        });
    });
}

/// The icon was clicked.
pub fn toggle(ui: &Ui) {
    if ui.console().is_visible() { hide(ui) } else { open(ui) }
}

/// Brings the page up to date.
pub fn refresh(ui: &Ui) {
    if let Some(w) = ui.console().window.get().filter(|w| w.is_visible()) {
        w.run(&format!("show({})", state(ui)));
    }
}

fn base64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn blocks(text: &str) -> Vec<Value> {
    let kind = |k: &Kind| match k {
        Kind::Text => json!({"is": "text"}),
        Kind::Heading(_) => json!({"is": "heading"}),
        Kind::Item { depth, marker } => json!({"is": "item", "depth": depth, "marker": marker}),
        Kind::Code => json!({"is": "code"}),
        Kind::Rule => json!({"is": "rule"}),
        Kind::Cell { row, column } => json!({"is": "cell", "row": row, "column": column}),
    };
    let span = |s: &markdown::Span| json!({"text": s.text, "bold": s.bold, "italic": s.italic, "code": s.code, "link": s.link});
    markdown::read(text).iter().map(|b| json!({"kind": kind(&b.kind), "spans": b.spans.iter().map(span).collect::<Vec<_>>()})).collect()
}

fn entry(e: &Entry) -> Value {
    match e {
        Entry::You(t) => json!({"by": "you", "text": t}),
        Entry::Reply(t) => json!({"by": "reply", "blocks": blocks(t)}),
        Entry::Step(t) | Entry::Note(t) => json!({"by": "step", "text": t}),
        Entry::NewConversation => json!({"by": "divider", "text": "New conversation"}),
    }
}

fn skills() -> Value {
    let all = Shelf::open().map(|s| s.all()).unwrap_or_default();
    let show = |s: &Skill| json!({"name": s.name, "typed": commands::of_skill(&s.name), "about": s.about, "steps": s.steps});
    let have: Vec<Skill> = all.iter().filter_map(|(_, s)| s.as_ref().ok().cloned()).collect();
    let installed = all.iter().map(|(folder, s)| {
        let mut row = s.as_ref().map_or_else(|e| json!({"name": folder, "problem": format!("{e:#}")}), show);
        row["folder"] = json!(folder);
        row
    });
    json!({"installed": installed.collect::<Vec<_>>(), "recommended": skills::missing(&have).iter().map(show).collect::<Vec<_>>()})
}

fn state(ui: &Ui) -> Value {
    let (talk, ctl) = (ui.talk(), ui.control());
    let settings = talk.settings.lock().unwrap().clone();
    let s = ui.console().shown.borrow();
    let providers = provider::ALL.map(|p| {
        json!({
            "id": p.id(), "name": p.name(), "site": p.site(),
            "kind": if p == Provider::Ollama { "local" } else if p.is_api() { "key" } else { "program" },
            "ready": s.providers.contains(&(p, true)),
            "known": !s.providers.is_empty(),
            "needsKey": p.needs_key(), "hasKey": settings.keys.contains(p.id()),
            "hasAddress": p.has_address(), "address": if p.has_address() { settings.address(p) } else { String::new() }, "usual": p.usual_address(),
        })
    });
    let speakers: Vec<_> = speech::modules()
        .into_iter()
        .map(|(id, m)| match m {
            Ok(m) => {
                let ready = id != speech::KOKORO || !cfg!(windows) || process::kokoro_installed();
                json!({"id": id, "name": m.name, "about": m.about, "installed": ready, "voices": m.voices.iter().map(|v| json!([v.id, v.name])).collect::<Vec<_>>()})
            }
            Err(e) => json!({"id": id, "name": id, "problem": e.to_string()}),
        })
        .collect();
    let u = &s.usage;
    let now = usage::now();
    let tokens = |t: Option<usage::Tokens>| t.map(|t| json!({"new": usage::long(t.new()), "input": usage::long(t.fresh), "output": usage::long(t.output), "cached": usage::long(t.cached)}));
    let (entries, status) = ui.conversation();
    let first = entries.len().saturating_sub(RECENT);
    json!({
        "system": if cfg!(windows) { "windows" } else { "mac" },
        "version": env!("CARGO_PKG_VERSION"),
        "account": s.account,
        "busy": ctl.busy.load(SeqCst), "status": status,
        "asking": ctl.confirming.load(SeqCst),
        "entries": entries[first..].iter().map(entry).collect::<Vec<_>>(),
        "missing": system::missing(),
        "providers": providers, "provider": s.current.map(Provider::id),
        "connecting": s.connecting.map(Provider::id),
        "models": s.models, "model": s.model,
        "effort": settings.effort, "lowTokens": ctl.low_tokens.load(SeqCst), "context": settings.ollama_context,
        "prompt": settings.system_prompt.filter(|p| !p.trim().is_empty()), "usualPrompt": agent::usual_prompt(), "instructions": settings.instructions,
        "skills": skills(),
        "knowledge": talk.agent.knowledge.state(), "adding": s.adding, "source": s.source.0, "answer": s.answer.as_deref().map(blocks), "commands": commands::all(),
        "voice": {
            "models": voice::MODELS.iter().map(|m| json!({"id": m.id, "title": m.title(), "installed": m.installed()})).collect::<Vec<_>>(),
            "model": settings.voice_model, "on": talk.is_on(), "progress": talk.progress(false),
            "inputs": s.inputs.iter().map(|i| json!([i.id, i.name])).collect::<Vec<_>>(), "input": settings.voice_input, "language": settings.voice_language,
            "speakers": speakers, "speaker": settings.speaker, "speakerProgress": talk.progress(true),
            "speakerVoice": settings.speaker.as_ref().and_then(|s| settings.speaker_voices.get(s)), "headphones": settings.headphones,
        },
        "allowAll": ctl.allow_all.load(SeqCst), "canAllowAll": trust::available(ui),
        "takeover": settings.takeover, "autoUpdate": settings.auto_update, "update": update::menu_title(),
        "shortcuts": {"panel": settings.hotkey, "voice": settings.voice_hotkey},
        "usage": {
            "billing": u.billing,
            "limits": u.limits.iter().map(|l| json!({"name": l.name, "percent": l.percent, "resets": l.resets.filter(|r| *r > now).map(|r| usage::span(r - now))})).collect::<Vec<_>>(),
            "context": u.context.map(|(used, window)| json!({"used": usage::long(used), "window": window.map(usage::long), "percent": u.context_percent()})),
            "task": tokens(u.task), "session": tokens(u.session),
        },
        "notice": s.notice.as_ref().map(|(about, ok, text)| json!({"about": about, "ok": ok, "text": text})),
    })
}

/// Whether a command changes how the AI works. While it works, it could be the one that clicks.
fn is_change(command: &str) -> bool {
    !matches!(command, "ready" | "hide" | "escape" | "send" | "stop" | "new" | "site" | "link" | "microphone" | "access" | "quit" | "seen" | "source" | "sourceGet" | "sourceOpen")
}

/// Does what the page asks for.
fn obey(ui: &Ui, message: &str) {
    let Ok(m) = serde_json::from_str::<Value>(message) else { return };
    let command = m["do"].as_str().unwrap_or_default();
    let value = m["value"].as_str().unwrap_or_default();
    let (talk, ctl, console) = (ui.talk(), ui.control(), ui.console());
    if is_change(command) && ctl.busy.load(SeqCst) && command != "allowAll" {
        console.tell("busy", false, "I am working on something. Stop me or wait until I am done, then change this.");
        return refresh(ui);
    }
    // For settings that take effect without a new conversation.
    let save = |change: &dyn Fn(&mut crate::settings::Settings)| {
        let mut s = talk.settings.lock().unwrap();
        change(&mut s);
        if let Err(e) = s.save() {
            console.tell("busy", false, format!("The settings could not be saved: {e}"));
        }
    };
    let named = Provider::from_id(value);
    match command {
        "hide" => return hide(ui),
        "escape" => {
            // The Esc that stops the work comes here too.
            if ctl.at_work() {
                talk.agent.stop("Stopped.");
            } else if !ctl.just_stopped() {
                return hide(ui);
            }
        }
        "quit" => return ui.quit(),
        "seen" => {
            let mut s = console.shown.borrow_mut();
            (s.notice, s.answer) = (None, None);
        }
        "send" if !value.trim().is_empty() => {
            let command = commands::parse(value);
            // Talking to documents needs no screen. If the AI does want it, see `make_way`.
            let chat = command.is_none() && !talk.agent.knowledge.chosen_names().is_empty();
            CHATTING.store(chat, SeqCst);
            console.shown.borrow_mut().answer = None;
            return match command {
                // Only a skill needs the screen.
                Some(c) => {
                    commands::run(ui, c);
                    refresh(ui);
                }
                None => {
                    if !chat {
                        clear_the_way(ui);
                    }
                    ui.send(value.trim().into());
                    refresh(ui);
                }
            };
        }
        "stop" => talk.agent.stop("Stopped."),
        "new" => ui.new_conversation(),
        "microphone" => {
            hide(ui);
            talk::press(ui);
        }
        "access" => system::open_access(m["value"].as_u64().unwrap_or(0) as usize),
        "site" => {
            if let Some(p) = named.filter(|p| !p.site().is_empty()) {
                let _ = apps::open_url(&format!("https://{}", p.site()));
            }
        }
        "link" => {
            if let Some(url) = markdown::safe_link(value) {
                let _ = apps::open_url(&url);
            }
        }
        "source" => return show_source(ui, value),
        "sourceGet" => {
            if let Some(w) = console.window.get() {
                w.run(&format!("source({})", console.shown.borrow().source.1));
            }
            return;
        }
        "sourceOpen" => {
            let done = talk.agent.knowledge.source(value.parse().unwrap_or(0)).and_then(|s| {
                if !s.path.is_file() {
                    anyhow::bail!("This document is no longer there.");
                }
                if source::opens(&s.path) { apps::open_url(&s.path.to_string_lossy()) } else { apps::reveal(&s.path) }
            });
            if let Err(e) = done {
                console.tell("busy", false, format!("{e:#}"));
            }
        }
        "provider" => {
            if let Some(p) = named {
                console.shown.borrow_mut().notice = None;
                talk.agent.choose_provider(p);
            }
        }
        "model" if !value.is_empty() => talk.agent.choose_model(value),
        "effort" if EFFORTS.contains(&value) => talk.agent.change(|s| s.effort = value.into()),
        "context" => {
            if let Some(n) = m["value"].as_u64().filter(|n| (4096..=1_048_576).contains(n)) {
                talk.agent.change(|s| s.ollama_context = n);
            }
        }
        "lowTokens" => talk.agent.choose_low_tokens(!ctl.low_tokens.load(SeqCst)),
        "systemPrompt" => match tidy_prompt(value, LONGEST_PROMPT) {
            Ok(text) => {
                // Ours is not saved, so that it still improves with new versions.
                let own = Some(text).filter(|t| !t.is_empty() && *t != agent::usual_prompt());
                console.tell(command, true, if own.is_some() { "Saved. This is a new conversation." } else { "Using the default. This is a new conversation." });
                talk.agent.change(|s| s.system_prompt = own);
            }
            Err(why) => console.tell(command, false, why),
        },
        "instructions" => match tidy_prompt(value, LONGEST_INSTRUCTIONS) {
            Ok(text) => {
                console.tell(command, true, "Saved. This is a new conversation.");
                talk.agent.change(|s| s.instructions = text);
            }
            Err(why) => console.tell(command, false, why),
        },
        "baseAdd" => {
            let picked = system::pick_folders(ui, true);
            // Work may have begun while that was open, and then the choice may not be the user's.
            if ctl.busy.load(SeqCst) {
                console.tell("knowledge", false, "I began to work in the meantime, so nothing was added. Try again when I am done.");
                return refresh(ui);
            }
            let (good, bad): (Vec<_>, Vec<_>) = picked.into_iter().map(|p| talk.agent.knowledge.check(&p).map(|_| p)).partition(Result::is_ok);
            let mut s = console.shown.borrow_mut();
            s.adding = good.into_iter().flatten().collect();
            s.notice = bad.into_iter().find_map(Result::err).map(|e| ("knowledge".into(), false, e.to_string()));
        }
        "baseCancel" => console.shown.borrow_mut().adding.clear(),
        "baseSave" => {
            let rule = m["rule"].as_object().map(|_| {
                let number = |key: &str| m["rule"][key].as_u64().unwrap_or(0) as usize;
                serde_json::from_value(m["rule"]["split"].clone()).map(|split| Rule::new(split, number("size"), number("overlap")))
            });
            let rule = match rule.transpose() {
                Ok(r) => r,
                Err(_) => return,
            };
            let meaning = m["meaning"].as_str().filter(|n| !n.is_empty()).map(String::from);
            let knowledge = &talk.agent.knowledge;
            if value.is_empty() {
                let first = knowledge.bases().is_empty();
                let folders = std::mem::take(&mut console.shown.borrow_mut().adding);
                if let Some(e) = folders.iter().filter_map(|f| knowledge.add(f, rule.clone(), meaning.clone()).err()).next() {
                    console.tell("knowledge", false, format!("{e:#}"));
                }
                // The AI only hears about the tool when it starts.
                if first {
                    talk.agent.reset();
                }
                ui.show_voice();
            } else if let Err(e) = knowledge.set(value, rule, meaning) {
                console.tell("knowledge", false, format!("{e:#}"));
            }
        }
        "baseRebuild" => talk.agent.knowledge.sync(value, true),
        "baseChoose" => {
            if let Err(e) = talk.agent.knowledge.choose(value, m["on"] == json!(true)) {
                console.tell("busy", false, format!("The settings could not be saved: {e}"));
            }
            ui.show_voice();
        }
        "baseRemove" => {
            match talk.agent.knowledge.remove(value) {
                Ok(()) => console.tell("knowledge", true, "Removed, with everything I had read in it. The folder itself is as it was."),
                Err(e) => console.tell("knowledge", false, format!("{e:#}")),
            }
            if talk.agent.knowledge.bases().is_empty() {
                talk.agent.reset();
            }
            ui.show_voice();
        }
        "skillInstall" | "skillSave" | "skillAdd" | "skillRemove" => {
            if let Some(done) = change_skill(ui, command, value, &m) {
                match done {
                    Ok(text) => console.tell("skills", true, text),
                    Err(e) => console.tell("skills", false, format!("{e:#}")),
                }
            }
        }
        "skillFolder" => {
            if let Ok(shelf) = Shelf::open() {
                let _ = apps::open_url(&shelf.folder().to_string_lossy());
            }
        }
        "allowAll" => trust::toggle(ui),
        "takeover" => {
            let on = !ctl.takeover.load(SeqCst);
            save(&|s| s.takeover = on);
            ctl.takeover.store(on, SeqCst);
        }
        "autoUpdate" => save(&|s| s.auto_update = !s.auto_update),
        "update" => update::check(ui),
        "connect" => {
            if let Some(p) = named.filter(|p| p.is_api()) {
                connect(ui, p, m["key"].as_str().unwrap_or_default().trim(), m["address"].as_str().unwrap_or_default());
            }
        }
        "forget" => {
            if let Some(p) = named {
                match secrets::forget(p) {
                    Ok(()) => {
                        save(&|s| {
                            s.keys.remove(p.id());
                        });
                        console.tell(p.id(), true, "The key is gone from this computer. To make it useless everywhere, delete it on the provider's website too.");
                        // What runs still knows it. This does not choose another provider: the user does that.
                        if console.shown.borrow().current == Some(p) { talk.agent.reset() } else { talk.agent.look_for_providers() }
                    }
                    Err(e) => console.tell(p.id(), false, format!("{e:#}")),
                }
            }
        }
        "voice" => {
            if let Some(model) = voice::model(value) {
                talk::pick(ui, model);
            }
        }
        "input" => talk::pick_input(ui, m["value"].as_str().filter(|v| !v.is_empty()).map(Into::into)),
        "speaker" => talk::pick_speaker(ui, value),
        "speakerVoice" if !value.is_empty() => talk::pick_speaker_voice(ui, value),
        "headphones" => save(&|s| s.headphones = !s.headphones),
        "speakerFolder" => {
            if let Ok(folder) = speech::folder() {
                let _ = apps::open_url(&folder.to_string_lossy());
            }
        }
        "language" if !value.is_empty() && value.len() <= 8 => {
            save(&|s| s.voice_language = value.into());
            talk::stop(ui);
        }
        "shortcut" => {
            let panel = m["which"] == "panel";
            match shortcuts::assign(if panel { Shortcut::Panel } else { Shortcut::Voice }, value) {
                Ok(()) => {
                    save(&|s| *(if panel { &mut s.hotkey } else { &mut s.voice_hotkey }) = value.into());
                    console.tell("shortcut", true, "Saved.");
                }
                Err(e) => console.tell("shortcut", false, e),
            }
        }
        _ => {}
    }
    refresh(ui);
}

/// Returns what to say, or None if the user changed their mind.
fn change_skill(ui: &Ui, command: &str, value: &str, m: &Value) -> Option<anyhow::Result<String>> {
    let shelf = match Shelf::open() {
        Ok(s) => s,
        Err(e) => return Some(Err(e)),
    };
    let ready = |s: Skill| format!("Type “{}” to use it.", commands::of_skill(&s.name));
    // Work may have begun while a window of ours was open, and then the click may not be the user's.
    let meanwhile = || ui.control().busy.load(SeqCst).then(|| Err(anyhow::anyhow!("I began to work in the meantime, so nothing was changed. Try again when I am done.")));
    Some(match command {
        "skillInstall" => shelf.install(value).map(|s| format!("Installed. {}", ready(s))),
        "skillSave" => {
            let text = |key: &str| m[key].as_str().unwrap_or_default();
            shelf.save(text("was"), value, text("about"), text("steps")).map(|s| format!("Saved. {}", ready(s)))
        }
        "skillAdd" => {
            let from = system::pick_folders(ui, false).into_iter().next()?;
            meanwhile().unwrap_or_else(|| shelf.add(&from).map(|s| format!("Added. {}", ready(s))))
        }
        _ => {
            // One of ours, unchanged, can be installed again. Anything else would be lost.
            let ours = shelf.all().into_iter().any(|(f, s)| f == value && s.is_ok_and(|s| skills::recommended().contains(&s)));
            if !ours && !ui.warn(&format!("Remove the skill “{value}”?"), "This deletes its text from this computer.", "Remove") {
                return None;
            }
            meanwhile().unwrap_or_else(|| shelf.remove(value).map(|_| "Removed.".into()))
        }
    })
}

/// Tries the key or address, and only if it works saves it and uses it from now on.
fn connect(ui: &Ui, provider: Provider, key: &str, typed: &str) {
    let console = ui.console();
    if console.shown.borrow().connecting.is_some() {
        return;
    }
    let settings = ui.talk().settings.clone();
    let mut now = settings.lock().unwrap().clone();
    let saved = now.keys.contains(provider.id());
    if provider.needs_key() && key.is_empty() && !saved {
        return console.tell(provider.id(), false, "Paste your key first.");
    }
    if key.chars().any(|c| c.is_whitespace() || c.is_control()) || !key.is_ascii() {
        return console.tell(provider.id(), false, "That does not look like a key: it has spaces or other characters that keys never have.");
    }
    if provider.has_address() {
        match api::tidy_address(provider, typed, saved || !key.is_empty()) {
            Ok(a) if a.is_empty() && provider == Provider::Custom => return console.tell(provider.id(), false, "Enter the address of your server first."),
            Ok(a) if a.is_empty() || a == provider.usual_address() => drop(now.addresses.remove(provider.id())),
            Ok(a) => drop(now.addresses.insert(provider.id().into(), a)),
            Err(e) => return console.tell(provider.id(), false, e.to_string()),
        }
    }
    {
        let mut s = console.shown.borrow_mut();
        s.connecting = Some(provider);
        s.notice = None;
    }
    let key = (!key.is_empty()).then(|| key.to_string());
    std::thread::spawn(move || {
        let tried = (|| {
            let mut reach = api::Reach { provider, address: now.address(provider), key: key.clone(), context: now.ollama_context };
            if reach.key.is_none() && saved {
                reach.key = Some(secrets::get(provider).map_err(|e| format!("{e:#}"))?);
            }
            // OpenRouter shows its models to anyone, so that says nothing about the key.
            let found = api::check_key(&reach).and_then(|_| api::list_models(&reach));
            let count = match found {
                Ok(models) => models.len(),
                Err(Trouble::Refused(..)) if provider == Provider::Custom => 0,
                Err(e) => return Err(e.explain(provider)),
            };
            if provider == Provider::Ollama && count == 0 {
                return Err("Ollama is running, but has no model that can use tools. Get one that can also see, such as with “ollama pull qwen3-vl”, then try again.".into());
            }
            if let Some(key) = &key {
                secrets::set(provider, key).map_err(|e| format!("{e:#}"))?;
            }
            Ok(count)
        })();
        on_ui(move |ui| {
            let console = ui.console();
            console.shown.borrow_mut().connecting = None;
            match tried {
                // Work that began in the meantime goes first.
                Ok(_) if ui.control().busy.load(SeqCst) => console.tell(provider.id(), false, "It works, but I am busy now. Connect again when I am done."),
                Ok(count) => {
                    {
                        let mut s = settings.lock().unwrap();
                        s.addresses = now.addresses;
                        if key.is_some() {
                            s.keys.insert(provider.id().into());
                        }
                    }
                    console.tell(provider.id(), true, match count {
                        0 => "Connected. It does not say which models it has, so enter the name of one above.".into(),
                        1 => "Connected, with 1 model to use.".into(),
                        n => format!("Connected, with {n} models to choose from."),
                    });
                    ui.talk().agent.choose_provider(provider);
                }
                Err(why) => console.tell(provider.id(), false, why),
            }
            refresh(ui);
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_and_this_file_agree() {
        let here = include_str!("console.rs");
        for part in PAGE.split("send('").skip(1) {
            let command = part.split('\'').next().unwrap();
            assert!(here.contains(&format!("\"{command}\"")), "nobody handles {command}");
        }
        assert!(PAGE.contains("{{MARK}}") && PAGE.contains("default-src 'none'"));
        // Nothing may come from the network.
        assert!(!PAGE.contains("src=\"http") && !PAGE.contains("@import") && !PAGE.contains("innerHTML"));
    }

    #[test]
    fn the_ai_cannot_change_how_it_works() {
        for c in ["provider", "model", "connect", "forget", "takeover", "shortcut", "autoUpdate", "systemPrompt", "instructions", "skillInstall", "skillSave", "skillAdd", "skillRemove", "baseAdd", "baseSave", "baseChoose", "baseRemove", "something new"] {
            assert!(is_change(c), "{c}");
        }
        assert!(!is_change("stop") && !is_change("send"));
    }

    #[test]
    fn replies_reach_the_page_in_pieces() {
        let b = blocks("Hi **you**\n\n- [a](javascript:x)");
        assert_eq!(b[0]["spans"][1], json!({"text": "you", "bold": true, "italic": false, "code": false, "link": null}));
        assert!(b[1]["kind"]["is"] == "item" && b[1]["spans"][0]["link"].is_null());
    }
}
