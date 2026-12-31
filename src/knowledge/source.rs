//! Shows where an answer comes from: the document, with the words that the AI relied on marked in it.

use super::read::{self, PAGE};
use crate::markdown;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::path::{Path, PathBuf};

/// Characters shown before and after the passage. The rest is in the document itself.
const AROUND: usize = 20_000;

/// A passage that the AI was given, as it was then.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub base: String,
    pub folder: String,
    pub path: PathBuf,
    pub name: String,
    pub page: u32,
    pub last: u32,
    pub line: u32,
    pub text: String,
}

impl Source {
    fn file(&self) -> String {
        self.name.rsplit('/').next().unwrap_or_default().replace(['[', ']', '\\', '`', '*', '_', '<'], " ")
    }

    /// What a citation of it is called.
    pub fn label(&self) -> String {
        [self.file(), self.place()].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(", ")
    }

    /// Its place within the document. Empty if it has no pages.
    fn place(&self) -> String {
        if self.page > 0 { super::chunk::pages(self.page, self.last) } else { String::new() }
    }

    /// Whether the text of a link only names the source, such as “p. 3” or “lease.pdf, page 2”.
    fn is_named_by(&self, text: &str) -> bool {
        let words = |t: &str| t.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect::<Vec<_>>();
        let file = words(&self.file());
        let known = |w: &String| w.chars().all(|c| c.is_ascii_digit()) || ["p", "pp", "page", "pages", "source"].contains(&w.as_str()) || file.contains(w);
        words(text).iter().all(known)
    }
}

/// Stand for a citation that was taken out of the text.
const FROM: char = '\u{1}';
const TO: char = '\u{2}';
/// Words that would be left hanging without what follows them.
const LEADS: [&str; 16] = ["to", "in", "see", "per", "from", "by", "of", "and", "on", "siehe", "laut", "nach", "von", "aus", "selon", "según"];
const HEADINGS: [&str; 8] = ["sources", "source", "citations", "references", "quellen", "quelle", "fuentes", "fonti"];

/// Moves the citations of a reply to its end, in one list by document. Those that lead nowhere go.
pub fn gather(reply: &str, find: impl Fn(usize) -> Option<Source>) -> String {
    let cited: RefCell<Vec<(usize, Source, Vec<String>)>> = RefCell::default();
    let text = markdown::each_source(reply, |text, number, citation| {
        let Some(source) = find(number) else {
            // The name of something that is not there says nothing either.
            return if text.chars().any(|c| c.is_ascii_digit()) && !text.contains(' ') { String::new() } else { text.into() };
        };
        let quote = citation[text.len() + 2..].split_once(" \"").map_or("", |(_, q)| q.trim_end_matches("\")")).split_whitespace().collect::<Vec<_>>().join(" ");
        let names = source.is_named_by(text);
        let mut all = cited.borrow_mut();
        let at = all.iter().position(|c| c.0 == number).unwrap_or_else(|| {
            all.push((number, source, vec![]));
            all.len() - 1
        });
        if !quote.is_empty() && !all[at].2.contains(&quote) {
            all[at].2.push(quote);
        }
        // Some models make a link of their own words, which belong to the text.
        if names { format!("{FROM}{text}{TO}") } else { text.into() }
    });
    let cited = cited.into_inner();
    let files: Vec<String> = cited.iter().map(|c| c.1.file().to_lowercase()).collect();
    let mut lines: Vec<String> = vec![];
    // Whether the last thing in the text so far was a list of citations.
    let mut listed = false;
    for line in text.lines() {
        if !line.contains(FROM) {
            listed &= line.trim().is_empty();
            lines.push(line.into());
            continue;
        }
        let mut rest = without(line, false).to_lowercase();
        files.iter().for_each(|f| rest = rest.replace(f, ""));
        if rest.split(|c: char| !c.is_alphanumeric()).all(|w| w.is_empty() || HEADINGS.contains(&w)) {
            listed = true;
        } else {
            listed = false;
            lines.push(without(line, true));
        }
    }
    if listed {
        // What the model wrote above its list.
        while let Some(last) = lines.last() {
            let word = last.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
            if !word.is_empty() && !HEADINGS.contains(&word.as_str()) {
                break;
            }
            lines.pop();
        }
    }
    let text = lines.join("\n");
    let text = text.trim_end();
    if cited.is_empty() {
        return text.into();
    }
    text.to_string() + markdown::SOURCES + &list(&cited)
}

