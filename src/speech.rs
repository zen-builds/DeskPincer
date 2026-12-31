//! Talking back: reads replies out with the voice the user chose.
//!
//! A voice is a module: a folder in `voices` in the settings folder with a `voice.json` that says how to get
//! speech out of it, either by running a program for each sentence or by asking a server that speaks OpenAI's
//! speech API. Kokoro is built in on Windows. See "Add your own voice" in the README.

use crate::control::Event;
use crate::markdown::{self, Kind};
use crate::process::{self, Helper, Leash};
use crate::settings::Settings;
use crate::speaker;
use crate::voice::bare;
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::cell::{Cell, RefCell};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{channel, sync_channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The built-in voice.
pub const KOKORO: &str = "kokoro";
/// What a voice says when it is chosen.
pub const SAMPLE: &str = "Hello. This is how I sound.";
/// Sentences are joined up to this many characters, so that there is no gap after each short one.
const SHORT: usize = 40;
/// Longer sentences are split, or the first sound would take too long.
const LONG: usize = 300;
/// Nobody wants to listen to more than this. The panel shows the rest.
const ENOUGH: usize = 700;
/// The last sound is still in the air, and on its way through the microphone, for this long.
const ECHO: Duration = Duration::from_millis(400);

pub struct Sound {
    pub samples: Vec<f32>,
    pub rate: u32,
}

/// A temporary file, gone when dropped.
pub struct Scrap(pub PathBuf);

impl Scrap {
    pub fn new() -> Self {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        Scrap(std::env::temp_dir().join(format!("deskpincer-{}-{}.wav", std::process::id(), COUNT.fetch_add(1, SeqCst))))
    }
}

impl Drop for Scrap {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// ---- Modules ----

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Named {
    pub id: String,
    pub name: String,
}

/// What `voice.json` says.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe {
    name: String,
    #[serde(default)]
    about: String,
    program: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    address: Option<String>,
    #[serde(default)]
    model: String,
    #[serde(default)]
    voices: Vec<Named>,
}

#[derive(Clone, Debug)]
pub struct Module {
    pub id: String,
    pub name: String,
    pub about: String,
    pub voices: Vec<Named>,
    /// Exactly what the file says, so that a changed one needs a new yes.
    pub text: String,
    recipe: Option<Recipe>,
    folder: PathBuf,
}

/// The folder for the user's own voices.
pub fn folder() -> Result<PathBuf> {
    let dir = Settings::folder()?.join("voices");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn is_here(address: &str) -> bool {
    let host = address.split_once("://").map_or(address, |(_, rest)| rest).split(['/', '?', '#']).next().unwrap_or_default();
    // Anything before an @ is a user name that may look like a host.
    let host = host.rsplit('@').next().unwrap_or_default();
    ["127.0.0.1", "localhost", "[::1]"].iter().any(|h| host.strip_prefix(h).is_some_and(|rest| rest.is_empty() || rest.starts_with(':')))
}

impl Module {
    fn read(folder: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(folder.join("voice.json")).context("voice.json could not be read")?;
        let recipe: Recipe = serde_json::from_str(&text).map_err(|e| anyhow!("voice.json has a mistake: {e}"))?;
        match (&recipe.program, &recipe.address) {
            (None, None) => bail!("voice.json needs a “program” or an “address”."),
            (_, Some(a)) if !a.starts_with("http://") && !a.starts_with("https://") => bail!("The “address” in voice.json has to start with http:// or https://."),
            (None, Some(a)) if a.contains("{port}") => bail!("Only an “address” with a “program” can use {{port}}."),
            _ => {}
        }
        let id = folder.file_name().unwrap_or_default().to_string_lossy().into_owned();
        Ok(Module { id, name: recipe.name.clone(), about: recipe.about.clone(), voices: recipe.voices.clone(), text, recipe: Some(recipe), folder: folder.into() })
    }

    /// What the user has to agree to before it is used for the first time, or again after a change.
    pub fn risk(&self) -> Option<String> {
        let r = self.recipe.as_ref()?;
        let far = r.address.as_deref().filter(|a| !is_here(a));
        match (&r.program, far) {
            (Some(p), _) => Some(format!("This voice runs a program on your computer, which can do anything you can:\n\n{} {}\n\nOnly go on if you trust where it came from.", p, r.args.join(" "))),
            (None, Some(a)) => Some(format!("Everything I say would be sent to {a}. That can include what is on your screen.")),
            _ => None,
        }
    }
}

#[cfg(windows)]
fn built_in() -> Option<Module> {
    let voices = process::kokoro_voices().iter().enumerate().map(|(n, name)| Named { id: n.to_string(), name: name.to_string() }).collect();
    Some(Module { id: KOKORO.into(), name: "Kokoro".into(), about: "Natural, English, 344 MB. Runs on this computer.".into(), voices, text: String::new(), recipe: None, folder: PathBuf::new() })
}
/// The app may only load libraries that are signed like itself there.
#[cfg(not(windows))]
fn built_in() -> Option<Module> {
    None
}

/// Every voice there is. One with a mistake is listed with what is wrong.
pub fn modules() -> Vec<(String, Result<Module>)> {
    modules_in(folder().ok().as_deref())
}

fn modules_in(folder: Option<&Path>) -> Vec<(String, Result<Module>)> {
    let mut own: Vec<_> = folder
        .and_then(|f| std::fs::read_dir(f).ok())
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .filter(|(id, path)| path.is_dir() && !(cfg!(windows) && id.eq_ignore_ascii_case(KOKORO)))
        .map(|(id, path)| (id, Module::read(&path)))
        .collect();
    own.sort_by(|a, b| a.0.cmp(&b.0));
    built_in().into_iter().map(|m| (m.id.clone(), Ok(m))).chain(own).collect()
}

pub fn module(id: &str) -> Result<Module> {
    modules().into_iter().find(|(i, _)| i == id).ok_or_else(|| anyhow!("The chosen voice is gone. Choose another one under Voice in the control panel."))?.1
}

// ---- Getting sound out of a module ----

/// Runs a program to its end and returns what it wrote, unless `still` says no before that.
fn run(mut command: Command, input: Option<Vec<u8>>, still: &dyn Fn() -> bool) -> Result<Option<Vec<u8>>> {
    let mut child = command.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let leash = Leash::on(&child);
    // All three at once, so that no full pipe can block it.
    if let (Some(mut to), Some(input)) = (child.stdin.take(), input) {
        std::thread::spawn(move || to.write_all(&input));
    }
    let collect = |mut from: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut all = vec![];
            let _ = from.read_to_end(&mut all);
            all
        })
    };
    let out = collect(Box::new(child.stdout.take().unwrap()));
    let complaints = collect(Box::new(child.stderr.take().unwrap()));
    let end = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let late = Instant::now() > end;
        if late || !still() {
            leash.end(&mut child);
            let _ = child.wait();
            if late { bail!("It took longer than two minutes.") } else { return Ok(None) }
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    if !status.success() {
        let text = String::from_utf8_lossy(&complaints.join().unwrap_or_default()).trim().to_string();
        // The end of it says what went wrong.
        let skip = text.chars().count().saturating_sub(300);
        bail!("It ended with an error. {}", text.chars().skip(skip).collect::<String>());
    }
    Ok(Some(out.join().unwrap_or_default()))
}

