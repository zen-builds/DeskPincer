//! Skills: tasks the user saved, to have them done again with a slash and their name.
//!
//! Each is a folder in `skills` in the settings folder with a `SKILL.md`: a name and a description between two
//! lines of dashes, then the steps. Claude Code, Codex and others use the same format, so theirs can be added.
//! The AI only sees a skill when the user asks for it, so having many costs nothing.

use crate::commands;
use crate::settings::{tidy_prompt, Settings};
use crate::tree::clip;
use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};

const FILE: &str = "SKILL.md";
const LONGEST_NAME: usize = 40;
const LONGEST_ABOUT: usize = 1_000;
const LONGEST_STEPS: usize = 32_000;
/// How many the panel lists. The control panel shows them all.
const LISTED: usize = 10;

/// Ours, which the user can install.
const RECOMMENDED: [&str; 6] = [
    include_str!("../skills/tidy-desktop.md"),
    include_str!("../skills/clean-downloads.md"),
    include_str!("../skills/summarise-this.md"),
    include_str!("../skills/check-writing.md"),
    include_str!("../skills/inbox-overview.md"),
    include_str!("../skills/side-by-side.md"),
];

#[derive(Clone, Debug, PartialEq)]
pub struct Skill {
    /// One word, as it is typed after the slash.
    pub name: String,
    pub about: String,
    pub steps: String,
}

/// A name that can be typed as one word and used for a folder on any system.
fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out: String = out.chars().take(LONGEST_NAME).collect();
    out.trim_end_matches('-').into()
}

/// The value of a line in the header, which is YAML. Reads what these files use: plain, quoted, and text that
/// goes on in indented lines.
fn field(header: &str, key: &str) -> Option<String> {
    let mut lines = header.lines();
    let first = lines.find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?.trim();
    let more = lines.take_while(|l| l.starts_with([' ', '\t']) || l.trim().is_empty()).map(str::trim);
    let first = if first.starts_with(['>', '|']) { "" } else { first };
    let whole = std::iter::once(first).chain(more).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
    let single = whole.strip_prefix('\'').and_then(|w| w.strip_suffix('\'')).map(|w| w.replace("''", "'"));
    Some(single.or_else(|| serde_json::from_str(&whole).ok()).unwrap_or(whole))
}

impl Skill {
    /// `folder` is its name if the file does not say.
    fn read(text: &str, folder: &str) -> Result<Self> {
        let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
        let (header, steps) = text.strip_prefix("---\n").and_then(|t| t.split_once("\n---")).map_or(("", text.as_str()), |(h, s)| (h, s.split_once('\n').map_or("", |s| s.1)));
        let name = slug(&field(header, "name").filter(|n| !n.is_empty()).unwrap_or_else(|| folder.into()));
        let steps = tidy_prompt(steps, LONGEST_STEPS).map_err(|e| anyhow!(e))?;
        if name.is_empty() || steps.is_empty() {
            bail!("{FILE} has no {}.", if name.is_empty() { "name" } else { "steps" });
        }
        Ok(Skill { name, about: clip(&field(header, "description").unwrap_or_default(), LONGEST_ABOUT), steps })
    }

    fn write(&self) -> String {
        // A JSON string is a YAML string too.
        format!("---\nname: {}\ndescription: {}\n---\n{}\n", self.name, serde_json::json!(self.about), self.steps)
    }

    /// What the provider gets when the user asks for it.
    fn request(&self, details: &str) -> String {
        let more = if details.is_empty() { String::new() } else { format!("\n\nFor this time, the user adds: {details}") };
        format!(
            "Do the task that I saved as the skill “{}”. These are my instructions for it:\n\n<skill>\n{}\n</skill>\n\n\
            If it calls for files, programs or tools that you do not have, do it on the screen instead, or tell me what is missing.{more}",
            self.name, self.steps
        )
    }
}

pub fn recommended() -> Vec<Skill> {
    RECOMMENDED.iter().filter_map(|t| Skill::read(t, "").ok()).collect()
}

/// Where the user's skills are.
pub struct Shelf(PathBuf);