/// A line without its citations. With `tidy`, one stays as plain text if the sentence needs it.
fn without(line: &str, tidy: bool) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(at) = rest.find(FROM) {
        let end = rest[at..].find(TO).map_or(rest.len(), |n| at + n);
        let name = &rest[at + 1..end];
        out += &rest[..at];
        rest = rest.get(end + 1..).unwrap_or("");
        let before = out.trim_end();
        let hangs = before.rsplit(char::is_whitespace).next().is_some_and(|w| LEADS.contains(&w.to_lowercase().as_str()));
        if tidy && hangs {
            out += name;
            continue;
        }
        // Several in a row, and the brackets around them, go together.
        let opens = before.ends_with(['(', '[']);
        let mut after = rest.trim_start_matches([' ', ',', ';']);
        if after.starts_with(FROM) {
            rest = after;
            continue;
        }
        after = rest.trim_start();
        out.truncate(before.len());
        if opens && after.starts_with([')', ']']) {
            out.pop();
            out.truncate(out.trim_end().len());
            rest = &after[1..];
        } else if opens {
            rest = after;
        }
        if out.is_empty() {
            rest = rest.trim_start();
        }
    }
    out + rest
}

fn list(cited: &[(usize, Source, Vec<String>)]) -> String {
    let mut paths: Vec<&PathBuf> = vec![];
    cited.iter().for_each(|c| if !paths.contains(&&c.1.path) { paths.push(&c.1.path) });
    let mut out = vec![];
    for path in paths {
        let mut some: Vec<_> = cited.iter().filter(|c| c.1.path == *path).collect();
        some.sort_by_key(|c| (c.1.page, c.1.last, c.1.line));
        let file = some[0].1.name.rsplit('/').next().unwrap_or_default();
        let link = |label: &str, c: &(usize, Source, Vec<String>)| {
            let quote = c.2.join(" … ");
            format!("[{}](source:{}{})", markdown::escape(label), c.0, if quote.is_empty() { quote } else { format!(" \"{quote}\"") })
        };
        if some.len() == 1 && some[0].1.page == 0 {
            out.push(format!("- {}", link(file, some[0])));
            continue;
        }
        let mut line = format!("- {}:", markdown::escape(file));
        for (n, c) in some.iter().enumerate() {
            let place = c.1.place();
            let nth = some[..n].iter().filter(|o| o.1.place() == place).count() + 1;
            let label = if place.is_empty() { format!("passage {nth}") } else if nth > 1 { format!("{place} ({nth})") } else { place };
            line += &format!("{} {}", if n > 0 { "," } else { "" }, link(&label, c));
        }
        out.push(line);
    }
    out.join("\n")
}

/// How strongly a piece of text is marked.
const PLAIN: u8 = 0;
const PASSAGE: u8 = 1;
const CITED: u8 = 2;

/// Letters and digits only, in lower case, each with the bytes it came from. Models and PDF readers disagree
/// about spaces, line breaks, quotation marks and ligatures, but not about these.
pub fn flat(text: &str) -> Vec<(char, usize, usize)> {
    let mut out = Vec::with_capacity(text.len());
    for (at, c) in text.char_indices().filter(|(_, c)| c.is_alphanumeric()) {
        let end = at + c.len_utf8();
        let joined = match c {
            'ﬀ' => "ff",
            'ﬁ' => "fi",
            'ﬂ' => "fl",
            'ﬃ' => "ffi",
            'ﬄ' => "ffl",
            _ => "",
        };
        out.extend(joined.chars().map(|c| (c, at, end)));
        if joined.is_empty() {
            out.extend(c.to_lowercase().map(|c| (c, at, end)));
        }
    }
    out
}

/// Where `wanted` is, as ranges of bytes. Whole words come before parts of words, and a short part of a word
/// or number does not count: 4321 is not in 143210.
pub fn places(all: &[(char, usize, usize)], wanted: &str) -> Vec<(usize, usize)> {
    let wanted: Vec<char> = flat(wanted).into_iter().map(|c| c.0).collect();
    let Some(first) = wanted.first() else { return vec![] };
    let mut found: Vec<_> = (0..(all.len() + 1).saturating_sub(wanted.len()))
        .filter(|n| all[*n].0 == *first && all[*n..].iter().zip(&wanted).all(|(a, b)| a.0 == *b))
        .map(|n| {
            let last = n + wanted.len() - 1;
            // Neighbours in the text without anything between them are one word.
            let inside = n > 0 && all[n - 1].2 == all[n].1 || all.get(last + 1).is_some_and(|c| c.1 == all[last].2);
            (inside, (all[n].1, all[last].2))
        })
        // Some scripts have no spaces between words.
        .filter(|(inside, _)| !inside || wanted.len() >= 12 || wanted.iter().any(|c| !c.is_ascii()))
        .collect();
    found.sort_by_key(|f| f.0);
    found.into_iter().map(|f| f.1).collect()
}

