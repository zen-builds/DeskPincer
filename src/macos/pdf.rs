//! Draws a page of a PDF as a picture, and finds where words are on it.

use crate::knowledge::source::{flat, pieces, places};
use anyhow::{anyhow, bail, Result};
use objc2::rc::{autoreleasepool, Retained};
use objc2::AllocAnyThread;
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep};
use objc2_foundation::{NSData, NSDictionary, NSRange, NSRect, NSSize};
use objc2_pdf_kit::{PDFDisplayBox, PDFDocument, PDFPage};
use serde_json::{json, Value};
use std::io::{Read, Write};

/// Sharp on a Retina screen in the control panel.
const WIDTH: f64 = 1400.0;
const TALLEST: f64 = 4000.0;
const BOX: PDFDisplayBox = PDFDisplayBox::CropBox;

struct Page {
    page: Retained<PDFPage>,
    text: String,
}

impl Page {
    /// Where these words are: a rectangle for each line, as shares of the page, from its top left.
    fn find(&self, words: &str) -> Vec<[f64; 4]> {
        let Some((from, to)) = places(&flat(&self.text), words).first().copied() else { return vec![] };
        let wide = |s: &str| s.encode_utf16().count();
        let range = NSRange::new(wide(&self.text[..from]), wide(&self.text[from..to]));
        let Some(found) = (unsafe { self.page.selectionForRange(range) }) else { return vec![] };
        let (size, turn) = (self.size(), unsafe { self.page.transformForBox(BOX) });
        let lines = unsafe { found.selectionsByLine() };
        lines
            .iter()
            .map(|line| unsafe { line.boundsForPage(&self.page) })
            .filter(|r| r.size.width > 0.0 && r.size.height > 0.0)
            .map(|r| {
                // Text on a page that is turned is turned with it.
                let corner = |x: f64, y: f64| (turn.a * x + turn.c * y + turn.tx, turn.b * x + turn.d * y + turn.ty);
                let (p, q) = (corner(r.origin.x, r.origin.y), corner(r.origin.x + r.size.width, r.origin.y + r.size.height));
                let (left, right, low, high) = (p.0.min(q.0), p.0.max(q.0), p.1.min(q.1), p.1.max(q.1));
                [left / size.width, 1.0 - high / size.height, (right - left) / size.width, (high - low) / size.height]
            })
            .collect()
    }

    /// As it is shown, so with the sides swapped if it lies on its side.
    fn size(&self) -> NSSize {
        let r: NSRect = unsafe { self.page.boundsForBox(BOX) };
        if unsafe { self.page.rotation() } % 180 == 0 { r.size } else { NSSize::new(r.size.height, r.size.width) }
    }

    fn png(&self) -> Result<Vec<u8>> {
        let size = self.size();
        if size.width < 1.0 || size.height < 1.0 {
            bail!("an empty page");
        }
        let scale = (WIDTH / size.width).min(TALLEST / size.height);
        let image = unsafe { self.page.thumbnailOfSize_forBox(NSSize::new(size.width * scale, size.height * scale), BOX) };
        let bits = image.TIFFRepresentation().and_then(|t| NSBitmapImageRep::imageRepWithData(&t)).ok_or_else(|| anyhow!("no picture"))?;
        let png = unsafe { bits.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) };
        Ok(png.ok_or_else(|| anyhow!("no picture"))?.to_vec())
    }
}

/// The page where the cited words are, or else the passage. Fails if neither can be found.
pub fn page(bytes: &[u8], ask: &Value) -> Result<Value> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    autoreleasepool(|_| {
        let document = unsafe { PDFDocument::initWithData(PDFDocument::alloc(), &NSData::with_bytes(bytes)) }.ok_or_else(|| anyhow!("not a PDF"))?;
        let (passage, quote) = (ask["passage"].as_str().unwrap_or_default(), ask["quote"].as_str().unwrap_or_default());
        let begins = ask["page"].as_u64().unwrap_or(1).max(1) as usize - 1;
        let ends = ask["last"].as_u64().unwrap_or(1).max(1) as usize - 1;
        let pages: Vec<(usize, Page)> = (begins..=ends.min(begins + 60))
            .filter_map(|n| {
                // Beyond the end it would raise an exception.
                let page = (n < unsafe { document.pageCount() }).then(|| unsafe { document.pageAtIndex(n) })??;
                let text = unsafe { page.string() }.map(|s| s.to_string()).unwrap_or_default();
                Some((n, Page { page, text }))
            })
            .collect();
        // A passage can go on on the next page, and its lines may be in another order here.
        let around = |p: &Page| match p.find(passage) {
            all if !all.is_empty() => all,
            _ => passage.lines().filter(|l| flat(l).len() >= 12).flat_map(|l| p.find(l)).collect(),
        };
        let cited = |p: &Page| pieces(quote).into_iter().flat_map(|w| p.find(w)).collect::<Vec<_>>();
        let exact = pages.iter().map(|p| (p, cited(&p.1))).find(|(_, marks)| !marks.is_empty());
        let is_cited = exact.is_some();
        // They may be spread over the pages of the passage.
        let whole = pieces(quote).into_iter().all(|w| pages.iter().any(|p| !p.1.find(w).is_empty()));
        let (at, soft, strong) = match exact {
            // On the wrong page of the passage, the same words could mean something else.
            Some((p, strong)) => (p, around(&p.1), strong),
            None => pages.iter().map(|p| (p, vec![], around(&p.1))).find(|(_, _, marks)| !marks.is_empty()).ok_or_else(|| anyhow!("not on the page"))?,
        };
        if soft.is_empty() && strong.is_empty() {
            bail!("not on the page");
        }
        let (n, page) = at;
        let size = page.size();
        Ok(json!({
            "page": n + 1, "pages": unsafe { document.pageCount() }, "cited": is_cited, "whole": whole, "shape": size.width / size.height,
            "soft": soft, "strong": strong, "png": STANDARD.encode(page.png()?),
        }))
    })
}

/// The `pdf-page` subcommand. Like `pdf-text`, it gets the content and not a path.
pub fn helper() -> Result<()> {
    let mut all = vec![];
    std::io::stdin().read_to_end(&mut all)?;
    let end = all.iter().position(|b| *b == b'\n').ok_or_else(|| anyhow!("no question"))?;
    let out = page(&all[end + 1..], &serde_json::from_slice(&all[..end])?)?;
    Ok(std::io::stdout().write_all(out.to_string().as_bytes())?)
}