/// The program's file: in the module's folder, at a full path, or in one of the folders of PATH.
/// Never in the folder we happen to be in.
fn find(folder: &Path, program: &str) -> Result<PathBuf> {
    let endings: &[&str] = if cfg!(windows) { &["", ".exe"] } else { &[""] };
    let bare = !program.contains(['/', '\\']);
    let path = std::env::var_os("PATH").filter(|_| bare).unwrap_or_default();
    std::iter::once(folder.to_path_buf())
        .chain(std::env::split_paths(&path).filter(|p| p.is_absolute()))
        .flat_map(|f| endings.iter().map(move |e| f.join(format!("{program}{e}"))))
        .find(|p| p.is_file())
        .ok_or_else(|| anyhow!("Its program “{program}” was not found."))
}

/// A voice that is ready to speak.
enum Engine {
    #[cfg(windows)]
    Kokoro(process::Kokoro),
    Each { module: Module, program: PathBuf },
    Server { module: Module, address: String, _helper: Option<Helper> },
}

impl Engine {
    fn start(module: Module) -> Result<Self> {
        let Some(recipe) = module.recipe.clone() else {
            #[cfg(windows)]
            return Ok(Engine::Kokoro(process::Kokoro::load()?));
            #[cfg(not(windows))]
            bail!("This voice is not available here.");
        };
        let program = recipe.program.as_deref().map(|p| find(&module.folder, p)).transpose()?;
        let Some(address) = recipe.address else {
            return Ok(Engine::Each { module, program: program.context("voice.json needs a program")? });
        };
        let Some(program) = program else {
            return Ok(Engine::Server { module, address, _helper: None });
        };
        let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let fill = |t: &str| t.replace("{port}", &port.to_string()).replace("{folder}", &module.folder.to_string_lossy());
        let args: Vec<std::ffi::OsString> = recipe.args.iter().map(|a| fill(a).into()).collect();
        let address = fill(&address);
        let mut helper = Helper::start(&program, args.iter().map(|a| a.as_os_str()))?;
        // Large models take a while to load.
        let end = Instant::now() + Duration::from_secs(180);
        let place = address.split_once("://").map_or("", |(_, r)| r).split('/').next().unwrap_or_default().to_string();
        while TcpStream::connect(&place).is_err() {
            if !helper.running() {
                bail!("Its server ended by itself.");
            }
            if Instant::now() > end {
                bail!("Its server did not answer at {address}.");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(Engine::Server { module, address, _helper: Some(helper) })
    }

    fn say(&self, text: &str, voice: &str, still: &dyn Fn() -> bool) -> Result<Option<Sound>> {
        match self {
            #[cfg(windows)]
            Engine::Kokoro(k) => k.say(text, voice.parse().unwrap_or(0)).map(Some),
            Engine::Each { module, program } => {
                let args = module.recipe.as_ref().map_or(&[][..], |r| &r.args);
                let file = Scrap::new();
                let mut c = process::agent_command(program);
                c.current_dir(&module.folder);
                for a in args {
                    // The text last, or words in it that look like the others would be replaced as well.
                    let a = a.replace("{out}", &file.0.to_string_lossy()).replace("{voice}", voice).replace("{folder}", &module.folder.to_string_lossy());
                    c.arg(a.replace("{text}", text));
                }
                let uses = |what: &str| args.iter().any(|a| a.contains(what));
                let Some(out) = run(c, (!uses("{text}")).then(|| text.as_bytes().to_vec()), still)? else { return Ok(None) };
                let wav = if uses("{out}") { std::fs::read(&file.0).context("It did not write the sound to {out}")? } else { out };
                read_wav(&wav).map(Some)
            }
            Engine::Server { module, address, .. } => {
                let model = module.recipe.as_ref().map_or("", |r| &r.model);
                let ask = serde_json::json!({"model": model, "input": text, "voice": voice, "response_format": "wav"});
                let mut curl = process::curl();
                curl.args(["-sS", "--fail-with-body", "--max-time", "110", "-H", "Content-Type: application/json", "--data-binary", "@-"]);
                if is_here(address) {
                    curl.args(["--noproxy", "*"]);
                }
                curl.arg(format!("{}/audio/speech", address.trim_end_matches('/')));
                let Some(out) = run(curl, Some(ask.to_string().into_bytes()), still)? else { return Ok(None) };
                read_wav(&out).map(Some)
            }
        }
    }
}

/// Reads uncompressed sound and mixes it down to one channel.
fn read_wav(file: &[u8]) -> Result<Sound> {
    if file.len() < 12 || &file[..4] != b"RIFF" || &file[8..12] != b"WAVE" {
        bail!("It did not send a WAV file.");
    }
    let short = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
    let long = |b: &[u8], at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
    let mut format = None;
    let mut at = 12;
    while at + 8 <= file.len() {
        // A server that sends as it goes does not know the length yet and writes a huge one.
        let size = (long(file, at + 4) as usize).min(file.len() - at - 8);
        let body = &file[at + 8..at + 8 + size];
        match &file[at..at + 4] {
            b"fmt " if size >= 16 => format = Some((short(body, 0), short(body, 2) as usize, long(body, 4), short(body, 14))),
            b"data" => {
                let Some((kind, channels, rate, bits)) = format else { break };
                let floats = kind == 3 || (kind == 0xFFFE && bits == 32);
                let one: fn(&[u8]) -> f32 = match (floats, bits) {
                    (false, 16) => |b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0,
                    (false, 24) => |b| i32::from_le_bytes([0, b[0], b[1], b[2]]) as f32 / 2_147_483_648.0,
                    (true, 32) => |b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                    _ => bail!("Its WAV file has {bits} bits per sample in format {kind}. It needs 16-bit, 24-bit or 32-bit float."),
                };
                if channels == 0 || !(8_000..=192_000).contains(&rate) {
                    break;
                }
                let width = bits as usize / 8;
                let samples = body.chunks_exact(width * channels).map(|f| f.chunks_exact(width).map(one).sum::<f32>() / channels as f32);
                return Ok(Sound { samples: samples.map(|s| if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 }).collect(), rate });
            }
            _ => {}
        }
        at += 8 + size + size % 2;
    }
    bail!("Its WAV file is damaged.")
}

// ---- What to say ----

/// The words of a reply, without what only makes sense on screen.
fn spoken(reply: &str) -> String {
    let mut all = String::new();
    for block in markdown::parse(markdown::without_sources(reply)) {
        if matches!(block.kind, Kind::Code | Kind::Rule) {
            continue;
        }
        let text: String = block.spans.iter().map(|s| s.text.as_str()).collect();
        let words: Vec<String> = text.split_whitespace().map(plain).filter(|w| !w.is_empty()).collect();
        let text = words.join(" ");
        if text.is_empty() {
            continue;
        }
        all += &text;
        // List items and headings end without one, and would run into each other.
        all += if text.ends_with(['.', '!', '?', ':', ';', ',', '"', ')']) { " " } else { ". " };
    }
    all.trim().to_string()
}

fn plain(word: &str) -> String {
    // Of an address, only the site is worth hearing.
    let word = match word.find("://") {
        Some(at) if word.contains("http") => {
            let rest = &word[at + 3..];
            rest.split(['/', '?', '#']).next().unwrap_or(rest).trim_start_matches("www.").to_string()
        }
        _ => word.to_string(),
    };
    word.replace(['’', '‘'], "'").replace(['“', '”'], "\"").replace('…', "...").replace(['–', '—'], if word.chars().count() == 1 { "," } else { "-" })
}

/// Pieces to turn into sound one after the other.
fn pieces(text: &str) -> Vec<String> {
    let mut all: Vec<String> = vec![];
    let mut now = String::new();
    let mut said = 0;
    let mut words = text.split_whitespace().peekable();
    while let Some(word) = words.next() {
        if !now.is_empty() {
            now.push(' ');
        }
        now += word;
        let n = now.chars().count();
        let sentence = word.trim_end_matches(['"', '\'', ')']).ends_with(['.', '!', '?']);
        let pause = word.ends_with([',', ';', ':']);
        if (sentence && n >= SHORT) || (pause && n >= LONG / 2) || n >= LONG {
            said += n;
            all.push(std::mem::take(&mut now));
            if said > ENOUGH && words.peek().is_some() {
                all.push("The rest is in the panel.".into());
                return all;
            }
        }
    }
    if !now.is_empty() {
        all.push(now);
    }
    // Programs would take a leading dash for an option.
    all.iter().map(|p| p.trim_start_matches(['-', ' ', '/']).to_string()).filter(|p| p.chars().any(char::is_alphanumeric)).collect()
}

// ---- Speaking ----

/// Which voice to use, and what the user has agreed to.
#[derive(Clone)]
struct Choice {
    module: String,
    voice: String,
    agreed: Option<String>,
}

impl Choice {
    fn of(s: &Settings) -> Option<Self> {
        let module = s.speaker.clone()?;
        Some(Choice { voice: s.speaker_voices.get(&module).cloned().unwrap_or_default(), agreed: s.trusted_speakers.get(&module).cloned(), module })
    }
}

enum Job {
    /// Get ready, since there will be something to say soon.
    Warm(Choice),
    Say(u64, Choice, String),
    /// Let go of the voice's memory.
    Off,
}

#[derive(Default)]
struct State {
    /// Rises when there is something new to say, or to be silent. Whatever has an older number is dropped.
    run: AtomicU64,
    playing: AtomicBool,
    /// When the last sound ended.
    ended: Mutex<Option<Instant>>,
    words: Mutex<String>,
    /// What was being said when the user began to speak over it.
    interrupted: Mutex<Option<String>>,
}

#[derive(Clone)]
pub struct Speech {
    jobs: Sender<Job>,
    state: Arc<State>,
}

impl Speech {
    /// `tell` gets what went wrong.
    fn new(tell: impl Fn(String) + Clone + Send + 'static) -> Self {
        let state = Arc::new(State::default());
        let (jobs, todo) = channel::<Job>();
        // One piece is made while the one before it plays.
        let (made, ready) = sync_channel::<(u64, Sound)>(2);
        let (now, say) = (state.clone(), tell.clone());
        std::thread::spawn(move || {
            for (run, sound) in ready {
                let still = || now.run.load(SeqCst) == run;
                if !still() {
                    continue;
                }
                now.playing.store(true, SeqCst);
                let done = speaker::play(&sound, &still);
                *now.ended.lock().unwrap() = Some(Instant::now());
                now.playing.store(false, SeqCst);
                if let Err(e) = done {
                    if still() {
                        now.run.fetch_add(1, SeqCst);
                        say(e.to_string());
                    }
                }
            }
        });
        let now = state.clone();
        std::thread::spawn(move || {
            let mut loaded: Option<(String, String, Engine)> = None;
            for job in todo {
                let (run, choice, text) = match job {
                    Job::Off => {
                        loaded = None;
                        continue;
                    }
                    Job::Warm(c) => (None, c, String::new()),
                    Job::Say(run, c, text) => (Some(run), c, text),
                };
                let still = || run.is_none_or(|r| now.run.load(SeqCst) == r);
                let mut work = || -> Result<()> {
                    let module = module(&choice.module)?;
                    if module.risk().is_some() && choice.agreed.as_ref() != Some(&module.text) {
                        bail!("Its voice.json has changed. Choose it again under Voice in the control panel if that is all right.");
                    }
                    let same = |l: &(String, String, Engine)| l.0 == module.id && l.1 == module.text;
                    if !loaded.as_ref().is_some_and(same) {
                        // The old one first: two models may not fit.
                        loaded = None;
                        let (id, text) = (module.id.clone(), module.text.clone());
                        loaded = Some((id, text, Engine::start(module)?));
                    }
                    let Some((_, _, engine)) = &loaded else { return Ok(()) };
                    for piece in pieces(&text) {
                        if !still() {
                            break;
                        }
                        let Some(sound) = engine.say(&piece, &choice.voice, &still)? else { break };
                        if made.send((run.unwrap_or(0), sound)).is_err() {
                            break;
                        }
                    }
                    Ok(())
                };
                if let Err(e) = work() {
                    // Start it anew next time: its server may have died.
                    loaded = None;
                    if still() && run.is_some() {
                        tell(format!("I could not speak with the voice “{}”. {e:#}", choice.module));
                    }
                }
            }
        });
        Speech { jobs, state }
    }

