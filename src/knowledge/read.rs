//! Finds the documents in a folder and gets the text out of them.

use crate::process::{agent_command, Leash};
use anyhow::{anyhow, bail, Result};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, UNIX_EPOCH};

/// Between the pages or slides of a document.
pub const PAGE: char = '\u{c}';
pub const CODE: [&str; 27] = [
    "rs", "py", "js", "mjs", "ts", "jsx", "tsx", "java", "kt", "swift", "c", "h", "cpp", "hpp", "cs", "go", "rb", "php", "sh", "ps1", "sql", "css", "vue", "lua", "r", "scala", "dart",
];
const TEXT: [&str; 17] = ["txt", "md", "markdown", "rst", "org", "tex", "log", "csv", "tsv", "json", "yaml", "yml", "toml", "xml", "ini", "html", "htm"];
const PACKED: [&str; 5] = ["pdf", "docx", "pptx", "odt", "odp"];
/// Folders full of things that nobody wrote.
const SKIPPED: [&str; 5] = ["node_modules", "__pycache__", "venv", "$RECYCLE.BIN", "System Volume Information"];
/// These look like folders, but are one thing to the user.
const BUNDLES: [&str; 6] = ["app", "photoslibrary", "bundle", "framework", "xcodeproj", "lproj"];
/// Whoever keeps such a file does not want it sent to an AI.
const PRIVATE: [&str; 5] = ["password", "passwd", "credential", "secret", "private-key"];
const MOST_FILES: usize = 20_000;
const LARGEST_TEXT: u64 = 4_000_000;
const LARGEST_PACKED: u64 = 100_000_000;
/// Longer than any book.
const MOST_CHARS: usize = 4_000_000;
const PATIENCE: Duration = Duration::from_secs(90);

#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub path: PathBuf,
    /// Below the folder, with `/` on every system.
    pub name: String,
    pub size: u64,
    pub modified: u64,
}

pub fn extension(path: &Path) -> String {
    path.extension().unwrap_or_default().to_string_lossy().to_lowercase()
}

/// Whether this name, or one of the folders it is in, is none of our business.
pub fn is_hidden(name: &str) -> bool {
    name.split(['/', '\\']).any(|p| p.starts_with('.') || p.starts_with("~$") || SKIPPED.contains(&p))
}

/// Whether the content is still in the cloud. Reading it would download it.
fn is_away(meta: &std::fs::Metadata) -> bool {
    #[cfg(target_os = "macos")]
    return std::os::darwin::fs::MetadataExt::st_flags(meta) & 0x4000_0000 != 0;
    #[cfg(windows)]
    return std::os::windows::fs::MetadataExt::file_attributes(meta) & 0x0044_0000 != 0;
}