/// The words of a citation. Models leave something out with dots.
pub fn pieces(quote: &str) -> Vec<&str> {
    let all: Vec<&str> = quote.split("...").flat_map(|p| p.split('…')).map(str::trim).filter(|p| p.chars().any(char::is_alphanumeric)).collect();
    // A piece such as “the” would be marked anywhere.
    let long: Vec<&str> = all.iter().copied().filter(|p| flat(p).len() >= 6).collect();
    if long.is_empty() { all } else { long }
}

/// The place that is nearest to this line. Lines count as in `chunk::units`.
fn nearest(text: &str, places: Vec<(usize, usize)>, line: u32) -> Option<(usize, usize)> {
    let mut places = places;
    places.sort();
    let (mut at, mut before, mut now) = (0, '\n', 1u32);
    places.into_iter().min_by_key(|(from, _)| {
        for c in text[at..*from].chars() {
            now += (c == '\n' || c == PAGE && before != '\n') as u32;
            before = c;
        }
        at = *from;
        now.abs_diff(line)
    })
}

struct Marked {
    /// Text and how strongly it is marked.
    parts: Vec<(String, u8)>,
    /// Whether something was left out before and after.
    cut: (bool, bool),
    /// Whether the passage is still there, and the cited words in it.
    passage: bool,
    cited: bool,
    /// Whether every part of the quote was found.
    whole: bool,
}

/// Marks the passage and, in it, the words of the quote.
fn mark(text: &str, source: &Source, quote: &str) -> Marked {
    let all = flat(text);
    let whole = nearest(text, places(&all, &source.text), source.line);
    let within = |(from, to): (usize, usize)| {
        let some: Vec<_> = all.iter().copied().filter(|c| c.1 >= from && c.2 <= to).collect();
        pieces(quote).into_iter().filter_map(|p| places(&some, p).first().copied()).collect::<Vec<_>>()
    };
    let mut cited = within(whole.unwrap_or((0, text.len())));
    cited.sort();
    let (from, to) = whole.or_else(|| Some((cited.first()?.0, cited.last()?.1))).unwrap_or((0, 0));
    let start = text[..from].char_indices().rev().nth(AROUND).map_or(0, |(i, _)| i);
    let end = text[to..].char_indices().nth(AROUND).map_or(text.len(), |(i, _)| to + i);
    // Without the words, the passage itself is what there is to see.
    let base = if whole.is_none() { PLAIN } else if cited.is_empty() { CITED } else { PASSAGE };
    let mut marks: Vec<(usize, u8)> = vec![(start, PLAIN), (from, base)];
    let mut at = from;
    for (a, b) in &cited {
        if *a >= at {
            marks.extend([(*a, CITED), (*b, base)]);
            at = *b;
        }
    }
    marks.push((to, PLAIN));
    marks.push((end, PLAIN));
    let parts = marks.windows(2).map(|w| (text[w[0].0..w[1].0].replace(PAGE, "\n\n"), w[0].1)).filter(|p| !p.0.is_empty()).collect();
    Marked { parts, cut: (start > 0, end < text.len()), passage: whole.is_some(), cited: !cited.is_empty(), whole: cited.len() == pieces(quote).len() }
}

/// Whether the system may open it. Opening a script could run it, so of those only the folder is shown.
pub fn opens(path: &Path) -> bool {
    matches!(read::extension(path).as_str(), "pdf" | "docx" | "pptx" | "odt" | "odp" | "txt" | "md" | "markdown" | "csv" | "tsv" | "log" | "rst")
}

/// A page of a PDF as a picture with marks. Only macOS can say where the words are.
#[cfg(target_os = "macos")]
fn picture(source: &Source, quote: &str) -> Option<Value> {
    if read::extension(&source.path) != "pdf" {
        return None;
    }
    let bytes = std::fs::read(&source.path).ok()?;
    let ask = json!({"page": source.page, "last": source.last, "passage": source.text, "quote": quote});
    if cfg!(test) {
        return crate::platform::pdf::page(&bytes, &ask).ok();
    }
    let input = [ask.to_string().as_bytes(), b"\n", &bytes].concat();
    serde_json::from_slice(&read::helper("pdf-page", input).ok()?).ok()
}

#[cfg(not(target_os = "macos"))]
fn picture(_: &Source, _: &str) -> Option<Value> {
    None
}