    fn say(&self, choice: Choice, text: String) {
        let run = self.state.run.fetch_add(1, SeqCst) + 1;
        *self.state.words.lock().unwrap() = text.clone();
        let _ = self.jobs.send(Job::Say(run, choice, text));
    }

    /// Goes silent at once.
    pub fn hush(&self) {
        self.state.run.fetch_add(1, SeqCst);
    }

    /// Goes silent because we quit, and waits a moment for it. On a Mac the player would go on without us.
    pub fn shut_down(&self) {
        self.hush();
        let end = Instant::now() + Duration::from_millis(300);
        while self.state.playing.load(SeqCst) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Whether something is to be heard, or was a moment ago.
    pub fn sounding(&self) -> bool {
        self.state.playing.load(SeqCst) || self.state.ended.lock().unwrap().is_some_and(|t| t.elapsed() < ECHO)
    }

    /// The user began to speak, or so it seems.
    pub fn interrupt(&self) {
        let over = self.sounding().then(|| self.state.words.lock().unwrap().clone());
        *self.state.interrupted.lock().unwrap() = over;
        self.hush();
    }

    /// Whether what was heard is only our own voice, back through the microphone. Asked once for each message.
    pub fn was_us(&self, heard: &str) -> bool {
        let Some(words) = self.state.interrupted.lock().unwrap().take() else { return false };
        format!(" {} ", bare(&words)).contains(&format!(" {} ", bare(heard)))
    }
}

/// Follows what happens and says what the user should hear.
pub struct Narrator {
    pub speech: Speech,
    settings: Arc<Mutex<Settings>>,
    reply: RefCell<String>,
    working: Cell<bool>,
}

impl Narrator {
    pub fn new(settings: Arc<Mutex<Settings>>, tell: impl Fn(String) + Clone + Send + 'static) -> Self {
        Narrator { speech: Speech::new(tell), settings, reply: RefCell::default(), working: Cell::new(false) }
    }

