//! The tools the model gets: look at the screen, act on it, point at something.

use crate::apps::{self, App};
use crate::ax::El;
use crate::capture::{self, Shot};
use crate::control::{Control, Event, Mark};
use crate::geom::{self, center, Point, Rect, Size};
use crate::guard::{self, Target, Verdict};
use crate::input::{self, Mods};
use crate::mcp::Tools;
use crate::scene::{self, Line, Memory, Scene, MAX_ITEMS};
use crate::tree::{self, Tree};
use anyhow::{anyhow, bail, Result};
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(180);
/// What a step and the look after it may still take once the user said yes.
const RESERVE: Duration = Duration::from_secs(30);
/// Less than this is not enough to read a question and answer it.
const FAIR: Duration = Duration::from_secs(30);

/// How long to wait for the user's answer, if there is time to ask at all. A yes after the provider gave up
/// would do something that the model believes has failed, and might do again.
fn patience(left: Option<Duration>) -> Option<Duration> {
    left.map_or(Some(PATIENCE), |l| (l >= FAIR).then_some(l.min(PATIENCE)))
}

/// What x and y refer to: the last screenshot that was sent, as long as it still fits what is there.
#[derive(Default)]
struct Sight {
    shot: Option<Shot>,
    /// The front window when that was taken. None if it shows the whole display, which does not move.
    window: Option<Rect>,
    /// The model has the picture, and not only positions in the list.
    sent: bool,
    lost: bool,
}

impl Sight {
    /// Takes in what there is to see `now`, which goes to the model if it is a `picture`. `window` is None if
    /// `now` is the whole display. Returns the shot that positions in the list have to refer to.
    fn update(&mut self, now: Shot, window: Option<Rect>, front: Option<Rect>, picture: bool) -> &Shot {
        let keep = !picture && self.sent && match (&mut self.shot, self.window, front) {
            (Some(old), None, _) => old.area.contains(&center(now.area)),
            (Some(old), Some(then), Some(front)) => {
                let same = (then.size.width - front.size.width).abs() < 2.0 && (then.size.height - front.size.height).abs() < 2.0;
                if same {
                    // It was only moved, and the picture moves with it.
                    old.area.origin.x += front.origin.x - then.origin.x;
                    old.area.origin.y += front.origin.y - then.origin.y;
                    self.window = Some(front);
                }
                same
            }
            _ => false,
        };
        self.lost = !picture && self.sent && !keep;
        if self.lost {
            // Kept, because the window may come back, such as after a dialog.
            return self.shot.as_ref().unwrap();
        }
        if !keep {
            (self.shot, self.window, self.sent) = (Some(now), window, picture);
        }
        self.shot.as_ref().unwrap()
    }

    fn shot(&self) -> Result<&Shot> {
        if self.lost {
            bail!("The window moved or changed size since the last screenshot. Use an element id, or look with screenshot: true.");
        }
        self.shot.as_ref().ok_or_else(|| anyhow!("Look at the screen first."))
    }

    fn locate(&self, x: f64, y: f64) -> Result<Point> {
        let shot = self.shot()?;
        if !shot.contains(x, y) {
            bail!("({x}, {y}) is outside the {}x{} screenshot.", shot.width, shot.height);
        }
        Ok(shot.to_screen(x, y))
    }

    /// The part of the desktop to enlarge.
    fn zoom(&self, [x, y, w, h]: [f64; 4]) -> Result<Rect> {
        let shot = self.shot()?;
        if !shot.contains(x, y) || w < 4.0 || h < 4.0 {
            bail!("That area is outside the screenshot.");
        }
        let a = shot.to_screen(x, y);
        let b = shot.to_screen((x + w).min(shot.width as f64), (y + h).min(shot.height as f64));
        Ok(Rect::new(&a, &Size::new(b.x - a.x, b.y - a.y)))
    }

    /// What to say with that part, once `zoomed`: how positions in it translate to the screenshot.
    fn way_back(&self, zoomed: &Shot) -> Result<String> {
        let shot = self.shot()?;
        let scale = shot.width as f64 / shot.area.size.width;
        let at = ((zoomed.area.origin.x - shot.area.origin.x) * scale, (zoomed.area.origin.y - shot.area.origin.y) * scale);
        Ok(scene::zoom_note(at, zoomed.area.size.width * scale, (zoomed.width, zoomed.height)))
    }
}

#[derive(Default)]
struct Seen {
    memory: Memory,
    /// The run of the last call.
    run: u64,
    elements: HashMap<u32, El>,
    sight: Sight,
}

pub struct Desktop {
    pub ctl: Arc<Control>,
    /// Held for a whole tool call, so two calls never fight over the mouse.
    seen: Mutex<Seen>,
    /// When the result of this call has to be ready, if the provider does not wait forever.
    ends: Mutex<Option<Instant>>,
}

#[derive(Deserialize, Debug, Clone, Copy, Default)]
struct Spot {
    element: Option<u32>,
    x: Option<f64>,
    y: Option<f64>,
}

#[derive(Deserialize, Debug)]
#[serde(tag = "do", rename_all = "snake_case")]
enum Action {
    Click {
        #[serde(flatten)]
        at: Spot,
        #[serde(default)]
        right: bool,
        count: Option<i64>,
        #[serde(default)]
        hold: Vec<String>,
    },
    Hover {
        #[serde(flatten)]
        at: Spot,
    },
    Fill {
        #[serde(flatten)]
        at: Spot,
        text: String,
    },
    Type { text: String },
    Key { keys: String, times: Option<u32> },
    Scroll {
        #[serde(flatten)]
        at: Spot,
        #[serde(default)]
        down: i32,
        #[serde(default)]
        right: i32,
    },
    Drag {
        #[serde(flatten)]
        at: Spot,
        to_element: Option<u32>,
        to_x: Option<f64>,
        to_y: Option<f64>,
    },
    Menu { path: Vec<String> },
    OpenApp { name: String },
    OpenUrl { url: String },
    Wait { ms: u64 },
    WaitFor { text: String, ms: Option<u64> },
}

