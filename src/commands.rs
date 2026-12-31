//! What starts with a slash in a text field: things to do at once, without the AI, and the user's skills.
//! Everything here runs on the UI's thread.

use crate::console;
use crate::skills::{self, Shelf};
use crate::talk::{self, Panel};
use crate::ui::{on_ui, Ui};
use crate::update;
use std::sync::atomic::Ordering::SeqCst;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum What {
    Help,
    Panel,
    Clear,
    Stop,
    History,
    Usage,
    Model,
    Provider,
    Skill,
    Knowledge,
    Voice,
    Low,
    Update,
    Quit,
}

struct Known {
    what: What,
    name: &'static str,
    /// Other words for the same.
    also: &'static [&'static str],
    /// What may follow it. The others stand alone.
    takes: Option<&'static str>,
    about: &'static str,
}

const fn known(what: What, name: &'static str, also: &'static [&'static str], takes: Option<&'static str>, about: &'static str) -> Known {
    Known { what, name, also, takes, about }
}

const KNOWN: [Known; 14] = [
    known(What::Panel, "panel", &["settings"], None, "Open the control panel"),
    known(What::Clear, "clear", &["new"], None, "Start a new conversation"),
    known(What::Stop, "stop", &[], None, "Stop the work, like Esc"),
    known(What::History, "history", &[], None, "Show or hide the conversation so far"),
    known(What::Usage, "usage", &[], None, "Show or hide limits and tokens"),
    known(What::Model, "model", &["models"], Some("name"), "Use another model, or list them"),
    known(What::Provider, "provider", &["providers"], Some("name"), "Use another provider, or list them"),
    known(What::Skill, "skill", &["skills"], Some("name"), "Do a task you saved, or list them"),
    known(What::Knowledge, "knowledge", &["kb"], Some("folder"), "Talk to other folders, all or off, or list them"),
    known(What::Voice, "voice", &["mic"], None, "Turn the microphone on or off"),
    known(What::Low, "low", &[], None, "Turn low token usage on or off"),
    known(What::Update, "update", &[], None, "Look for a new version"),
    known(What::Quit, "quit", &["exit"], None, "Quit DeskPincer"),
    known(What::Help, "help", &[], None, "List these commands"),
];

/// How many models or providers to list. Some providers have hundreds.
const LISTED: usize = 12;

#[derive(Debug, PartialEq)]
pub enum Command {
    Do(What, String),
    Unknown(String),
}

/// Whether a skill cannot be started with this name alone, because it is one of ours.
pub fn is_taken(name: &str) -> bool {
    KNOWN.iter().any(|k| k.name == name || k.also.contains(&name))
}

/// How a skill is started.
pub fn of_skill(name: &str) -> String {
    if is_taken(name) { format!("/skill {name}") } else { format!("/{name}") }
}

/// For the control panel, which lists them while the user types.
pub fn all() -> Vec<serde_json::Value> {
    KNOWN.iter().map(|k| serde_json::json!({"name": k.name, "also": k.also, "takes": k.takes, "about": k.about})).collect()
}

/// The command in what the user wrote. None if it is a request, which may also start with a slash: "/etc/hosts is
/// broken", or "/clear the table".
pub fn parse(text: &str) -> Option<Command> {
    parse_with(text, |word| skills::is_there(word))
}

fn parse_with(text: &str, is_skill: impl Fn(&str) -> bool) -> Option<Command> {
    let text = text.trim().strip_prefix('/')?;
    let (word, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let (word, rest) = (word.to_lowercase(), rest.trim());
    if word.is_empty() {
        return rest.is_empty().then(|| Command::Do(What::Help, String::new()));
    }
    match KNOWN.iter().find(|k| k.name == word || k.also.contains(&word.as_str())) {
        Some(k) => (rest.is_empty() || k.takes.is_some()).then(|| Command::Do(k.what, rest.into())),
        None if is_skill(&word) => Some(Command::Do(What::Skill, format!("{word} {rest}").trim_end().into())),
        None => (rest.is_empty() && word.chars().all(|c| c.is_ascii_alphabetic() || c == '-')).then_some(Command::Unknown(word)),
    }
}

/// The commands that what is being typed could still become, as Markdown.
pub fn hints(typed: &str) -> Option<String> {
    if !typed.starts_with('/') {
        return None;
    }
    let skills = skills::direct(&typed[1..].to_lowercase());
    let known = known_hints(typed);
    if skills.is_empty() { known } else { Some(known.map(|k| k + "\n").unwrap_or_default() + &skills) }
}

fn known_hints(typed: &str) -> Option<String> {
    let word = typed.strip_prefix('/')?.to_lowercase();
    // Once something follows, only a command that takes it is still one.
    let (start, over) = word.split_once(char::is_whitespace).map_or((word.as_str(), false), |(w, _)| (w, true));
    if matches!(start, "skill" | "skills") {
        return Some(skills::hints(&word[start.len()..]));
    }
    let fits = |k: &&Known| {
        let mut names = k.also.iter().chain([&k.name]);
        if over { k.takes.is_some() && names.any(|n| *n == start) } else { names.any(|n| n.starts_with(start)) }
    };
    let found: Vec<_> = KNOWN.iter().filter(fits).collect();
    (!found.is_empty()).then(|| list(&found))
}

fn list(commands: &[&Known]) -> String {
    let line = |k: &&Known| format!("- **/{}**{}: {}", k.name, k.takes.map(|t| format!(" {t}")).unwrap_or_default(), k.about);
    commands.iter().map(line).collect::<Vec<_>>().join("\n")
}

/// Whether it changes how the AI works. As in the control panel, that waits until the work is done.
fn is_change(what: What) -> bool {
    matches!(what, What::Model | What::Provider | What::Knowledge | What::Low | What::Update)
}

/// Answers where the user typed it.
fn explain(ui: &Ui, text: String) {
    if ui.console().is_visible() { console::explain(ui, text) } else { ui.explain(text) }
}

pub fn run(ui: &Ui, command: Command) {
    let (what, rest) = match command {
        Command::Do(what, rest) => (what, rest),
        Command::Unknown(word) => return explain(ui, format!("There is no command **/{word}**. There are:\n\n{}", list(&KNOWN.iter().collect::<Vec<_>>()))),
    };
    let (talk, ctl) = (ui.talk(), ui.control());
    let busy = ctl.busy.load(SeqCst);
    if busy && is_change(what) {
        return explain(ui, "I am working on something. Stop me or wait until I am done, then change this.".into());
    }
    match what {
        What::Help => explain(ui, list(&KNOWN.iter().collect::<Vec<_>>())),
        What::Panel => console::open(ui),
        What::Clear => ui.new_conversation(),
        What::Stop if busy => talk.agent.stop("Stopped."),
        What::Stop => {
            let talking = talk.narrator.speech.sounding();
            talk.narrator.speech.hush();
            if !talking {
                explain(ui, "I am not working on anything.".into());
            }
        }
        // The control panel shows both itself.
        What::History | What::Usage if ui.console().is_visible() => {}
        What::History => ui.toggle_history(),
        What::Usage => ui.toggle_usage(),
        What::Skill => match Shelf::open().map_err(|e| format!("{e:#}")).and_then(|s| s.choose(&rest)) {
            Ok((skill, details)) => {
                // The AI needs the screen, and the keyboard for the app underneath. `agent.rs` puts in the steps.
                console::clear_the_way(ui);
                ui.let_go();
                ui.send(format!("{} {details}", of_skill(&skill.name)).trim_end().into());
            }
            Err(why) => explain(ui, why),
        },
        What::Knowledge => {
            explain(ui, talk.agent.knowledge.choose_named(&rest));
            // The text field says whom the user talks to.
            ui.show_voice();
        }
        What::Voice => {
            console::clear_the_way(ui);
            talk::press(ui);
        }
        What::Low => {
            let on = !ctl.low_tokens.load(SeqCst);
            talk.agent.choose_low_tokens(on);
            changed(format!("Low token usage is {}.", if on { "on" } else { "off" }));
        }
        What::Model => {
            let (models, current) = ui.console().models();
            // Some servers do not say what they have.
            if models.is_empty() && !rest.is_empty() {
                talk.agent.choose_model(&rest);
                return changed(format!("Using `{rest}`."));
            }
            let models: Vec<_> = models.into_iter().map(|(id, title)| Choice { now: id == current, names: [title, id.clone()], it: id }).collect();
            match choose(&models, &rest, "model") {
                Ok(m) if m.now => explain(ui, format!("Already using `{}`.", m.names[0])),
                Ok(m) => {
                    talk.agent.choose_model(&m.it);
                    changed(format!("Using `{}`.", m.names[0]));
                }
                Err(why) => explain(ui, why),
            }
        }
        What::Provider => {
            let (providers, current) = ui.console().providers();
            let ready: Vec<_> = providers.into_iter().filter(|(_, ready)| *ready).map(|(p, _)| Choice { now: Some(p) == current, names: [p.name().into(), p.id().into()], it: p }).collect();
            match choose(&ready, &rest, "provider") {
                Ok(p) if p.now => explain(ui, format!("Already using {}.", p.names[0])),
                Ok(p) => {
                    talk.agent.choose_provider(p.it);
                    changed(format!("Using {}.", p.names[0]));
                }
                Err(why) => explain(ui, why),
            }
        }
        What::Update => update::check(ui),
        // Not from within the text field that this came from.
        What::Quit => on_ui(|ui| ui.quit()),
    }
}

/// Says what changed, after the new conversation that it takes has cleared the panel.
fn changed(text: String) {
    on_ui(move |ui| explain(ui, format!("{text} This is a new conversation.")));
}

struct Choice<T> {
    it: T,
    /// What people call it, and its ID.
    names: [String; 2],
    now: bool,
}

/// The one that is meant by `wanted`: by its full name, or by words that only it has. Otherwise says which there are.
fn choose<'a, T>(all: &'a [Choice<T>], wanted: &str, kind: &str) -> Result<&'a Choice<T>, String> {
    let wanted = wanted.to_lowercase();
    if let Some(c) = all.iter().find(|c| c.names.iter().any(|n| n.to_lowercase() == wanted)) {
        return Ok(c);
    }
    let has = |c: &&Choice<T>| c.names.iter().any(|n| wanted.split_whitespace().all(|w| n.to_lowercase().contains(w)));
    let found: Vec<_> = all.iter().filter(has).collect();
    let (lead, shown) = match found.len() {
        _ if all.is_empty() => return Err(format!("There is no {kind} to choose yet. **/panel** shows how to connect one.")),
        _ if wanted.is_empty() => (format!("To change it, type **/{kind}** and a name."), found),
        0 => (format!("No {kind} matches “{wanted}”. There are:"), all.iter().collect()),
        1 => return Ok(found[0]),
        n => (format!("“{wanted}” fits {n}. Which one?"), found),
    };
    let mut out = lead + "\n";
    for c in shown.iter().take(LISTED) {
        out += &format!("\n- `{}`{}", c.names[0], if c.now { " (in use)" } else { "" });
    }
    if shown.len() > LISTED {
        out += &format!("\n\nAnd {} more. **/panel** shows them all.", shown.len() - LISTED);
    }
    Err(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn does(what: What, rest: &str) -> Option<Command> {
        Some(Command::Do(what, rest.into()))
    }

    #[test]
    fn commands_are_told_from_requests() {
        assert_eq!(parse("/panel"), does(What::Panel, ""));
        assert_eq!(parse("  /CLEAR "), does(What::Clear, ""));
        assert_eq!(parse("/new"), does(What::Clear, ""));
        assert_eq!(parse("/model  opus 5"), does(What::Model, "opus 5"));
        assert_eq!(parse("/skill tidy-desktop Only PDFs"), does(What::Skill, "tidy-desktop Only PDFs"));
        assert_eq!(parse("/"), does(What::Help, ""));
        assert_eq!(parse("/clera"), Some(Command::Unknown("clera".into())));
        for request in ["clear", "", "/clear the table", "/etc/hosts", "/Users/me/a.txt open this", "/tmp is full", "/ is a slash", "what does /clear do"] {
            assert_eq!(parse(request), None, "{request}");
        }
    }

    #[test]
    fn a_skill_is_a_command_of_its_own() {
        let parse = |t: &str| parse_with(t, |w| ["tidy-desktop", "stop"].contains(&w));
        assert_eq!(parse("/Tidy-Desktop  only PDFs"), does(What::Skill, "tidy-desktop only PDFs"));
        assert_eq!(parse("/tidy-desktop"), does(What::Skill, "tidy-desktop"));
        assert_eq!(parse("/tidy"), Some(Command::Unknown("tidy".into())));
        assert_eq!(parse("/stop"), does(What::Stop, ""), "ours go first");
        assert!(is_taken("skills") && is_taken("kb") && !is_taken("tidy-desktop"));
        assert_eq!((of_skill("stop").as_str(), of_skill("tidy-desktop").as_str()), ("/skill stop", "/tidy-desktop"));
        // Ours must not get in the way of the skills we recommend.
        assert!(skills::recommended().iter().all(|s| !is_taken(&s.name)));
    }

    #[test]
    fn hints_narrow_down() {
        let hints = known_hints;
        let count = |t| hints(t).map_or(0, |h| h.lines().count());
        assert_eq!(count("/"), KNOWN.len());
        assert_eq!(count("/h"), 2, "help and history");
        assert_eq!(hints("/ne").unwrap(), "- **/clear**: Start a new conversation");
        assert_eq!(count("/model op"), 1);
        assert_eq!(hints("/skil").unwrap(), "- **/skill** name: Do a task you saved, or list them");
        for none in ["", "hi", "/clear the", "/Users/me", "/xyz"] {
            assert_eq!(count(none), 0, "{none}");
        }
    }

    #[test]
    fn every_name_is_there_once() {
        let mut names: Vec<_> = KNOWN.iter().flat_map(|k| k.also.iter().chain([&k.name])).collect();
        let all = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), all);
        for k in &KNOWN {
            assert_eq!(parse(&format!("/{}", k.name)), does(k.what, ""));
            assert!(include_str!("../README.md").contains(&format!("| `/{}", k.name)), "the README lacks /{}", k.name);
        }
    }

    #[test]
    fn a_name_has_to_be_clear() {
        let all = ["Opus 5", "Opus 4", "Haiku"].map(|n| Choice { it: n, names: [n.into(), format!("claude-{}", n.to_lowercase().replace(' ', "-"))], now: n == "Haiku" });
        let pick = |w| choose(&all, w, "model").map(|c| c.it);
        assert_eq!(pick("opus 5"), Ok("Opus 5"));
        assert_eq!(pick("claude-opus-4"), Ok("Opus 4"));
        assert_eq!(pick("hai"), Ok("Haiku"));
        assert!(pick("opus").unwrap_err().contains("fits 2"));
        assert!(pick("gpt").unwrap_err().contains("No model"));
        assert!(pick("").unwrap_err().contains("`Haiku` (in use)"));
        assert!(choose::<()>(&[], "x", "model").is_err());
    }
}