    pub fn say(&self, text: &str) {
        let choice = Choice::of(&self.settings.lock().unwrap());
        let text = spoken(text);
        match choice {
            Some(c) if !text.is_empty() => self.speech.say(c, text),
            _ => self.speech.hush(),
        }
    }

    /// The voice is turned off.
    pub fn off(&self) {
        self.speech.hush();
        let _ = self.speech.jobs.send(Job::Off);
    }

    /// `listening` is whether the user is speaking right now. Nobody likes to be talked over.
    pub fn follow(&self, e: &Event, listening: bool) {
        let say = |text: &str| if !listening { self.say(text) };
        match e {
            Event::Working(_) => {
                if !self.working.replace(true) {
                    self.speech.hush();
                    if let Some(c) = Choice::of(&self.settings.lock().unwrap()) {
                        let _ = self.speech.jobs.send(Job::Warm(c));
                    }
                }
            }
            // It may say what it is about to do first. Only what it ends with is read out.
            Event::Reply(text) => {
                *self.reply.borrow_mut() = text.clone();
                if text.is_empty() {
                    self.speech.hush();
                }
            }
            Event::Idle => {
                self.working.set(false);
                let reply = self.reply.take();
                if !reply.is_empty() {
                    say(&reply);
                }
            }
            Event::Stopped(_) => {
                self.working.set(false);
                self.reply.take();
                self.speech.hush();
            }
            Event::Problem(text) => {
                self.working.set(false);
                self.reply.take();
                say(text);
            }
            Event::Confirm(question) => say(question),
            Event::ConfirmClosed => self.speech.hush(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("deskpincer-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make(folder: &Path, name: &str, json: &str) -> Result<Module> {
        let dir = folder.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("voice.json"), json).unwrap();
        Module::read(&dir)
    }

    #[test]
    fn replies_are_read_without_their_looks() {
        let reply = "## Done\n\nI **filled in** the form – see [the page](https://a.b/c).\n\n- Name: Priya\n- Total: $7,725.60\n\n```\nlet x = 1;\n```\n\n---\nIt’s at https://www.example.com/a/b?c=d now";
        assert_eq!(spoken(reply), "Done. I filled in the form , see the page. Name: Priya. Total: $7,725.60. It's at example.com now.");
        assert_eq!(spoken("```\ncode\n```"), "");
    }

    #[test]
    fn pieces_are_neither_tiny_nor_endless() {
        assert_eq!(pieces("Done. I filled in the form for you and left it open. Save it?"), ["Done. I filled in the form for you and left it open.", "Save it?"]);
        assert_eq!(pieces("It costs $7,725.60 in all, which is version 1.5 of it."), ["It costs $7,725.60 in all, which is version 1.5 of it."]);
        assert_eq!(pieces("--output=C:\\x"), ["output=C:\\x"]);
        assert!(pieces("...").is_empty() && pieces("").is_empty());
        let long = pieces(&"word ".repeat(1000));
        assert!(long.iter().all(|p| p.chars().count() <= LONG + 4));
        assert_eq!(long.last().unwrap(), "The rest is in the panel.");
        assert!(long.len() < 6, "{}", long.len());
    }

    #[test]
    fn wav_files_of_every_common_kind() {
        let sound = [0.0, 0.5, -0.5, 0.25];
        let near = |s: Sound| s.rate == 24_000 && s.samples.len() == 4 && s.samples.iter().zip(sound).all(|(a, b)| (a - b).abs() < 0.001);
        let plain = crate::voice::wav(&sound, 24_000);
        assert!(near(read_wav(&plain).unwrap()));
        // One that was sent before its length was known.
        let mut streamed = plain.clone();
        streamed[4..8].copy_from_slice(&[255; 4]);
        streamed[40..44].copy_from_slice(&[255; 4]);
        assert!(near(read_wav(&streamed).unwrap()));
        // Two channels of floats, after something else.
        let mut w = b"RIFF\0\0\0\0WAVELIST\x03\0\0\0abc\0fmt \x10\0\0\0".to_vec();
        w.extend([3, 0, 2, 0]);
        w.extend(24_000u32.to_le_bytes());
        w.extend(192_000u32.to_le_bytes());
        w.extend([8, 0, 32, 0]);
        w.extend(b"data");
        w.extend(32u32.to_le_bytes());
        w.extend(sound.iter().flat_map(|s| [s + 0.1, s - 0.1]).flat_map(|s: f32| s.to_le_bytes()));
        assert!(near(read_wav(&w).unwrap()));
        for bad in [&b"ID3 an mp3"[..], b"RIFF", &plain[..20], b""] {
            assert!(read_wav(bad).is_err());
        }
    }

    #[test]
    fn modules_are_found_and_mistakes_explained() {
        let dir = temp("modules");
        let ok = make(&dir, "piper", r#"{"name": "Piper", "program": "piper.exe", "args": ["--out", "{out}"], "voices": [{"id": "a", "name": "Amy"}]}"#).unwrap();
        assert!(ok.risk().unwrap().contains("piper.exe --out {out}"));
        assert!(make(&dir, "here", r#"{"name": "Here", "address": "http://127.0.0.1:8880/v1"}"#).unwrap().risk().is_none());
        assert!(make(&dir, "far", r#"{"name": "Far", "address": "http://192.168.1.5:8880/v1"}"#).unwrap().risk().unwrap().contains("192.168.1.5"));
        for (json, why) in [
            (r#"{"name": "x"}"#, "needs"),
            (r#"{"name": "x", "adress": "http://a"}"#, "adress"),
            (r#"{"name": "x", "address": "ftp://a"}"#, "http"),
            (r#"{"name": "x", "address": "http://a:{port}"}"#, "port"),
        ] {
            assert!(make(&dir, "bad", json).unwrap_err().to_string().contains(why), "{json}");
        }
        let all = modules_in(Some(&dir));
        let own: Vec<_> = all.iter().filter(|(id, _)| id != KOKORO).map(|(id, m)| (id.as_str(), m.is_ok())).collect();
        assert_eq!(own, [("bad", false), ("far", true), ("here", true), ("piper", true)]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_this_computer_counts_as_here() {
        for a in ["http://127.0.0.1:8880/v1", "http://localhost/v1", "https://localhost", "http://[::1]:5/v1"] {
            assert!(is_here(a), "{a}");
        }
        for a in ["http://localhost.evil.com/v1", "http://127.0.0.1.evil.com", "http://localhost@evil.com/", "http://192.168.1.5/localhost"] {
            assert!(!is_here(a), "{a}");
        }
    }

    /// A stand-in for a module's server: answers every request with a sound, and hands over what was asked.
    fn server() -> (u16, Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, asked) = channel();
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let (mut got, mut buf) = (vec![], [0; 4096]);
                loop {
                    let n = s.read(&mut buf).unwrap_or(0);
                    got.extend(&buf[..n]);
                    let text = String::from_utf8_lossy(&got).into_owned();
                    let length = text.to_lowercase().split("content-length: ").nth(1).and_then(|t| t.lines().next()?.trim().parse::<usize>().ok());
                    let body = text.split_once("\r\n\r\n").map_or(0, |(_, b)| b.len());
                    if n == 0 || length.is_some_and(|l| body >= l) {
                        let _ = tx.send(text);
                        break;
                    }
                }
                let wav = crate::voice::wav(&[0.0; 2400], 24_000);
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", wav.len()).as_bytes());
                let _ = s.write_all(&wav);
            }
        });
        (port, asked)
    }

    #[test]
    fn a_server_is_asked_the_way_openai_is() {
        let dir = temp("server");
        let (port, asked) = server();
        let m = make(&dir, "s", &format!(r#"{{"name": "S", "address": "http://127.0.0.1:{port}/v1/", "model": "m1"}}"#)).unwrap();
        let sound = Engine::start(m).unwrap().say("Hello, “Priya”.", "amy", &|| true).unwrap().unwrap();
        assert_eq!((sound.samples.len(), sound.rate), (2400, 24_000));
        let ask = asked.recv().unwrap();
        assert!(ask.starts_with("POST /v1/audio/speech "), "{ask}");
        let body: serde_json::Value = serde_json::from_str(ask.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body, serde_json::json!({"model": "m1", "input": "Hello, “Priya”.", "voice": "amy", "response_format": "wav"}));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The system's own shell stands in for a module's program.
    #[cfg(windows)]
    const COPY: &str = r#"{"name": "P", "program": "cmd.exe", "args": ["/c", "copy", "/b", "{voice}.wav", "{out}"]}"#;
    #[cfg(not(windows))]
    const COPY: &str = r#"{"name": "P", "program": "cp", "args": ["{voice}.wav", "{out}"]}"#;

    #[test]
    fn a_program_makes_a_file_and_its_errors_are_told() {
        let dir = temp("program");
        let m = make(&dir, "p", COPY).unwrap();
        std::fs::write(dir.join("p/amy.wav"), crate::voice::wav(&[0.1; 100], 16_000)).unwrap();
        let engine = Engine::start(m).unwrap();
        assert_eq!(engine.say("Hi", "amy", &|| true).unwrap().unwrap().samples.len(), 100);
        assert!(engine.say("Hi", "bob", &|| true).is_err());
        let gone = make(&dir, "g", r#"{"name": "G", "program": "no-such-program-here"}"#).unwrap();
        assert!(Engine::start(gone).err().unwrap().to_string().contains("not found"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_slow_program_is_ended_when_it_is_no_longer_wanted() {
        let mut c = Command::new(if cfg!(windows) { "ping" } else { "sleep" });
        c.args(if cfg!(windows) { &["-n", "30", "127.0.0.1"][..] } else { &["30"] });
        let begun = Instant::now();
        assert!(run(c, None, &|| begun.elapsed() < Duration::from_millis(200)).unwrap().is_none());
        assert!(begun.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn our_own_voice_is_not_a_message() {
        let speech = Speech::new(|_| {});
        *speech.state.words.lock().unwrap() = "I filled in the form. Do you want me to save it now?".into();
        speech.state.playing.store(true, SeqCst);
        speech.interrupt();
        assert!(speech.was_us("Do you want me to save"));
        assert!(!speech.was_us("save it now"), "asked once for each message");
        speech.interrupt();
        assert!(speech.was_us("want me to save it now?"));
        speech.interrupt();
        assert!(!speech.was_us("Yes, save it."));
        speech.state.playing.store(false, SeqCst);
        speech.interrupt();
        assert!(!speech.was_us("save it now"), "it was quiet, so this was the user");
    }

    #[test]
    fn only_the_last_reply_is_read_and_a_stop_silences() {
        let n = Narrator::new(Arc::new(Mutex::new(Settings::default())), |_| {});
        let run = || n.speech.state.run.load(SeqCst);
        n.follow(&Event::Working("Thinking".into()), false);
        n.follow(&Event::Reply("I will look.".into()), false);
        let before = run();
        n.follow(&Event::Working("Clicking".into()), false);
        n.follow(&Event::Reply("Done.".into()), false);
        assert_eq!((run(), n.reply.borrow().as_str()), (before, "Done."));
        n.follow(&Event::Stopped("Stopped.".into()), false);
        assert!(run() > before && n.reply.borrow().is_empty());
    }

    /// Tries a voice of your own: VOICE_MODULE=folder cargo test -- --ignored a_module_speaks --nocapture
    #[test]
    #[ignore]
    fn a_module_speaks() {
        crate::platform::prepare();
        let module = Module::read(Path::new(&std::env::var("VOICE_MODULE").unwrap())).unwrap();
        println!("{}", module.risk().unwrap_or_default());
        let voice = module.voices.first().map(|v| v.id.clone()).unwrap_or_default();
        let begun = Instant::now();
        let engine = Engine::start(module).unwrap();
        println!("ready after {} ms", begun.elapsed().as_millis());
        let begun = Instant::now();
        let sound = engine.say(SAMPLE, &voice, &|| true).unwrap().unwrap();
        println!("{} ms for {:.1} s", begun.elapsed().as_millis(), sound.samples.len() as f64 / sound.rate as f64);
        speaker::play(&sound, &|| true).unwrap();
        let place = if let Engine::Server { address, .. } = &engine { address.split('/').nth(2).map(String::from) } else { None };
        drop(engine);
        std::thread::sleep(Duration::from_millis(500));
        assert!(place.is_none_or(|p| TcpStream::connect(p).is_err()), "its server must end with us");
    }

    /// Says something out loud, if Kokoro is there: cargo test -- --ignored a_reply_is_heard --nocapture
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn a_reply_is_heard_and_falls_silent() {
        crate::platform::prepare();
        let settings = Settings { speaker: Some(KOKORO.into()), ..Settings::default() };
        let n = Narrator::new(Arc::new(Mutex::new(settings)), |why| panic!("{why}"));
        let wait = |what: &str, on: bool| {
            let begun = Instant::now();
            while n.speech.state.playing.load(SeqCst) != on {
                assert!(begun.elapsed() < Duration::from_secs(20), "{what}");
                std::thread::sleep(Duration::from_millis(2));
            }
            println!("{what}: {} ms", begun.elapsed().as_millis());
        };
        n.follow(&Event::Working("Thinking".into()), false);
        // The voice loads while the AI works.
        std::thread::sleep(Duration::from_secs(3));
        n.follow(&Event::Reply("I **filled in** the booking form for Priya and left it unsaved. Do you want me to save it now?".into()), false);
        n.follow(&Event::Idle, false);
        wait("first sound", true);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(n.speech.sounding());
        n.speech.interrupt();
        wait("silent after the user speaks", false);
        std::thread::sleep(Duration::from_secs(3));
        assert!(!n.speech.sounding(), "the second sentence must not come after all");
    }

    /// Plays a quiet tone and cuts it off: cargo test -- --ignored sound_plays
    #[test]
    #[ignore]
    fn sound_plays_and_stops_at_once() {
        crate::platform::prepare();
        let tone = |seconds: usize| Sound { samples: (0..24_000 * seconds).map(|i| (i as f32 * 0.06).sin() * 0.02).collect(), rate: 24_000 };
        let begun = Instant::now();
        speaker::play(&tone(1), &|| true).unwrap();
        println!("one second took {} ms", begun.elapsed().as_millis());
        assert!((900..1600).contains(&begun.elapsed().as_millis()));
        let begun = Instant::now();
        speaker::play(&tone(5), &|| begun.elapsed() < Duration::from_millis(500)).unwrap();
        println!("cut off after {} ms", begun.elapsed().as_millis());
        assert!(begun.elapsed() < Duration::from_millis(900));
    }
}
