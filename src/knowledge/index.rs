//! What is known about the documents of one folder, and how to find something in it.

use super::chunk::{Chunk, Rule};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Doc {
    pub name: String,
    pub size: u64,
    pub modified: u64,
    /// File type and shape, which decide how it is split. Empty if it has no text that can be read.
    pub group: String,
    pub chunks: Vec<Chunk>,
}

#[derive(Clone, Debug, Default)]
pub struct Index {
    /// The settings it was made with. With others it has to be made again.
    pub made_with: String,
    /// How each group is split.
    pub plan: BTreeMap<String, Rule>,
    pub docs: BTreeMap<String, Arc<Doc>>,
}

#[derive(Serialize, Deserialize)]
struct Head {
    version: u32,
    made_with: String,
    plan: BTreeMap<String, Rule>,
}

/// Raise this when the same document would be split or read in another way.
const VERSION: u32 = 2;

impl Index {
    pub fn load(file: &Path) -> Option<Self> {
        let mut lines = BufReader::new(std::fs::File::open(file).ok()?).lines();
        let head: Head = serde_json::from_str::<Head>(&lines.next()?.ok()?).ok()?;
        if head.version != VERSION {
            // The documents have to be read again, but the AI need not be asked again how to split them.
            return Some(Index { made_with: head.made_with, plan: head.plan, docs: BTreeMap::new() });
        }
        let docs = lines.map_while(Result::ok).filter_map(|l| serde_json::from_str::<Doc>(&l).ok()).map(|d| (d.name.clone(), Arc::new(d))).collect();
        Some(Index { made_with: head.made_with, plan: head.plan, docs })
    }

    pub fn save(&self, file: &Path) -> Result<()> {
        let part = file.with_extension("part");
        let mut out = BufWriter::new(std::fs::File::create(&part).with_context(|| format!("Could not write {}", part.display()))?);
        writeln!(out, "{}", serde_json::to_string(&Head { version: VERSION, made_with: self.made_with.clone(), plan: self.plan.clone() })?)?;
        for doc in self.docs.values() {
            serde_json::to_writer(&mut out, &**doc)?;
            out.write_all(b"\n")?;
        }
        out.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        // In one step, so that a crash never leaves half an index.
        Ok(std::fs::rename(&part, file)?)
    }

    pub fn passages(&self) -> usize {
        self.docs.values().map(|d| d.chunks.len()).sum()
    }
}

/// Words in lower case. Scripts without spaces count by character.
fn terms(text: &str, mut each: impl FnMut(&str)) {
    let lower = text.to_lowercase();
    let mut from = None;
    for (at, c) in lower.char_indices().chain([(lower.len(), ' ')]) {
        let single = matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{0e00}'..='\u{0e7f}');
        if c.is_alphanumeric() && !single {
            from.get_or_insert(at);
            continue;
        }
        if let Some(from) = from.take() {
            each(&lower[from..at]);
        }
        if single {
            each(&lower[at..at + c.len_utf8()]);
        }
    }
}

/// How well a word in a text fits one that is looked for: “contract” also finds “contracts”.
fn fits(word: &str, wanted: &str) -> f32 {
    if word == wanted {
        return 1.0;
    }
    let (short, long) = if word.len() < wanted.len() { (word, wanted) } else { (wanted, word) };
    let Some(rest) = long.strip_prefix(short) else { return 0.0 };
    if short.len() >= 4 && rest.len() <= 3 || short.len() == 3 && rest == "s" { 0.7 } else { 0.0 }
}

/// A passage: which index, document and part.
#[derive(Clone, Debug)]
pub struct Hit {
    pub index: usize,
    pub doc: Arc<Doc>,
    pub part: usize,
    pub score: f32,
}