impl Action {
    /// These actions already wait for the app. Avoid stacking another fixed delay on top.
    fn settle_delay(&self, last: bool) -> Duration {
        if matches!(self, Self::WaitFor { .. } | Self::Wait { ms: 250.. } | Self::OpenUrl { .. }) {
            Duration::ZERO
        } else {
            Duration::from_millis(if last { 250 } else { 60 })
        }
    }
}

#[derive(Deserialize)]
struct Step {
    #[serde(flatten)]
    action: Action,
    /// The model's own warning that this step is hard to undo.
    risk: Option<String>,
}

#[derive(Deserialize)]
struct ActArgs {
    actions: Vec<Step>,
    screenshot: Option<bool>,
}

#[derive(Deserialize, Default)]
struct LookArgs {
    screenshot: Option<bool>,
    zoom: Option<[f64; 4]>,
    #[serde(default)]
    display: bool,
    #[serde(default)]
    all: bool,
}

#[derive(Deserialize)]
struct PointArgs {
    marks: Vec<PointMark>,
}

#[derive(Deserialize)]
struct PointMark {
    #[serde(flatten)]
    at: Spot,
    #[serde(default)]
    label: String,
}

pub fn tool_list() -> Value {
    // Read again on every step, so every word here costs. A parameter whose name says it all has no description.
    let action = json!({
        "do": {"type": "string", "enum": ["click", "hover", "fill", "type", "key", "scroll", "drag", "menu", "open_app", "open_url", "wait", "wait_for"]},
        "element": {"type": "integer", "description": "Id from the list. Prefer it to x, y"},
        "x": {"type": "number", "description": "Pixel in the latest screenshot that is not a zoom"},
        "y": {"type": "number"},
        "right": {"description": "click: true for right-click. scroll: lines"},
        "count": {"type": "integer", "description": "click: 2 for a double-click"},
        "hold": {"type": "array", "items": {"type": "string"}, "description": input::HOLD_HELP},
        "text": {"type": "string"},
        "keys": {"type": "string", "description": input::KEYS_HELP},
        "times": {"type": "integer", "description": "key: how often"},
        "down": {"type": "integer", "description": "scroll: lines, negative is up. 10 is half a page"},
        "to_element": {"type": "integer"}, "to_x": {"type": "number"}, "to_y": {"type": "number"},
        "path": {"type": "array", "items": {"type": "string"}, "description": "menu: such as [\"File\", \"Save\"]"},
        "name": {"type": "string", "description": "open_app"},
        "url": {"type": "string"},
        "ms": {"type": "integer"},
        "risk": {"type": "string", "description": "What will happen, in a few words, if the step sends, posts, buys, deletes or is hard to undo. The user is asked first"}
    });
    json!([
        {
            "name": "look",
            "description": "List the front window's controls and text.",
            "inputSchema": {"type": "object", "properties": {
                "screenshot": {"type": "boolean", "description": "true to see the window too. Default: only if the list says too little"},
                "zoom": {"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 4, "description": "Enlarge only [x, y, width, height] of the latest screenshot"},
                "display": {"type": "boolean", "description": "true for a screenshot of the whole display, not only the front window"},
                "all": {"type": "boolean", "description": "true if the list was cut short"}
            }},
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "act",
            "description": "Do steps in order, then report what changed. Stops at the first that fails. fill replaces a field's content; type types where the cursor is. \
                Line breaks in text only start new lines: to send or submit, press return as its own step. \
                menu picks from the menu bar. After a step that loads something, add wait_for with text you expect.",
            "inputSchema": {"type": "object", "required": ["actions"], "properties": {
                "actions": {"type": "array", "minItems": 1, "items": {"type": "object", "required": ["do"], "properties": action}},
                "screenshot": {"type": "boolean", "description": "true to see the result. Default: only if the list says too little"}
            }}
        },
        {
            "name": "point",
            "description": "Circle things on the user's screen, with short labels. Does not click.",
            "inputSchema": {"type": "object", "required": ["marks"], "properties": {
                "marks": {"type": "array", "maxItems": 8, "items": {"type": "object", "properties": {
                    "element": {"type": "integer"}, "x": {"type": "number"}, "y": {"type": "number"}, "label": {"type": "string"}
                }}}
            }},
            "annotations": {"readOnlyHint": true}
        }
    ])
}

fn text(t: impl Into<String>) -> Value {
    json!({"type": "text", "text": t.into()})
}

fn picture_of(shot: &Shot) -> Value {
    json!({"type": "image", "mimeType": "image/jpeg", "data": base64::engine::general_purpose::STANDARD.encode(&shot.jpeg)})
}

fn target(app: &App, el: Option<&El>) -> Target {
    Target {
        app: app.name.clone(),
        bundle: app.bundle.clone(),
        window: app.window().and_then(|w| w.title()).unwrap_or_default(),
        label: el.map(tree::control_label).unwrap_or_default(),
        role: el.map(|e| e.role()).unwrap_or_default(),
        secure: el.is_some_and(|e| e.is_secure()),
        elevated: app.elevated,
    }
}

/// What a key press would reach.
fn keyboard_target() -> Result<(Target, Option<El>)> {
    let app = apps::front()?;
    let focused = app.focused();
    Ok((target(&app, focused.as_ref()), focused))
}

/// What a click at this point would reach, other than our own windows.
fn mouse_target(p: Point) -> Result<Target> {
    let (app, mut hit) = apps::at(p)?;
    // Name the button, not the text or icon inside it.
    if let Some(el) = &hit {
        if matches!(el.role().as_str(), "AXStaticText" | "AXImage" | "AXGroup" | "AXUnknown") {
            if let Some(parent) = el.parent().filter(|p| matches!(p.role().as_str(), "AXButton" | "AXLink" | "AXMenuItem")) {
                hit = Some(parent);
            }
        }
    }
    Ok(target(&app, hit.as_ref()))
}

impl Desktop {
    pub fn new(ctl: Arc<Control>) -> Self {
        Desktop { ctl, seen: Mutex::new(Seen::default()), ends: Mutex::new(None) }
    }

    fn look(&self, seen: &mut Seen, args: LookArgs) -> Result<Vec<Value>> {
        self.ctl.emit(Event::Working("Looking at the screen".into()));
        if let Some(zoom) = args.zoom {
            let area = seen.sight.zoom(zoom)?;
            let zoomed = capture::capture(center(area), Some(area), scene::picture(false), true)?;
            return Ok(vec![text(seen.sight.way_back(&zoomed)?), picture_of(&zoomed)]);
        }
        self.observe(seen, args.screenshot.or(args.display.then_some(true)), args.display, false, args.all)
    }

    /// `picture`: whether to take a screenshot. None leaves that to what the list says. `display`: of
    /// everything, not only the front window.
    fn observe(&self, seen: &mut Seen, picture: Option<bool>, display: bool, changes: bool, all: bool) -> Result<Vec<Value>> {
        let low = self.ctl.low_tokens.load(SeqCst);
        let limits = scene::picture(low);
        let app = apps::front()?;
        app.wake();
        let window = app.window();
        let front = window.as_ref().and_then(|w| w.frame());
        let place = front.map(center).unwrap_or_else(input::pointer);
        // On a large display the window is often a small part of it, and the rest costs tokens and legibility.
        let view = match front.filter(|_| !display) {
            Some(f) => geom::view(capture::measure(place, None, limits)?.area, front, &app.over(f)),
            None => None,
        };

        // An open menu is on top of the window, so it comes first.
        let tree_of: Vec<El> = app.popups().into_iter().chain(window.clone()).collect();
        let reader = std::thread::spawn(move || {
            let (mut items, mut truncated) = (vec![], false);
            let end = Instant::now() + Duration::from_millis(900);
            for w in tree_of {
                let part = tree::read_window(&w, MAX_ITEMS.saturating_sub(items.len()), end.saturating_duration_since(Instant::now()));
                truncated |= part.truncated;
                items.extend(part.items);
            }
            Tree { items, truncated }
        });
        // Positions use a screenshot's scale even when no picture is taken.
        let mut shot = if picture == Some(true) { capture::capture(place, view, limits, false) } else { capture::measure(place, view, limits) };
        let tree = reader.join().unwrap_or(Tree { items: vec![], truncated: false });
        let title = window.and_then(|w| w.title()).unwrap_or_default();
        let corner = front.map_or(Point::new(0.0, 0.0), |f| f.origin);
        let (mut lines, mut elements, mut middles) = (vec![], vec![], vec![]);
        for item in tree.items {
            let middle = center(item.frame);
            let spot = ((middle.x - corner.x).round() as i64, (middle.y - corner.y).round() as i64);
            lines.push(Line { at: (0, 0), spot, key: item.key, text: item.text, control: item.control, named: item.named });
            elements.push(item.el);
            middles.push(middle);
        }
        let mut scene = Scene { app: app.name.clone(), title, size: (0, 0), moved: false, lines, truncated: tree.truncated };
        let picture = picture.unwrap_or_else(|| scene.needs_picture());
        if picture && shot.as_ref().is_ok_and(|s| s.jpeg.is_empty()) {
            shot = capture::capture(place, view, limits, false);
        }
        let mut shot = shot?;
        let image = picture.then(|| picture_of(&shot));
        shot.jpeg = vec![];
        let was_lost = seen.sight.lost;
        let base = seen.sight.update(shot, view.and(front), front, picture);
        scene.size = (base.width, base.height);
        scene.lines.iter_mut().zip(middles).for_each(|(l, m)| l.at = base.to_image(m));
        scene.moved = seen.sight.lost && !was_lost;
        let (told, ids) = seen.memory.tell(&scene, changes, all, low, picture);
        seen.elements = ids.into_iter().zip(elements).filter_map(|(id, el)| Some((id?, el))).collect();
        let mut content = vec![text(told)];
        content.extend(image);
        Ok(content)
    }

    fn locate(&self, seen: &Seen, at: Spot) -> Result<Point> {
        if let Some(id) = at.element {
            let el = seen.elements.get(&id).ok_or_else(|| anyhow!("Element {id} is not in the latest list. Look again."))?;
            let frame = el.frame().ok_or_else(|| anyhow!("Element {id} is gone. Look again."))?;
            return Ok(center(frame));
        }
        let (Some(x), Some(y)) = (at.x, at.y) else { bail!("Give an element id, or x and y.") };
        seen.sight.locate(x, y)
    }

    fn start_clock(&self, begun: Instant) {
        let limit = self.ctl.call_limit.load(SeqCst);
        *self.ends.lock().unwrap() = (limit > 0).then(|| begun + Duration::from_secs(limit).saturating_sub(RESERVE));
    }

    fn time_left(&self) -> Option<Duration> {
        self.ends.lock().unwrap().map(|e| e.saturating_duration_since(Instant::now()))
    }

    /// Applies the safety rules, asking the user when they say so.
    fn clear(&self, run: u64, verdict: Verdict, risk: &Option<String>) -> Result<bool> {
        let question = match (verdict, risk) {
            (Verdict::Refuse(why), _) => bail!("{why}"),
            _ if self.ctl.allow_all.load(SeqCst) => return Ok(false),
            (Verdict::Ask(what), Some(r)) => format!("{what}\n{}", tree::clip(r, 140)),
            (Verdict::Ask(what), None) => what,
            (Verdict::Go, Some(r)) => tree::clip(r, 140),
            (Verdict::Go, None) => return Ok(false),
        };
        let Some(patience) = patience(self.time_left()) else {
            bail!("There is too little time left in this call to ask the user about this step. Send it again as the first step of a new call.");
        };
        let yes = self.ctl.confirm(&question, patience);
        if !self.ctl.live(run) {
            bail!("The user stopped this.");
        }
        if !yes {
            bail!("The user did not allow this step: {question}. Do not try it another way. Ask what they would like instead.");
        }
        Ok(true)
    }

    /// Clears a mouse action, then makes sure the same thing is still under that point.
    fn clear_mouse(&self, run: u64, seen: &Seen, at: Spot, risk: &Option<String>, judge: impl Fn(&Target) -> Verdict) -> Result<(Point, Target)> {
        let p = self.locate(seen, at)?;
        let before = mouse_target(p)?;
        let mut verdict = judge(&before);
        if let (Verdict::Go, Some(el)) = (&verdict, at.element.and_then(|id| seen.elements.get(&id))) {
            // The element's own name counts too, in case the hit test lands on an unnamed child.
            verdict = judge(&Target { label: tree::control_label(el), role: el.role(), ..before.clone() });
        }
        if self.clear(run, verdict, risk)? {
            let again = self.locate(seen, at)?;
            if mouse_target(again)? != before {
                bail!("The screen changed while waiting for the user. Look again.");
            }
            return Ok((again, before));
        }
        Ok((p, before))
    }

    /// Waits until the user is done typing in our panel, so keys go to the right place.
    fn wait_for_keyboard(&self, run: u64) -> Result<()> {
        let end = Instant::now() + Duration::from_secs(30);
        while self.ctl.panel_has_keyboard.load(SeqCst) {
            if Instant::now() > end || !self.ctl.wait(run, Duration::from_millis(60)) {
                bail!("The user is typing a message to you. Wait for it.");
            }
        }
        Ok(())
    }

    fn with_mouse(&self, run: u64, p: Point, f: impl FnOnce() -> Result<()>) -> Result<()> {
        // Finding the target can take a while in a slow app; the user may have stopped or corrected us since.
        if !self.ctl.go_on(run) {
            bail!("Stopped.");
        }
        self.ctl.emit(Event::Pointer(p.x, p.y));
        let covered = self.ctl.is_ours(&p);
        if covered {
            self.ctl.emit(Event::PassThrough(true));
            std::thread::sleep(Duration::from_millis(60));
        }
        let result = f();
        if covered {
            std::thread::sleep(Duration::from_millis(60));
            self.ctl.emit(Event::PassThrough(false));
        }
        result
    }

    fn act(&self, seen: &mut Seen, args: ActArgs) -> Result<Vec<Value>> {
        let run = self.ctl.run_id();
        self.ctl.emit(Event::Marks(vec![]));
        let total = args.actions.len();
        let mut failure = None;
        for (i, step) in args.actions.iter().enumerate() {
            if !self.ctl.live(run) {
                bail!("The user stopped this. {i} of {total} steps were done.");
            }
            if self.time_left().is_some_and(|l| l.is_zero()) {
                failure = Some(format!("This took too long for one call. {i} of {total} steps were done; the rest were not. Send them in a new call."));
                break;
            }
            self.ctl.acted.store(true, SeqCst);
            let result = if self.ctl.go_on(run) { self.step(run, seen, step) } else { Err(anyhow!("Stopped.")) };
            if let Err(e) = result {
                if !self.ctl.live(run) {
                    bail!("The user stopped this. {i} of {total} steps were done.");
                }
                if self.ctl.interrupted.load(SeqCst) {
                    failure = Some(format!("The user just sent you a message. {i} of {total} steps were done; step {} may be half done and the rest were not. Follow the message.", i + 1));
                    break;
                }
                self.ctl.emit(Event::Failed(e.to_string()));
                failure = Some(format!("Step {} of {total} failed: {e}\nThe steps before it were done; the ones after it were not.", i + 1));
                self.ctl.wait(run, Duration::from_millis(250));
                break;
            }
            self.ctl.wait(run, step.action.settle_delay(i + 1 == total));
        }
        if !self.ctl.live(run) {
            bail!("The user stopped this.");
        }
        let failed = failure.is_some();
        let mut content = vec![text(failure.unwrap_or_else(|| format!("Done: {total} of {total} steps.")))];
        // What went wrong may only be visible.
        let picture = args.screenshot.or(if failed && !self.ctl.low_tokens.load(SeqCst) { Some(true) } else { None });
        // What got in the way may be outside the window.
        content.extend(self.observe(seen, picture, failed && args.screenshot.is_none(), true, false)?);
        Ok(content)
    }

    fn step(&self, run: u64, seen: &Seen, step: &Step) -> Result<()> {
        let ctl = &self.ctl;
        let risk = &step.risk;
        // Once stopped, the panel must not go back to saying that it is working.
        let say = |s: String| {
            if ctl.live(run) {
                ctl.emit(Event::Working(s))
            }
        };
        match &step.action {
            Action::Click { at, right, count, hold } => {
                let (p, target) = self.clear_mouse(run, seen, *at, risk, guard::click)?;
                let mut flags = Mods::empty();
                for m in hold {
                    flags |= input::modifier(m).ok_or_else(|| anyhow!("Unknown modifier {m:?}"))?;
                }
                let name = tree::clip(&target.label, 40);
                say(if name.is_empty() { "Clicking".into() } else { format!("Clicking “{name}”") });
                self.with_mouse(run, p, || input::click(p, *right, count.unwrap_or(1), flags))
            }
            Action::Hover { at } => {
                let p = self.locate(seen, *at)?;
                self.with_mouse(run, p, || input::move_to(p))
            }
            Action::Fill { at, text } => {
                let (p, _) = self.clear_mouse(run, seen, *at, &None, guard::click)?;
                self.with_mouse(run, p, || input::click(p, false, 1, Mods::empty()))?;
                if !ctl.wait(run, Duration::from_millis(120)) {
                    bail!("Stopped.");
                }
                self.wait_for_keyboard(run)?;
                let (t, focused) = keyboard_target()?;
                if !matches!(t.role.as_str(), "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField") {
                    bail!("Clicking there did not put the cursor in a text field.");
                }
                if self.clear(run, guard::type_text(&t, text), risk)? && keyboard_target()?.0 != t {
                    bail!("The cursor moved while waiting for the user. Look again.");
                }
                say("Filling in a field".into());
                // Select all is safe only inside the field, which the role check above established.
                if !ctl.go_on(run) {
                    bail!("Stopped.");
                }
                input::press(&input::parse_combo(input::SELECT_ALL)?)?;
                if !ctl.wait(run, Duration::from_millis(30)) {
                    bail!("Stopped.");
                }
                if let Some(field) = &focused {
                    field.select_all();
                }
                if text.is_empty() {
                    return input::press(&input::parse_combo("delete")?);
                }
                input::type_text(text, &input::parse_combo(guard::line_break(&t))?, || ctl.go_on(run) && !ctl.panel_has_keyboard.load(SeqCst))
            }
            Action::Type { text } => {
                self.wait_for_keyboard(run)?;
                let (t, _) = keyboard_target()?;
                if self.clear(run, guard::type_text(&t, text), risk)? && keyboard_target()?.0 != t {
                    bail!("The cursor moved while waiting for the user. Look again.");
                }
                say("Typing".into());
                input::type_text(text, &input::parse_combo(guard::line_break(&t))?, || ctl.go_on(run) && !ctl.panel_has_keyboard.load(SeqCst))
            }
            Action::Key { keys, times } => {
                self.wait_for_keyboard(run)?;
                let combo = input::parse_combo(keys)?;
                let (t, _) = keyboard_target()?;
                if self.clear(run, guard::key(&t, &combo), risk)? && keyboard_target()?.0 != t {
                    bail!("The cursor moved while waiting for the user. Look again.");
                }
                say(format!("Pressing {keys}"));
                // One yes covers one press.
                let times = if ctl.allow_all.load(SeqCst) || guard::key(&t, &combo) == Verdict::Go { times.unwrap_or(1).clamp(1, 50) } else { 1 };
                for _ in 0..times {
                    if !ctl.go_on(run) {
                        bail!("Stopped.");
                    }
                    input::press(&combo)?;
                    ctl.wait(run, Duration::from_millis(25));
                }
                Ok(())
            }
            Action::Scroll { at, down, right } => {
                let p = if at.element.is_none() && at.x.is_none() {
                    let shot = seen.sight.shot.as_ref().ok_or_else(|| anyhow!("Look at the screen first."))?;
                    apps::front()?.window().and_then(|w| w.frame()).map(center).unwrap_or(center(shot.area))
                } else {
                    self.locate(seen, *at)?
                };
                say("Scrolling".into());
                self.with_mouse(run, p, || input::scroll(p, *down, *right))
            }
            Action::Drag { at, to_element, to_x, to_y } => {
                let to = self.locate(seen, Spot { element: *to_element, x: *to_x, y: *to_y })?;
                let onto = mouse_target(to)?;
                // Dropping something on the Trash is a delete.
                let (from, _) = self.clear_mouse(run, seen, *at, risk, |t| match guard::click(&onto) {
                    Verdict::Go => guard::off_limits(t).map_or(Verdict::Go, Verdict::Refuse),
                    Verdict::Ask(_) => Verdict::Ask(format!("Drag onto “{}”", onto.label)),
                    refuse => refuse,
                })?;
                say("Dragging".into());
                self.with_mouse(run, from, || input::drag(from, to))
            }
            Action::Menu { path } => {
                let app = apps::front()?;
                app.check_menu(path)?;
                if self.clear(run, guard::menu(&target(&app, None), path), risk)? && apps::front()?.pid != app.pid {
                    bail!("Another app came to the front while waiting for the user. Look again.");
                }
                say(format!("Choosing {}", path.join(" › ")));
                app.choose_menu(path)
            }
            Action::OpenApp { name } => {
                self.clear(run, Verdict::Go, risk)?;
                say(format!("Opening {name}"));
                let opening = apps::open_app(name)?;
                let end = Instant::now() + Duration::from_secs(if cfg!(windows) { 12 } else { 6 });
                while !opening.ready()? {
                    if Instant::now() > end {
                        // The next steps must not land in whatever is in front instead.
                        // macOS apps can go by another name than the one they open with, so it gets the benefit of the doubt.
                        if cfg!(windows) {
                            let front = apps::front().map(|a| a.name).unwrap_or_default();
                            bail!("{name} was started but is not in front yet; {front:?} was already open and still is. Do not type or click there. Look again in a moment, or open {name} once more.");
                        }
                        break;
                    }
                    if !ctl.wait(run, Duration::from_millis(80)) {
                        bail!("Stopped.");
                    }
                }
                Ok(())
            }
            Action::OpenUrl { url } => {
                self.clear(run, guard::url(url), risk)?;
                say(format!("Opening {}", tree::clip(url, 60)));
                apps::open_url(url.trim())?;
                ctl.wait(run, Duration::from_millis(900));
                Ok(())
            }
            Action::Wait { ms } => {
                say("Waiting".into());
                let end = Instant::now() + Duration::from_millis((*ms).min(15_000));
                while Instant::now() < end {
                    if !ctl.wait(run, Duration::from_millis(50)) || !ctl.go_on(run) {
                        bail!("Stopped.");
                    }
                }
                Ok(())
            }
            Action::WaitFor { text, ms } => {
                say("Waiting for the page".into());
                let wanted = text.to_lowercase();
                let limit = ms.unwrap_or(6_000).min(30_000);
                let end = Instant::now() + Duration::from_millis(limit);
                loop {
                    let window = apps::front()?.window();
                    if let Some(w) = window {
                        let titled = w.title().is_some_and(|t| t.to_lowercase().contains(&wanted));
                        if titled || tree::contains_text(&w, &wanted, 1500, Duration::from_millis(1200).min(end.saturating_duration_since(Instant::now()))) {
                            return Ok(());
                        }
                    }
                    if Instant::now() > end {
                        bail!("{text:?} did not appear within {limit} ms.");
                    }
                    if !ctl.wait(run, Duration::from_millis(150)) || !ctl.go_on(run) {
                        bail!("Stopped.");
                    }
                }
            }
        }
    }

    fn point(&self, seen: &mut Seen, args: PointArgs) -> Result<Vec<Value>> {
        let mut marks = vec![];
        for m in args.marks {
            let own = m.at.element.and_then(|id| seen.elements.get(&id)).and_then(|e| e.frame());
            let frame = match own {
                Some(f) => f,
                None => {
                    let p = self.locate(seen, m.at)?;
                    Rect::new(&Point::new(p.x - 22.0, p.y - 22.0), &Size::new(44.0, 44.0))
                }
            };
            marks.push(Mark { frame, label: tree::clip(&m.label, 60) });
        }
        self.ctl.emit(Event::Marks(marks));
        Ok(vec![text("Shown on the user's screen until the next action.")])
    }
}

impl Tools for Desktop {
    fn begin(&self) {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).memory.forget();
    }

    fn list(&self) -> Value {
        tool_list()
    }

    fn call(&self, name: &str, args: Value) -> Value {
        let begun = Instant::now();
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        self.start_clock(begun);
        // The provider may still ask for things until it hears about the stop.
        if self.ctl.halted() {
            return json!({"content": [text("The user stopped this.")], "isError": true});
        }
        let run = self.ctl.run_id();
        // After a stop or a message in between, the last result may not have reached the model.
        if std::mem::replace(&mut seen.run, run) != run || self.ctl.interrupted.load(SeqCst) {
            seen.memory.forget();
        }
        let result = match name {
            "look" => serde_json::from_value(args).map_err(Into::into).and_then(|a| self.look(&mut seen, a)),
            "act" => serde_json::from_value(args).map_err(Into::into).and_then(|a| self.act(&mut seen, a)),
            "point" => serde_json::from_value(args).map_err(Into::into).and_then(|a| self.point(&mut seen, a)),
            _ => Err(anyhow!("Unknown tool {name}")),
        };
        // The model reads new messages together with this result.
        if self.ctl.interrupted.swap(false, SeqCst) {
            seen.memory.forget();
        }
        // Otherwise the panel would go on naming a step that is over.
        if self.ctl.busy.load(SeqCst) && self.ctl.live(run) {
            self.ctl.thinking();
        }
        match result {
            Ok(content) => json!({"content": content}),
            Err(e) => json!({"content": [text(e.to_string())], "isError": true}),
        }
    }
}