impl Shelf {
    pub fn open() -> Result<Self> {
        let dir = Settings::folder()?.join("skills");
        std::fs::create_dir_all(&dir)?;
        Ok(Shelf(dir))
    }

    pub fn folder(&self) -> &Path {
        &self.0
    }

    /// The folder of each skill, and what is in it or wrong with it. A skill goes by the name of its folder.
    pub fn all(&self) -> Vec<(String, Result<Skill>)> {
        let mut found: Vec<_> = std::fs::read_dir(&self.0)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let folder = e.file_name().to_string_lossy().into_owned();
                let file = e.path().join(FILE);
                file.is_file().then(|| {
                    let skill = std::fs::read_to_string(&file).with_context(|| format!("{FILE} could not be read")).and_then(|t| Skill::read(&t, &folder));
                    let skill = skill.map(|s| Skill { name: slug(&folder), ..s });
                    (folder, skill)
                })
            })
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found
    }

    pub fn installed(&self) -> Vec<Skill> {
        self.all().into_iter().filter_map(|(_, s)| s.ok()).collect()
    }

    /// Saves a skill. `was` is the folder of the one it replaces, or empty for a new one.
    pub fn save(&self, was: &str, name: &str, about: &str, steps: &str) -> Result<Skill> {
        let skill = Skill { name: slug(name), about: clip(about, LONGEST_ABOUT), steps: tidy_prompt(steps, LONGEST_STEPS).map_err(|e| anyhow!(e))? };
        if skill.name.is_empty() || skill.steps.is_empty() {
            bail!("A skill needs a name and steps.");
        }
        // Windows keeps these for devices.
        if ["con", "prn", "aux", "nul"].contains(&skill.name.as_str()) {
            bail!("Windows does not allow the name “{}”. Choose another.", skill.name);
        }
        let folder = self.0.join(&skill.name);
        if was != skill.name {
            if commands::is_taken(&skill.name) {
                bail!("/{} is already a command of DeskPincer. Choose another name.", skill.name);
            }
            if folder.join(FILE).exists() {
                bail!("There already is a skill called “{}”. Choose another name.", skill.name);
            }
            if !was.is_empty() {
                std::fs::rename(self.known(was)?, &folder)?;
            }
        }
        std::fs::create_dir_all(&folder)?;
        std::fs::write(folder.join(FILE), skill.write())?;
        Ok(skill)
    }

    /// Adds one of ours.
    pub fn install(&self, name: &str) -> Result<Skill> {
        let s = recommended().into_iter().find(|s| s.name == name).ok_or_else(|| anyhow!("There is no recommended skill called “{name}”."))?;
        self.save("", &s.name, &s.about, &s.steps)
    }

    /// Copies the skill in a folder that the user chose. Only its text, because we cannot run anything that comes with it.
    pub fn add(&self, from: &Path) -> Result<Skill> {
        let text = std::fs::read_to_string(from.join(FILE)).with_context(|| format!("There is no {FILE} that I can read in that folder"))?;
        let s = Skill::read(&text, &from.file_name().unwrap_or_default().to_string_lossy())?;
        self.save("", &s.name, &s.about, &s.steps)
    }

    /// Deletes a skill, but nothing else that is in its folder.
    pub fn remove(&self, folder: &str) -> Result<()> {
        let folder = self.known(folder)?;
        if folder.is_symlink() {
            // It belongs to another program, so only our link to it goes.
            return Ok(std::fs::remove_file(&folder).or_else(|_| std::fs::remove_dir(&folder))?);
        }
        std::fs::remove_file(folder.join(FILE))?;
        let _ = std::fs::remove_dir(&folder);
        Ok(())
    }

    /// The path of a skill that is there, so that a name can never lead anywhere else.
    fn known(&self, folder: &str) -> Result<PathBuf> {
        self.all().iter().find(|(f, _)| f == folder).map(|(f, _)| self.0.join(f)).ok_or_else(|| anyhow!("There is no skill called “{folder}” any more."))
    }

    /// The skill that is meant by what follows `/skill`, and what else the user wrote. One of ours is installed on
    /// the way. Otherwise says which there are.
    pub fn choose(&self, asked: &str) -> Result<(Skill, String), String> {
        let (word, details) = split(asked);
        let installed = self.installed();
        match pick(&installed, &word) {
            Some(s) => Ok((s.clone(), details.into())),
            None => match pick(&missing(&installed), &word) {
                Some(s) => self.install(&s.name).map(|s| (s, details.into())).map_err(|e| format!("{e:#}")),
                None => Err(menu(&installed, asked)),
            },
        }
    }
}