/// Finds passages by their words (BM25), and by meaning where there are vectors for it.
/// `meant` holds the query's own vector for each index that has some.
pub fn search(indexes: &[Arc<Index>], query: &str, meant: &[Option<Vec<f32>>], most: usize) -> Vec<Hit> {
    let mut wanted: Vec<String> = vec![];
    terms(query, |t| if !wanted.iter().any(|w| w == t) { wanted.push(t.into()) });
    let (mut by_words, mut by_meaning) = (vec![], vec![]);
    let (mut having, mut passages, mut total) = (vec![0u32; wanted.len()], 0u32, 0u64);
    for (n, index) in indexes.iter().enumerate() {
        for doc in index.docs.values() {
            let mut named = vec![0f32; wanted.len()];
            terms(&doc.name, |t| wanted.iter().zip(&mut named).for_each(|(w, f)| *f = f.max(fits(t, w))));
            for (part, chunk) in doc.chunks.iter().enumerate() {
                let (mut counts, mut length) = (vec![0f32; wanted.len()], 0u32);
                for text in [&chunk.title, &chunk.text] {
                    terms(text, |t| {
                        length += 1;
                        wanted.iter().zip(&mut counts).for_each(|(w, f)| *f += fits(t, w));
                    });
                }
                passages += 1;
                total += length as u64;
                having.iter_mut().zip(&counts).for_each(|(h, c)| *h += (*c > 0.0) as u32);
                // The name of the file alone brings up only its beginning.
                if counts.iter().any(|c| *c > 0.0) || part == 0 && named.iter().any(|c| *c > 0.0) {
                    counts.iter_mut().zip(&named).for_each(|(c, f)| *c += f);
                    by_words.push((n, doc, part, counts, length));
                }
                if let Some(meant) = meant.get(n).and_then(|m| m.as_ref()).filter(|m| m.len() == chunk.vector.len()) {
                    by_meaning.push((n, doc, part, chunk.vector.iter().zip(meant).map(|(a, b)| a * b).sum::<f32>()));
                }
            }
        }
    }
    let average = (total as f32 / passages.max(1) as f32).max(1.0);
    let rare: Vec<f32> = having.iter().map(|h| (1.0 + (passages as f32 - *h as f32 + 0.5) / (*h as f32 + 0.5)).ln()).collect();
    let mut words: Vec<_> = by_words
        .into_iter()
        .map(|(n, doc, part, counts, length)| {
            let long = 1.2 * (0.25 + 0.75 * length as f32 / average);
            let sum: f32 = counts.iter().zip(&rare).map(|(c, r)| r * c * 2.2 / (c + long)).sum();
            let share = counts.iter().filter(|c| **c > 0.0).count() as f32 / wanted.len().max(1) as f32;
            (n, doc, part, sum * (0.4 + 0.6 * share))
        })
        .collect();
    words.sort_by(|a, b| b.3.total_cmp(&a.3));
    by_meaning.sort_by(|a, b| b.3.total_cmp(&a.3));
    // The two kinds of score cannot be compared, but the places can.
    let mut hits: HashMap<(usize, &str, usize), Hit> = HashMap::new();
    for list in [&words, &by_meaning] {
        for (place, (n, doc, part, _)) in list.iter().take(60).enumerate() {
            hits.entry((*n, &doc.name, *part)).or_insert_with(|| Hit { index: *n, doc: (*doc).clone(), part: *part, score: 0.0 }).score += 1.0 / (30.0 + place as f32);
        }
    }
    let mut hits: Vec<_> = hits.into_values().collect();
    hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| (a.index, &a.doc.name, a.part).cmp(&(b.index, &b.doc.name, b.part))));
    // One long document must not crowd out the others.
    let mut from: HashMap<(usize, String), usize> = HashMap::new();
    hits.retain(|h| {
        let n = from.entry((h.index, h.doc.name.clone())).or_default();
        *n += 1;
        *n <= 3
    });
    hits.truncate(most);
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(docs: &[(&str, &[(&str, &[f32])])]) -> Arc<Index> {
        let doc = |name: &str, chunks: &[(&str, &[f32])]| {
            let chunks = chunks.iter().map(|(t, v)| Chunk { text: t.to_string(), line: 1, vector: v.to_vec(), ..Default::default() }).collect();
            (name.to_string(), Arc::new(Doc { name: name.into(), size: 1, modified: 1, group: "txt prose".into(), chunks }))
        };
        Arc::new(Index { docs: docs.iter().map(|(n, c)| doc(n, c)).collect(), ..Default::default() })
    }

    #[test]
    fn the_best_passage_comes_first() {
        let a = index(&[("lease.txt", &[("The deposit is two months of rent.", &[]), ("Pets are allowed in the garden.", &[])]), ("food.txt", &[("Rent a cake tin. The cake is good.", &[])])]);
        let b = index(&[("Contracts 2026.txt", &[("Nothing else here.", &[]), ("More of it.", &[])]), ("jp.txt", &[("敷金は二ヶ月分です。", &[])])]);
        let all = [a, b];
        let find = |q: &str| search(&all, q, &[], 5).iter().map(|h| (h.index, h.doc.name.clone(), h.part)).collect::<Vec<_>>();
        assert_eq!(find("How much is the rent deposit?")[0], (0, "lease.txt".into(), 0));
        assert_eq!(find("pet"), [(0, "lease.txt".into(), 1)]);
        assert!(find("dep").is_empty(), "too short to be the beginning of another word");
        assert_eq!(find("garden"), [(0, "lease.txt".into(), 1)]);
        assert_eq!(find("contract"), [(1, "Contracts 2026.txt".into(), 0)], "by the file's name");
        assert_eq!(find("敷金")[0], (1, "jp.txt".into(), 0));
        assert!(find("").is_empty() && find("zebra").is_empty());
    }

    #[test]
    fn meaning_finds_other_words() {
        let a = index(&[("a.txt", &[("The dog barks.", &[1.0, 0.0]), ("Stock prices fell.", &[0.0, 1.0])])]);
        let hits = search(&[a.clone()], "puppy", &[Some(vec![0.9, 0.1])], 1);
        assert_eq!(hits[0].part, 0);
        assert!(search(&[a], "puppy", &[Some(vec![1.0])], 1).is_empty(), "made by another model");
    }

    #[test]
    fn an_index_survives_the_round_trip() {
        let file = std::env::temp_dir().join(format!("deskpincer-index-{}.jsonl", std::process::id()));
        let mut a = (*index(&[("a.txt", &[("Hi\n\"you\"", &[0.25, -1.5])])])).clone();
        a.plan.insert("txt prose".into(), super::super::chunk::usual("prose"));
        a.save(&file).unwrap();
        let b = Index::load(&file).unwrap();
        assert!(b.docs == a.docs && b.plan == a.plan);
        std::fs::write(&file, "{\"version\": 0}").unwrap();
        assert!(Index::load(&file).is_none());
        std::fs::remove_file(&file).unwrap();
    }
}