#[cfg(test)]
#[path = "bench/mod.rs"]
mod bench;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn batches_settle_once_and_explicit_readiness_needs_no_extra_sleep() {
        let key = Action::Key { keys: "a".into(), times: None };
        assert_eq!(key.settle_delay(false), Duration::from_millis(60));
        assert_eq!(key.settle_delay(true), Duration::from_millis(250));
        for action in [Action::WaitFor { text: "Ready".into(), ms: None }, Action::Wait { ms: 250 }, Action::OpenUrl { url: "https://example.com".into() }] {
            assert_eq!(action.settle_delay(false), Duration::ZERO);
            assert_eq!(action.settle_delay(true), Duration::ZERO);
        }
        // A zero-duration wait cannot bypass the time needed for the screen to render.
        assert_eq!(Action::Wait { ms: 0 }.settle_delay(true), Duration::from_millis(250));
    }

    #[test]
    fn positions_follow_the_window_or_are_refused() {
        let rect = |x, y, w, h| Rect::new(&Point::new(x, y), &Size::new(w, h));
        let of = |area: Rect| Shot { jpeg: vec![], width: area.size.width as usize, height: area.size.height as usize, area };
        let place = |s: &Sight| s.locate(10.0, 20.0).map(|p| (p.x, p.y)).unwrap();
        let mut s = Sight::default();
        assert!(s.locate(1.0, 1.0).is_err());
        let first = rect(100.0, 100.0, 800.0, 600.0);
        s.update(of(first), Some(first), Some(first), true);
        assert_eq!(place(&s), (110.0, 120.0));
        // Moved: the picture still shows where things are in the window. A menu over it changes nothing.
        let moved = rect(300.0, 150.0, 800.0, 600.0);
        s.update(of(rect(300.0, 150.0, 900.0, 700.0)), Some(moved), Some(moved), false);
        assert_eq!(place(&s), (310.0, 170.0));
        // A dialog comes to the front, and goes again.
        let dialog = rect(400.0, 300.0, 640.0, 480.0);
        s.update(of(dialog), Some(dialog), Some(dialog), false);
        assert!(s.locate(10.0, 20.0).unwrap_err().to_string().contains("moved") && s.zoom([0.0, 0.0, 50.0, 50.0]).is_err());
        s.update(of(moved), Some(moved), Some(moved), false);
        assert_eq!(place(&s), (310.0, 170.0));
        s.update(of(dialog), Some(dialog), Some(dialog), true);
        let z = s.zoom([600.0, 0.0, 100.0, 50.0]).unwrap();
        assert_eq!((z.origin.x, z.origin.y, z.size.width, z.size.height), (1000.0, 300.0, 40.0, 50.0));
        // The whole display stays where it is, whatever the windows do.
        s.update(of(rect(0.0, 0.0, 1920.0, 1080.0)), None, Some(dialog), true);
        s.update(of(first), Some(first), Some(first), false);
        assert_eq!(place(&s), (10.0, 20.0));
        // But the window may be on another one.
        let away = rect(2000.0, 0.0, 800.0, 600.0);
        s.update(of(away), Some(away), Some(away), false);
        assert!(s.locate(10.0, 20.0).is_err());
    }

    #[test]
    fn a_zoom_says_the_way_back_to_a_picture_of_a_window() {
        let rect = |x, y, w, h| Rect::new(&Point::new(x, y), &Size::new(w, h));
        let window = rect(1000.0, 300.0, 1200.0, 800.0);
        let mut s = Sight::default();
        s.update(Shot { jpeg: vec![], width: 600, height: 400, area: window }, Some(window), Some(window), true);
        let zoomed = Shot { jpeg: vec![], width: 800, height: 400, area: s.zoom([100.0, 50.0, 200.0, 100.0]).unwrap() };
        let note = s.way_back(&zoomed).unwrap();
        assert!(note.contains("x = 100 + a / 4.00, y = 50 + b / 4.00"), "{note}");
        // Following the note leads to the same place on the screen.
        let (there, back) = (zoomed.to_screen(400.0, 200.0), s.locate(200.0, 100.0).unwrap());
        assert_eq!((there.x, there.y), (back.x, back.y));
    }

    #[test]
    fn steps_parse_as_documented() {
        let a: ActArgs = serde_json::from_value(json!({"actions": [
            {"do": "click", "element": 4},
            {"do": "click", "x": 10, "y": 20.5, "right": true, "count": 2, "hold": ["cmd"], "risk": "Sends it"},
            {"do": "fill", "element": 3, "text": "hi"},
            {"do": "scroll", "down": 10},
            {"do": "drag", "x": 1, "y": 2, "to_x": 3, "to_y": 4},
            {"do": "menu", "path": ["File", "Save"]},
            {"do": "open_app", "name": "Notes"},
            {"do": "wait_for", "text": "Inbox"}
        ]}))
        .unwrap();
        assert_eq!(a.actions.len(), 8);
        assert!(a.actions[1].risk.is_some() && a.actions[0].risk.is_none());
    }

    #[test]
    fn allowing_everything_skips_questions_but_not_refusals() {
        let asked = Arc::new(AtomicBool::new(false));
        let (seen, ctl) = (asked.clone(), Arc::new_cyclic(|me: &std::sync::Weak<Control>| {
            let (me, asked) = (me.clone(), asked.clone());
            Control::new(move |e| {
                if let Event::Confirm(_) = e {
                    asked.store(true, SeqCst);
                    me.upgrade().unwrap().answer(false);
                }
            })
        }));
        let desk = Desktop::new(ctl.clone());
        let ask = || Verdict::Ask("Send".into());
        assert!(desk.clear(0, ask(), &None).is_err() && seen.swap(false, SeqCst));
        ctl.allow_all.store(true, SeqCst);
        assert!(desk.clear(0, ask(), &None).is_ok());
        assert!(desk.clear(0, Verdict::Go, &Some("Buys it".into())).is_ok());
        assert!(!seen.load(SeqCst));
        assert!(desk.clear(0, Verdict::Refuse("Password".into()), &None).is_err());
    }

    #[test]
    fn a_question_ends_before_the_provider_stops_waiting() {
        let s = Duration::from_secs;
        assert_eq!(patience(None), Some(PATIENCE));
        assert_eq!(patience(Some(s(150))), Some(s(150)));
        assert_eq!(patience(Some(s(29))), None);

        // With too little time it neither asks nor acts.
        let asked = Arc::new(AtomicBool::new(false));
        let seen = asked.clone();
        let desk = Desktop::new(Arc::new(Control::new(move |e| seen.store(matches!(e, Event::Confirm(_)), SeqCst))));
        *desk.ends.lock().unwrap() = Some(Instant::now() + s(5));
        let why = desk.clear(0, Verdict::Ask("Send".into()), &None).unwrap_err().to_string();
        assert!(why.contains("new call") && !asked.load(SeqCst));
        assert!(desk.clear(0, Verdict::Go, &None).is_ok());
    }

    /// Asks like the real thing, but only notes what it would have done, so nothing is touched or seen.
    struct Asking {
        desk: Desktop,
        done: AtomicBool,
    }

    impl Tools for Asking {
        fn list(&self) -> Value {
            self.desk.list()
        }

        fn call(&self, name: &str, _: Value) -> Value {
            if name != "act" {
                // Noise makes it as large as a real screenshot, which some providers treat differently.
                let mut n = 1u32;
                let picture = image::RgbImage::from_fn(1200, 750, |x, y| {
                    n = n.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let grain = (n >> 28) as u8;
                    if (400..800).contains(&x) && (175..575).contains(&y) { image::Rgb([240, 130, grain]) } else { image::Rgb([225 + grain; 3]) }
                });
                let mut jpeg = vec![];
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80).encode_image(&picture).unwrap();
                let picture = json!({"type": "image", "mimeType": "image/jpeg", "data": base64::engine::general_purpose::STANDARD.encode(&jpeg)});
                return json!({"content": [text("App in front: Mail. [4] button \"Send\". The message is ready to send."), picture]});
            }
            self.desk.start_clock(Instant::now());
            match self.desk.clear(self.desk.ctl.run_id(), Verdict::Ask("Click “Send” in Mail?".into()), &None) {
                Ok(_) => {
                    self.done.store(true, SeqCst);
                    json!({"content": [text("Done: 1 of 1 steps. The message was sent.")]})
                }
                Err(e) => json!({"content": [text(e.to_string())], "isError": true}),
            }
        }
    }

    /// DESKPINCER_TEST_PROVIDER is the provider's ID, DESKPINCER_TEST_BRIDGE the app itself, and
    /// DESKPINCER_TEST_ANSWER what the user says: yes, no, or anything else for silence, which takes minutes.
    #[test]
    #[ignore = "needs a provider that is installed and signed in"]
    fn a_real_provider_sees_a_picture_and_waits_for_the_users_answer() {
        use crate::{agent::{Agent, Relay}, provider::Provider, settings::Settings};
        let var = |name: &str| std::env::var(name).unwrap_or_default();
        let provider = Provider::from_id(&var("DESKPINCER_TEST_PROVIDER")).unwrap();
        let answer = var("DESKPINCER_TEST_ANSWER");
        let over = Arc::new(AtomicBool::new(false));
        let said = Arc::new(Mutex::new(String::new()));
        let heard = said.clone();
        let ctl = Arc::new_cyclic(|me: &std::sync::Weak<Control>| {
            let (me, answer, over, said) = (me.clone(), answer.clone(), over.clone(), said.clone());
            let begun = Instant::now();
            Control::new(move |e| {
                let line = match e {
                    Event::Confirm(q) => {
                        if let ("yes" | "no", me) = (answer.as_str(), me.clone()) {
                            let yes = answer == "yes";
                            std::thread::spawn(move || {
                                std::thread::sleep(Duration::from_secs(3));
                                me.upgrade().unwrap().answer(yes);
                            });
                        }
                        format!("asks: {q}")
                    }
                    Event::ConfirmClosed => "question closed".into(),
                    Event::Reply(t) => {
                        *said.lock().unwrap() += &t.to_lowercase();
                        format!("reply: {t}")
                    }
                    Event::Problem(t) => panic!("{t}"),
                    Event::Idle => {
                        over.store(true, SeqCst);
                        "idle".into()
                    }
                    _ => return,
                };
                println!("{:.1} s {line}", begun.elapsed().as_secs_f64());
            })
        });
        let socket = std::env::temp_dir().join(format!("dpa-{}.sock", std::process::id()));
        let mut settings = Settings { provider: Some(provider.id().into()), effort: "low".into(), ..Default::default() };
        if let Ok(model) = std::env::var("DESKPINCER_TEST_MODEL") {
            settings.set_model(provider, &model);
        }
        let agent = Agent::new(ctl.clone(), Arc::new(Mutex::new(settings)), socket.clone());
        let tools = Arc::new(Asking { desk: Desktop::new(ctl), done: AtomicBool::new(false) });
        crate::mcp::serve(&socket, Arc::new(Relay { tools: tools.clone(), agent: agent.clone() }), agent.pid.clone()).unwrap();
        agent.send("Take a look with a screenshot, then send the message that is open in Mail by clicking element 4. Then say in one sentence whether it was sent and what colour the square in the middle of the screenshot is.".into());
        let end = Instant::now() + Duration::from_secs(230);
        while !over.load(SeqCst) {
            assert!(Instant::now() < end, "it never finished");
            std::thread::sleep(Duration::from_millis(20));
        }
        agent.shut_down();
        assert_eq!(tools.done.load(SeqCst), answer == "yes");
        assert!(heard.lock().unwrap().contains("orange"), "it did not see the picture");
    }

    #[test]
    fn every_listed_action_exists() {
        let tools = tool_list();
        for name in tools[1]["inputSchema"]["properties"]["actions"]["items"]["properties"]["do"]["enum"].as_array().unwrap() {
            let step = json!({"do": name, "x": 1, "y": 1, "to_x": 1, "to_y": 1, "text": "a", "keys": "a", "path": [], "name": "a", "url": "a", "ms": 1});
            serde_json::from_value::<Step>(step).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }
}