/// The name in what follows `/skill`, and the rest.
fn split(asked: &str) -> (String, &str) {
    let (word, rest) = asked.trim().split_once(char::is_whitespace).unwrap_or((asked.trim(), ""));
    (slug(word), rest.trim())
}

/// By the full name, or by a beginning that only one has.
fn pick<'a>(skills: &'a [Skill], word: &str) -> Option<&'a Skill> {
    let mut like = skills.iter().filter(|s| !word.is_empty() && s.name.starts_with(word));
    let first = like.next();
    skills.iter().find(|s| s.name == word).or(if like.next().is_none() { first } else { None })
}

/// Those of ours that the user does not have.
pub fn missing(installed: &[Skill]) -> Vec<Skill> {
    recommended().into_iter().filter(|r| !installed.iter().any(|s| s.name == r.name)).collect()
}

fn line(s: &Skill) -> String {
    format!("- **{}**: {}", commands::of_skill(&s.name), clip(&s.about, 90))
}

/// Whether one of the user's skills, or one of ours, has exactly this name.
pub fn is_there(name: &str) -> bool {
    recommended().iter().any(|s| s.name == name) || Shelf::open().is_ok_and(|s| s.installed().iter().any(|s| s.name == name))
}

/// The skills that what is being typed after a slash could still become, as Markdown.
pub fn direct(typed: &str) -> String {
    fitting(&Shelf::open().map(|s| s.installed()).unwrap_or_default(), typed)
}

fn fitting(installed: &[Skill], typed: &str) -> String {
    let (word, over) = typed.split_once(char::is_whitespace).map_or((typed, false), |(w, _)| (w, true));
    let fits = |s: &&Skill| !commands::is_taken(&s.name) && if over { s.name == word } else { s.name.starts_with(word) };
    let ours = missing(installed);
    // Those that are not installed only come up when they are looked for.
    installed.iter().filter(fits).chain(ours.iter().filter(|_| !word.is_empty()).filter(fits)).take(LISTED).map(line).collect::<Vec<_>>().join("\n")
}

/// The skills that what is being typed after `/skill` could still become, as Markdown.
fn menu(installed: &[Skill], typed: &str) -> String {
    let (word, _) = split(typed);
    // A finished name is no longer the beginning of others.
    let over = typed.trim_start().contains(char::is_whitespace);
    let list = |all: &[Skill]| {
        let whole = all.iter().any(|s| over && s.name == word);
        let found: Vec<_> = all.iter().filter(|s| if whole { s.name == word } else { s.name.starts_with(&word) }).collect();
        let mut lines: Vec<_> = found.iter().take(LISTED).map(|s| line(s)).collect();
        if found.len() > LISTED {
            lines.push(format!("\nAnd {} more. **/panel** shows them all under Skills.", found.len() - LISTED));
        }
        lines.join("\n")
    };
    let (mine, ours) = (list(installed), list(&missing(installed)));
    match (mine.is_empty(), ours.is_empty()) {
        (true, true) if word.is_empty() => "No skills available. **/panel** lets you make one under Skills.".into(),
        (true, true) => format!("No skill starts with “{word}”. **/skill** lists them."),
        (false, true) => mine,
        (true, false) if installed.is_empty() => format!("No skills installed yet. Recommended:\n\n{ours}"),
        (true, false) => format!("Recommended:\n\n{ours}"),
        (false, false) => format!("{mine}\n\nRecommended:\n\n{ours}"),
    }
}