/// Every document below `root`, and the folders that could not be read.
pub fn find(root: &Path) -> (Vec<Found>, Vec<String>) {
    let (mut found, mut failed, mut open) = (vec![], vec![], vec![(root.to_path_buf(), String::new())]);
    while let Some((folder, above)) = open.pop() {
        let Ok(list) = std::fs::read_dir(&folder) else {
            failed.push(above);
            continue;
        };
        for entry in list.flatten() {
            let (path, leaf) = (entry.path(), entry.file_name().to_string_lossy().into_owned());
            // Links could lead in circles or out of the folder that the user chose.
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_symlink() || is_hidden(&leaf) {
                continue;
            }
            let (ext, name) = (extension(&path), format!("{above}{leaf}"));
            if kind.is_dir() {
                if !BUNDLES.contains(&ext.as_str()) {
                    open.push((path, name + "/"));
                }
                continue;
            }
            let packed = PACKED.contains(&ext.as_str());
            let known = packed || TEXT.contains(&ext.as_str()) || CODE.contains(&ext.as_str());
            let lower = leaf.to_lowercase();
            if !known || PRIVATE.iter().any(|p| lower.contains(p)) || lower.contains(".min.") || lower.contains("-lock.") {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if meta.len() == 0 || meta.len() > if packed { LARGEST_PACKED } else { LARGEST_TEXT } || is_away(&meta) {
                continue;
            }
            let modified = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as u64);
            found.push(Found { path, name, size: meta.len(), modified });
            if found.len() == MOST_FILES {
                return (found, failed);
            }
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    (found, failed)
}

/// The text of a document. Pages are kept apart, and headings start with # where the format tells.
pub fn text(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path)?;
    let text = match extension(path).as_str() {
        "pdf" => pdf(bytes)?,
        "docx" => flatten(&part(&bytes, "word/document.xml")?),
        "odt" | "odp" => flatten(&part(&bytes, "content.xml")?),
        "pptx" => (1..=2000).map_while(|n| part(&bytes, &format!("ppt/slides/slide{n}.xml")).ok()).map(|x| flatten(&x)).collect::<Vec<_>>().join(&PAGE.to_string()),
        "html" | "htm" => untag(&decode(&bytes)?),
        _ => decode(&bytes)?,
    };
    let text: String = text.replace("\r\n", "\n").chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t' | &PAGE)).take(MOST_CHARS).collect();
    if text.trim().is_empty() {
        // Such as a PDF of scanned pages.
        bail!("no text");
    }
    Ok(text)
}

fn decode(bytes: &[u8]) -> Result<String> {
    let wide = |of: fn([u8; 2]) -> u16| String::from_utf16_lossy(&bytes[2..].chunks_exact(2).map(|b| of([b[0], b[1]])).collect::<Vec<_>>());
    Ok(match bytes {
        [0xFF, 0xFE, ..] => wide(u16::from_le_bytes),
        [0xFE, 0xFF, ..] => wide(u16::from_be_bytes),
        _ if bytes.contains(&0) => bail!("not text"),
        _ => String::from_utf8_lossy(bytes).trim_start_matches('\u{feff}').into(),
    })
}

/// A file inside a document that is really a zip archive.
fn part(bytes: &[u8], name: &str) -> Result<String> {
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes))?;
    let mut out = vec![];
    // A small archive can hold an endless file.
    zip.by_name(name)?.take(64_000_000).read_to_end(&mut out)?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn unescape(text: &str, out: &mut String) {
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.char_indices().take(12).find(|(_, c)| *c == ';').map(|(i, _)| i);
        let known = end.and_then(|e| {
            let name = &rest[1..e];
            let number = name.strip_prefix("#x").map(|h| u32::from_str_radix(h, 16)).or_else(|| name.strip_prefix('#').map(str::parse));
            Some((e, match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                _ => char::from_u32(number?.ok()?)?,
            }))
        });
        match known {
            Some((e, c)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
}

/// Goes through markup. `tag` gets each tag's name, whether it closes, and all of it, and returns whether the text that follows counts.
fn walk(markup: &str, mut tag: impl FnMut(&str, bool, &str, &mut String) -> Option<bool>) -> String {
    let (mut out, mut rest, mut on) = (String::new(), markup, false);
    while let Some(at) = rest.find('<') {
        if on {
            unescape(&rest[..at], &mut out);
        }
        rest = &rest[at + 1..];
        let end = if rest.starts_with("!--") { rest.find("-->").map(|e| e + 2) } else { rest.find('>') };
        let Some(end) = end else { return out };
        let whole = &rest[..end];
        rest = &rest[end + 1..];
        let name = whole.trim_start_matches('/').split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or_default();
        // What is in these is not markup, and may well have a < in it.
        if ["script", "style"].iter().any(|n| name.eq_ignore_ascii_case(n)) && !whole.starts_with('/') && !whole.ends_with('/') {
            let end = rest.match_indices("</").find(|(at, _)| rest.get(at + 2..at + 2 + name.len()).is_some_and(|n| n.eq_ignore_ascii_case(name)));
            rest = &rest[end.map_or(rest.len(), |(at, _)| at)..];
        }
        if let Some(now) = tag(name, whole.starts_with('/'), whole, &mut out) {
            on = now && !(whole.ends_with('/'));
        }
    }
    if on {
        unescape(rest, &mut out);
    }
    out
}

/// The text of an Office or OpenDocument file.
fn flatten(xml: &str) -> String {
    walk(xml, |name, closes, whole, out| {
        match (name, closes) {
            ("w:t" | "a:t" | "text:span" | "text:a", false) => return Some(true),
            ("text:p", false) => return Some(true),
            ("text:h", false) => {
                out.push_str("# ");
                return Some(true);
            }
            // What follows a span is still in its paragraph.
            ("text:span" | "text:a", true) => return Some(true),
            ("w:t" | "a:t", true) => return Some(false),
            ("text:p" | "text:h" | "w:p", true) => {
                out.push_str("\n\n");
                return Some(false);
            }
            ("a:p", true) => out.push('\n'),
            ("w:pStyle", _) => {
                let style = whole.split('"').nth(1).unwrap_or_default().to_lowercase();
                if let Some(level) = style.strip_prefix("heading") {
                    out.push_str(&"#".repeat(level.trim().parse::<usize>().unwrap_or(1).clamp(1, 6)));
                    out.push(' ');
                } else if style == "title" {
                    out.push_str("# ");
                }
            }
            ("w:tab" | "text:tab", _) => out.push('\t'),
            ("w:br" | "a:br" | "text:line-break", _) => out.push('\n'),
            ("text:s", _) => out.push(' '),
            _ => {}
        }
        // An empty element inside a paragraph changes nothing.
        None
    })
}

/// The text of a web page.
fn untag(html: &str) -> String {
    let mut hidden = false;
    let text = walk(html, |name, closes, _, out| {
        let name = name.to_ascii_lowercase();
        match name.as_str() {
            "script" | "style" | "head" => hidden = !closes,
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                out.push_str("\n\n");
                if !closes {
                    out.push_str(&"#".repeat(name[1..].parse().unwrap_or(1)));
                    out.push(' ');
                }
            }
            "p" | "div" | "section" | "article" | "table" | "ul" | "ol" | "blockquote" | "pre" => out.push_str("\n\n"),
            "br" | "tr" | "li" => out.push('\n'),
            "td" | "th" => out.push('\t'),
            _ => {}
        }
        Some(!hidden)
    });
    // Layouts nest deeply, which leaves long gaps.
    let mut out = String::new();
    for line in text.lines().map(str::trim) {
        if !line.is_empty() || !out.ends_with("\n\n") {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Reads a PDF in a process of its own, because a damaged one can take the reader down or keep it busy forever.
fn pdf(bytes: Vec<u8>) -> Result<String> {
    if cfg!(test) {
        return pages(&bytes);
    }
    Ok(String::from_utf8_lossy(&helper("pdf-text", bytes)?).into_owned())
}

/// Runs one of our own subcommands and returns what it prints. If it fails, that is nothing.
pub fn helper(what: &str, input: Vec<u8>) -> Result<Vec<u8>> {
    let mut child = agent_command(&std::env::current_exe()?).arg(what).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let leash = Leash::on(&child);
    let (mut to, from) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    std::thread::spawn(move || to.write_all(&input));
    let reader = std::thread::spawn(move || {
        let mut out = vec![];
        let _ = from.take(4 * MOST_CHARS as u64).read_to_end(&mut out);
        out
    });
    let end = Instant::now() + PATIENCE;
    while !reader.is_finished() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    leash.end(&mut child);
    let _ = child.wait();
    reader.join().map_err(|_| anyhow!("the PDF could not be read"))
}

fn pages(bytes: &[u8]) -> Result<String> {
    Ok(pdf_extract::extract_text_from_mem_by_pages(bytes)?.iter().map(|p| tidy(p)).collect::<Vec<_>>().join(&PAGE.to_string()))
}

/// Without the empty space of the layout, which would only fill up passages.
fn tidy(page: &str) -> String {
    let mut out = String::new();
    for line in page.lines().map(str::trim_end) {
        if !line.is_empty() || !out.is_empty() && !out.ends_with("\n\n") {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// The `pdf-text` subcommand. It gets the content and not a path, so that it needs no access to any file.
pub fn pdf_helper() -> Result<()> {
    let mut bytes = vec![];
    std::io::stdin().read_to_end(&mut bytes)?;
    // It prints notes of its own, so ours goes out in one piece at the end.
    let text = pages(&bytes)?;
    Ok(std::io::stdout().write_all(text.as_bytes())?)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn packed(files: &[(&str, &str)]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(vec![]));
        for (name, text) in files {
            zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn office_files_become_text() {
        let dir = std::env::temp_dir().join(format!("deskpincer-read-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let read = |name: &str, bytes: Vec<u8>| {
            std::fs::write(dir.join(name), bytes).unwrap();
            text(&dir.join(name)).map(|t| t.trim().to_string())
        };
        let docx = r#"<w:document><w:p><w:pPr><w:pStyle w:val="Heading2"/></w:pPr><w:r><w:t>Terms</w:t></w:r></w:p><w:p><w:r><w:instrText>HIDDEN</w:instrText><w:t xml:space="preserve">Rent &amp; </w:t></w:r><w:r><w:t>deposit&#8364;</w:t></w:r></w:p></w:document>"#;
        assert_eq!(read("a.docx", packed(&[("word/document.xml", docx)])).unwrap(), "## Terms\n\nRent & deposit€");
        let odt = r#"<office:text><text:h text:outline-level="1">Top</text:h><text:p>One <text:span>two</text:span> three<text:tab/>four</text:p></office:text>"#;
        assert_eq!(read("a.odt", packed(&[("content.xml", odt)])).unwrap(), "# Top\n\nOne two three\tfour");
        let slide = |t: &str| format!("<p:sld><a:p><a:r><a:t>{t}</a:t></a:r></a:p></p:sld>");
        assert_eq!(read("a.pptx", packed(&[("ppt/slides/slide1.xml", &slide("A")), ("ppt/slides/slide2.xml", &slide("B"))])).unwrap(), "A\n\u{c}B");
        let html = "<html><head><title>x</title></head><body><h1>Hi</h1><script>if (a<b) {}</script><p>One<br>two &lt;3 &unknown;</p></body></html>";
        assert_eq!(read("a.html", html.into()).unwrap(), "# Hi\n\nOne\ntwo <3 &unknown;");
        assert_eq!(read("a.txt", [0xFF, 0xFE, b'h', 0, b'i', 0].into()).unwrap(), "hi");
        for bad in [("b.docx", b"not a zip".to_vec()), ("b.pdf", b"%PDF-broken".to_vec()), ("b.txt", vec![0, 1, 2]), ("c.txt", b" \n".to_vec())] {
            assert!(read(bad.0, bad.1).is_err(), "{}", bad.0);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_space_on_a_page_goes() {
        assert_eq!(tidy("\n  \n 2.1 Rent   \n\n   \n\nTwo\nmonths\n   \n"), " 2.1 Rent\n\nTwo\nmonths\n\n");
    }

    #[test]
    fn only_documents_are_found() {
        let dir = std::env::temp_dir().join(format!("deskpincer-find-{}", std::process::id()));
        for name in ["a.md", "sub/b.PDF", ".hidden/c.md", "node_modules/d.md", "Thing.app/e.txt", ".env", "My Passwords.txt", "photo.jpg", "x.min.js", "~$draft.docx"] {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "text").unwrap();
        }
        std::fs::write(dir.join("empty.md"), "").unwrap();
        let (found, failed) = find(&dir);
        assert_eq!(found.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["a.md", "sub/b.PDF"]);
        assert!(failed.is_empty() && find(&dir.join("gone")).1.len() == 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
