//! Shows where an answer comes from: the document, with the words that the AI relied on marked in it.

use super::read::{self, PAGE};
use serde_json::{json, Value};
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
        let file = self.file();
        if self.page > 0 { format!("{file}, {}", super::chunk::pages(self.page, self.last)) } else { file }
    }

    /// A citation that says where it leads. Models sometimes make a link of their own words instead.
    pub fn named(&self, text: &str, citation: &str) -> String {
        if text.to_lowercase().contains(&self.file().to_lowercase()) {
            return citation.into();
        }
        format!("{text} [{}]{}", self.label(), &citation[text.len() + 2..])
    }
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
    Marked { parts, cut: (start > 0, end < text.len()), passage: whole.is_some(), cited: !cited.is_empty() }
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
    let mut note = None;
    let mut out = json!({});
    if let Some(p) = picture {
        page = p["page"].as_u64().unwrap_or(0) as u32;
        last = page;
        cited |= p["cited"] == true;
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
        out["text"] = marked.parts.iter().map(|(t, m)| json!([t, m])).collect();
        out["cut"] = json!([marked.cut.0, marked.cut.1]);
    }
    if !cited {
        note = note.or(Some("The words that the AI cited are not there exactly like that, so the whole passage is marked. Check that it says what the answer says."));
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
    fn a_citation_names_its_document() {
        let s = Source { name: "a/my_lease.pdf".into(), page: 2, last: 3, ..source("x", 1) };
        assert_eq!(s.label(), "my lease.pdf, pages 2–3");
        assert_eq!(s.named("two months", "[two months](source:1 \"q\")"), "two months [my lease.pdf, pages 2–3](source:1 \"q\")");
        assert_eq!(s.named("My lease.pdf", "[My lease.pdf](source:1)"), "[My lease.pdf](source:1)");
    }

    #[test]
    fn a_document_that_changed_says_so() {
        let file = std::env::temp_dir().join(format!("deskpincer-source-{}.txt", std::process::id()));
        let s = Source { path: file.clone(), ..source("The deposit is two months. Pets are fine.", 1) };
        let note = |quote: &str| view(&s, quote)["note"].as_str().unwrap_or_default().to_string();
        std::fs::write(&file, "Intro.\nThe deposit is two months. Pets are fine.").unwrap();
        assert_eq!(note("two months"), "");
        assert!(note("nine weeks").contains("not there exactly"));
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