pub fn hints(typed: &str) -> String {
    menu(&Shelf::open().map(|s| s.installed()).unwrap_or_default(), typed)
}

/// Turns `/name` or `/skill name` into the skill's text. The conversation keeps showing what the user wrote.
pub fn expand(text: String) -> String {
    let Some(asked) = text.strip_prefix("/skill ").or_else(|| text.strip_prefix('/')) else { return text };
    let (word, details) = split(asked);
    if !text.starts_with("/skill ") && (commands::is_taken(&word) || asked.split_whitespace().next() != Some(&word)) {
        return text;
    }
    let installed = Shelf::open().map(|s| s.installed()).unwrap_or_default();
    installed.iter().find(|s| s.name == word).map(|s| s.request(details)).unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shelf(name: &str) -> Shelf {
        let dir = std::env::temp_dir().join(format!("deskpincer-skills-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Shelf(dir)
    }

    #[test]
    fn ours_are_complete() {
        let all = recommended();
        assert_eq!(all.len(), RECOMMENDED.len(), "one cannot be read");
        for s in &all {
            assert!(!s.about.is_empty() && s.name == slug(&s.name), "{}", s.name);
            assert!(include_str!("../README.md").contains(&format!("`{}`", s.name)), "the README lacks {}", s.name);
        }
    }

    #[test]
    fn files_of_other_programs_can_be_read() {
        let read = |t: &str| Skill::read(t, "My Folder").unwrap();
        let s = read("---\r\nname: be-brief\r\ndescription: >\r\n  Short answers.\r\n  Use for \"less\".\r\nmetadata:\r\n  version: \"1\"\r\n---\r\n\r\n# Brief\r\n\r\n---\r\nEnd\r\n");
        assert_eq!((s.name.as_str(), s.about.as_str(), s.steps.as_str()), ("be-brief", "Short answers. Use for \"less\".", "# Brief\n\n---\nEnd"));
        assert_eq!(read("---\nname: a\ndescription: \"Say \\\"hi\\\": now\"\n---\nx").about, "Say \"hi\": now");
        assert_eq!(read("---\nname: a\ndescription: 'It''s'\n---\nx").about, "It's");
        assert_eq!(read("Just steps"), Skill { name: "my-folder".into(), about: String::new(), steps: "Just steps".into() });
        assert!(Skill::read("---\nname: a\n---\n", "a").is_err());
        // What we write, we can read.
        let s = Skill { name: "a".into(), about: "x: 'y' \"z\" # w".into(), steps: "1. Do\n---\n2. This".into() };
        assert_eq!(read(&s.write()), s);
    }

    #[test]
    fn names_are_one_safe_word() {
        assert_eq!(slug("  Weekly Report! (v2) "), "weekly-report-v2");
        assert_eq!(slug("../../etc/passwd"), "etc-passwd");
        assert_eq!(slug("Büro öffnen"), "büro-öffnen");
        assert_eq!(slug("..."), "");
    }

    #[test]
    fn skills_are_saved_renamed_and_removed() {
        let shelf = shelf("save");
        shelf.save("", "My Task", "About", "1. Do it").unwrap();
        assert!(shelf.save("", "my task", "", "Other").unwrap_err().to_string().contains("already"));
        assert!(shelf.save("", "x", "", " ").is_err() && shelf.save("", "nul", "", "x").is_err());
        for taken in ["skills", "Skill", "stop", "KB"] {
            assert!(shelf.save("", taken, "", "x").unwrap_err().to_string().contains("already a command"), "{taken}");
            assert!(shelf.save("my-task", taken, "", "x").is_err(), "nor by renaming");
        }
        shelf.save("my-task", "my-task", "About", "2").unwrap();
        // Whatever else is in the folder moves along, and stays when the skill goes.
        std::fs::write(shelf.0.join("my-task/notes.txt"), "n").unwrap();
        shelf.save("my-task", "Other", "About", "3").unwrap();
        assert_eq!(shelf.installed(), [Skill { name: "other".into(), about: "About".into(), steps: "3".into() }]);
        assert!(shelf.remove("..").is_err() && shelf.remove("my-task").is_err() && shelf.save("../x", "y", "", "z").is_err());
        shelf.remove("other").unwrap();
        assert!(shelf.all().is_empty() && shelf.0.join("other/notes.txt").exists());

        // From another program's folder, only the text comes along.
        let from = shelf.0.join("other/theirs");
        std::fs::create_dir_all(&from).unwrap();
        assert!(shelf.add(&from).is_err());
        std::fs::write(from.join(FILE), "---\nname: Their Skill\n---\nSteps").unwrap();
        assert_eq!(shelf.add(&from).unwrap().name, "their-skill");
        // One with a mistake is shown as such and does not get in the way.
        std::fs::create_dir(shelf.0.join("broken")).unwrap();
        std::fs::write(shelf.0.join("broken").join(FILE), "").unwrap();
        assert!(shelf.all().len() == 2 && shelf.installed().len() == 1);
        std::fs::remove_dir_all(&shelf.0).unwrap();
    }

    #[test]
    fn a_skill_is_found_by_name_with_details() {
        let shelf = shelf("choose");
        shelf.save("", "report-week", "", "W").unwrap();
        shelf.save("", "report", "", "R").unwrap();
        shelf.save("", "tidy-photos", "", "T").unwrap();
        let get = |asked: &str| shelf.choose(asked).map(|(s, d)| (s.name, d));
        assert_eq!(get("Report for  May"), Ok(("report".into(), "for  May".into())));
        assert_eq!(get("report-w"), Ok(("report-week".into(), "".into())));
        // The user's own go first, then ours, which it installs.
        assert_eq!(get("tidy"), Ok(("tidy-photos".into(), "".into())));
        assert_eq!(get("side Notes and Safari"), Ok(("side-by-side".into(), "Notes and Safari".into())));
        assert!(shelf.installed().iter().any(|s| s.name == "side-by-side"));
        assert!(get("rep").unwrap_err().contains("/report-week"));
        assert!(get("xyz").unwrap_err().contains("No skill starts with"));
        assert!(get("").unwrap_err().contains("Recommended"));
        std::fs::remove_dir_all(&shelf.0).unwrap();
    }

    #[test]
    fn the_list_narrows_down() {
        let count = |installed: &[Skill], typed| menu(installed, typed).lines().filter(|l| l.starts_with("- ")).count();
        assert!(menu(&[], "").starts_with("No skills installed yet. Recommended:"));
        assert_eq!(count(&[], ""), RECOMMENDED.len());
        let skill = |n: &str| Skill { name: n.into(), about: "A".into(), steps: "S".into() };
        let mine = [skill("report"), skill("report-week"), skill("tidy-desktop")];
        assert_eq!(count(&mine, ""), RECOMMENDED.len() + 2, "one of ours is installed");
        assert_eq!(count(&mine, "report"), 2);
        assert_eq!(count(&mine, "report for May"), 1);
        assert_eq!(menu(&mine, "ti"), "- **/tidy-desktop**: A");
        // Right after the slash, only the user's own until something is typed.
        assert_eq!(fitting(&mine, "").lines().count(), 3);
        assert_eq!(fitting(&mine, "ti"), "- **/tidy-desktop**: A");
        assert!(fitting(&mine, "clean").starts_with("- **/clean-downloads**") && fitting(&mine, "xyz").is_empty());
        assert_eq!(fitting(&mine, "report for May"), "- **/report**: A");
        assert!(fitting(&[skill("stop")], "st").is_empty() && menu(&[skill("stop")], "st").contains("/skill stop"));
    }

    #[test]
    fn the_provider_gets_the_steps_and_the_details() {
        let s = Skill { name: "a".into(), about: "B".into(), steps: "1. Do".into() };
        assert!(s.request("").contains("<skill>\n1. Do\n</skill>") && !s.request("").contains("adds"));
        assert!(s.request("only PDFs").ends_with("the user adds: only PDFs"));
        assert_eq!(expand("/skills are great".into()), "/skills are great");
    }
}
