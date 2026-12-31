#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod agent;
mod api;
mod commands;
mod console;
mod control;
mod desktop;
mod geom;
mod guard;
mod history;
mod knowledge;
mod markdown;
mod mcp;
mod provider;
mod scene;
mod secrets;
mod shortcuts;
mod settings;
mod skills;
mod speech;
mod talk;
mod takeover;
mod tree;
mod trust;
mod typing;
mod update;
mod usage;
mod voice;
mod wire;

#[cfg(target_os = "macos")]
#[path = "macos/mod.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows/mod.rs"]
mod platform;
#[cfg(not(any(target_os = "macos", windows)))]
compile_error!("DeskPincer runs on macOS and Windows only.");

// Both platforms offer the same modules, so the rest of the app does not care which one it is on.
use platform::{apps, ax, capture, hooks, input, mic, process, speaker, ui};

use control::Control;
use std::sync::Arc;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    // An update asks this of the new version before it trusts it, so it must stay.
    if args.get(1).is_some_and(|a| a == "version") {
        println!("{}", update::Version::current());
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    if args.get(1).is_some_and(|a| a == "permissions") {
        platform::permissions::Access::print();
        return Ok(());
    }
    platform::prepare();
    match args.get(1).map(String::as_str) {
        Some("mcp-bridge") => mcp::bridge(args.get(2).map(String::as_str).unwrap_or("")),
        Some("api-helper") => api::helper(args.get(2).map(String::as_str).unwrap_or("")),
        Some("pdf-text") => knowledge::read::pdf_helper(),
        #[cfg(target_os = "macos")]
        Some("pdf-page") => platform::pdf::helper(),
        Some("finish-update") => update::finish(&args[2..]),
        // For debugging: run one tool from a terminal, e.g. `deskpincer tool look '{}'`.
        // There is nobody to ask here, so anything that needs a yes is refused.
        // Debug builds only: in the real app, other programs could use this to borrow its permissions.
        #[cfg(debug_assertions)]
        Some("tool") => {
            let ctl = Arc::new_cyclic(|me: &std::sync::Weak<Control>| {
                let me = me.clone();
                Control::new(move |e| {
                    if let control::Event::Confirm(q) = e {
                        eprintln!("would ask: {q}");
                        let me = me.clone();
                        std::thread::spawn(move || me.upgrade().map(|c| c.answer(false)));
                    }
                })
            });
            use mcp::Tools;
            let desk = desktop::Desktop::new(ctl);
            for call in args[2..].chunks(2) {
                let input = serde_json::from_str(call.get(1).map(String::as_str).unwrap_or("{}"))?;
                let start = std::time::Instant::now();
                let out = desk.call(&call[0], input);
                for (i, part) in out["content"].as_array().into_iter().flatten().enumerate() {
                    if let Some(t) = part["text"].as_str() {
                        println!("{t}");
                    } else if let Some(data) = part["data"].as_str() {
                        use base64::Engine;
                        let file = std::env::temp_dir().join(format!("deskpincer-look-{i}.jpg"));
                        std::fs::write(&file, base64::engine::general_purpose::STANDARD.decode(data)?)?;
                        println!("image: {}", file.display());
                    }
                }
                println!("({} ms, error: {})\n", start.elapsed().as_millis(), out["isError"] == true);
            }
            Ok(())
        }
        other => {
            update::wait_for_predecessor(other);
            app(update::Opening::from_argument(other))
        }
    }
}

fn app(opening: update::Opening) -> anyhow::Result<()> {
    use std::sync::Mutex;

    let (settings, settings_note) = settings::Settings::load();
    // If the file cannot be read, it may say no.
    let updates = settings.auto_update && settings_note.is_none();
    let settings = Arc::new(Mutex::new(settings));
    let ctl = Arc::new(Control::new(ui::post));
    ctl.takeover.store(settings.lock().unwrap().takeover, std::sync::atomic::Ordering::SeqCst);
    ctl.low_tokens.store(settings.lock().unwrap().low_tokens, std::sync::atomic::Ordering::SeqCst);
    let socket = mcp::socket_path();
    if mcp::already_running(&socket) {
        eprintln!("DeskPincer is already running. Look for its icon.");
        #[cfg(windows)]
        ui::show_running();
        return Ok(());
    }
    // Before hooks or permission prompts cache the old build's grants. Only the bundled
    // GUI app does this, never helpers, CLI tools, or a second running copy.
    #[cfg(target_os = "macos")]
    let permission_note = platform::permissions::prepare_build().err().map(|e| format!("Could not reset DeskPincer's permissions after this update: {e:#}"));
    let agent = agent::Agent::new(ctl.clone(), settings.clone(), socket.clone());
    let desk = Arc::new(desktop::Desktop::new(ctl.clone()));
    let desk = Arc::new(knowledge::WithKnowledge { desk, knowledge: agent.knowledge.clone(), ctl: ctl.clone() });
    mcp::serve(&socket, Arc::new(agent::Relay { tools: desk, agent: agent.clone() }), agent.pid.clone())?;

    agent.knowledge.follow();

    let stopper = agent.clone();
    hooks::watch(ctl.clone(), move |why| if why == takeover::HIDE { ui::on_ui(console::dismiss) } else { stopper.stop(why) });

    let mut notes: Vec<String> = settings_note.into_iter().collect();
    #[cfg(target_os = "macos")]
    notes.extend(permission_note);
    let wanted = settings.lock().unwrap().clone();
    shortcuts::open()?;
    if let Err(e) = shortcuts::assign(shortcuts::Shortcut::Panel, &wanted.hotkey) {
        notes.push(format!("{e} Click the DeskPincer icon instead."));
    }
    if let Err(e) = shortcuts::assign(shortcuts::Shortcut::Voice, &wanted.voice_hotkey) {
        notes.push(format!("{e} Click the microphone in the panel instead."));
    }
    if updates {
        update::start();
    }
    ui::run(agent, ctl, settings, opening, (!notes.is_empty()).then(|| notes.join("\n")));
    Ok(())
}