/// Everything the control panel needs to show it.
pub fn view(source: &Source, quote: &str) -> Value {
    let picture = picture(source, quote);
    let (mut page, mut last) = (source.page, source.last);
    let mut cited = quote.trim().is_empty();
    let mut all = cited;
    let mut note = None;
    let mut out = json!({});
    if let Some(p) = picture {
        page = p["page"].as_u64().unwrap_or(0) as u32;
        last = page;
        cited |= p["cited"] == true;
        all |= p["whole"] == true;
        out["picture"] = p;
    } else {
        let now = read::text(&source.path).ok();
        let marked = now.as_deref().map(|t| mark(t, source, quote)).filter(|m| m.passage || m.cited);
        note = match (&now, &marked) {
            (None, _) => Some("This document is no longer there, or cannot be read right now. This is the passage as I read it."),
            (_, None) => Some("The document has changed since then. This is the passage as I read it."),
            (_, Some(m)) if !m.passage => Some("The document has changed since then, but the cited words are still in it."),
            _ => None,
        };
        let marked = marked.unwrap_or_else(|| mark(&source.text, source, quote));
        cited |= marked.cited;
        all |= marked.whole;
        out["text"] = marked.parts.iter().map(|(t, m)| json!([t, m])).collect();
        out["cut"] = json!([marked.cut.0, marked.cut.1]);
    }
    if !cited {
        note = note.or(Some("The words that the AI cited are not there exactly like that, so the whole passage is marked. Check that it says what the answer says."));
    } else if !all {
        note = note.or(Some("Some of the words that the AI cited are not there exactly like that. Check that the document says what the answer says."));
    }
    let title = source.name.rsplit('/').next().unwrap_or_default();
    let folder = source.name.strip_suffix(title).unwrap_or_default().trim_end_matches('/');
    let place = [source.folder.as_str(), folder].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("/");
    out["title"] = json!(title);
    out["place"] = json!(if page > 0 { format!("{place} · {}", super::chunk::pages(page, last)) } else { place });
    out["note"] = json!(note);
    out["opens"] = json!(opens(&source.path));
    out["there"] = json!(source.path.is_file());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(text: &str, line: u32) -> Source {
        Source { base: "1".into(), folder: "docs".into(), path: "/none.txt".into(), name: "none.txt".into(), page: 0, last: 0, line, text: text.into() }
    }

    fn cited(m: &Marked) -> Vec<&str> {
        m.parts.iter().filter(|p| p.1 == CITED).map(|p| p.0.as_str()).collect()
    }

    #[test]
    fn the_cited_words_are_marked_whatever_the_model_does_to_them() {
        let text = "1. Deposit\nThe deposit is\n4,321 “euros”, due on\u{c}signing. The ofﬁce is closed.\n\n2. Pets\nThe dog may stay.";
        let s = source("1. Deposit\nThe deposit is\n4,321 “euros”, due on signing. The ofﬁce is closed.", 1);
        for (quote, wanted) in [
            ("The deposit is 4,321 \"euros\"", vec!["The deposit is\n4,321 “euros"]),
            ("DEPOSIT IS 4321 … office is closed", vec!["deposit is\n4,321", "ofﬁce is closed"]),
            ("due on signing", vec!["due on\n\nsigning"]),
        ] {
            let m = mark(text, &s, quote);
            assert!(m.passage && m.cited, "{quote}");
            assert_eq!(cited(&m), wanted);
            assert_eq!(m.parts.iter().map(|p| p.0.as_str()).collect::<String>(), text.replace(PAGE, "\n\n"), "nothing is lost");
        }
        // Words from elsewhere do not count, and then the passage is what is marked.
        let m = mark(text, &s, "The dog may stay");
        assert!(m.passage && !m.cited && cited(&m)[0].starts_with("1. Deposit"));
        // Whole words first.
        assert_eq!(places(&flat("a 143210 b 4321 c"), "4321"), [(11, 15)]);
        assert!(!mark("Order 143210.", &source("Order 143210.", 1), "4321").cited);
        assert!(places(&flat("abc"), "").is_empty() && places(&flat("a"), "abc").is_empty());
    }

    #[test]
    fn the_right_one_of_several_is_found_and_long_texts_are_cut() {
        let text = "Total: 5 euros\nother\n".repeat(20_000);
        let m = mark(&text, &source("Total: 5 euros", 20_001), "5 euros");
        assert!(m.cut == (true, true) && cited(&m) == ["5 euros"]);
        let text = "Same line.\nAnother one.\n".repeat(20);
        let m = mark(&text, &source("Same line.", 21), "");
        assert_eq!(m.parts[0].0.lines().count(), 20);
    }

    #[test]
    fn citations_go_to_the_end() {
        let find = |n: usize| match n {
            1 | 2 | 4 => Some(Source { path: "/a/Bald_eagle.pdf".into(), name: "a/Bald_eagle.pdf".into(), page: if n == 1 { 15 } else { 3 }, last: if n == 1 { 15 } else { 4 }, line: n as u32, ..source("x", 1) }),
            3 => Some(Source { name: "visit.txt".into(), ..source("y", 1) }),
            _ => None,
        };
        let show = |t: &str| gather(t, find);
        let eagle = "\n\n---\n\n**Sources**\n\n- Bald\\_eagle\\.pdf: [pages 3–4](source:2 \"70 cm\"), [page 15](source:1 \"20 years … oldest 38\")";
        let visit = "\n\n---\n\n**Sources**\n\n- [visit\\.txt](source:3 \"q\")";
        // As asked for: a line for each, after the text.
        assert_eq!(show("Eagles live 20 years.\n\n[Bald eagle.pdf, page 15](source:1 \"20 years … oldest 38\")\n[Bald eagle.pdf, pages 3–4](source:2 \"70  cm\")"), format!("Eagles live 20 years.{eagle}"));
        // As models like to do it, in the text or with a heading of their own.
        assert_eq!(show("- **Size:** 70 cm [pp. 3–4](source:2 \"70 cm\"), big\n- **Age:** 20 years [p. 15](source:1 \"20 years\"), 38 at most ([p. 15](source:1 \"oldest 38\"))."), format!("- **Size:** 70 cm, big\n- **Age:** 20 years, 38 at most.{eagle}"));
        assert_eq!(show("Yes.\n\n**Sources:**\n- visit.txt: [1](source:3 \"q\")\n"), format!("Yes.{visit}"));
        assert_eq!(show("The key is [under the pot](source:3 \"q\") ([visit.txt](source:3 \"q\"), [visit.txt](source:3))."), format!("The key is under the pot.{visit}"));
        assert_eq!(show("According to [visit.txt](source:3 \"q\"), yes."), format!("According to visit.txt, yes.{visit}"));
        assert_eq!(show("[visit.txt](source:3 \"q\") Yes."), format!("Yes.{visit}"));
        // The same pages twice, and one that does not exist.
        assert!(show("A [p. 3](source:2) b [p. 3](source:4).").ends_with("[pages 3–4](source:2), [pages 3–4 (2)](source:4)".replace("(2)](", "\\(2\\)](").as_str()));
        assert_eq!(show("Gone [their nest](source:9 \"q\")."), "Gone their nest.");
        assert_eq!(show("Nothing here.\n\nSources are scarce:\n"), "Nothing here.\n\nSources are scarce:");
        assert_eq!(markdown::without_sources(&show("Yes [visit.txt](source:3 \"q\").")), "Yes.");
        assert_eq!(markdown::without_sources("Yes.\n\n---\n\n**Sources**\n\n- none"), "Yes.\n\n---\n\n**Sources**\n\n- none");
        assert_eq!(find(1).unwrap().label(), "Bald eagle.pdf, page 15");
    }

    #[test]
    fn a_document_that_changed_says_so() {
        let file = std::env::temp_dir().join(format!("deskpincer-source-{}.txt", std::process::id()));
        let s = Source { path: file.clone(), ..source("The deposit is two months. Pets are fine.", 1) };
        let note = |quote: &str| view(&s, quote)["note"].as_str().unwrap_or_default().to_string();
        std::fs::write(&file, "Intro.\nThe deposit is two months. Pets are fine.").unwrap();
        assert_eq!(note("two months"), "");
        assert!(note("nine weeks").contains("so the whole passage") && note("two months … nine weeks").starts_with("Some of"));
        assert_eq!(note("Pets are fine … two months"), "");
        std::fs::write(&file, "The deposit is two months. No pets.").unwrap();
        assert!(note("two months").contains("still in it"));
        std::fs::write(&file, "Nothing.").unwrap();
        assert!(note("two months").contains("has changed"));
        std::fs::remove_file(&file).unwrap();
        let v = view(&s, "two months");
        assert!(note("two months").contains("no longer there") && v["there"] == false && v["text"].to_string().contains("two months"));
        assert!(opens(Path::new("a.PDF")) && !opens(Path::new("a.sh")) && !opens(Path::new("a.js")) && !opens(Path::new("a.html")));
    }
}
