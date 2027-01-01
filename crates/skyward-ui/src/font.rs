use ab_glyph::{Font, FontRef, GlyphId, PxScale, ScaleFont, VariableFont};
use anyhow::{anyhow, Result};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// A typeface turned to for characters an earlier one does not draw. The
/// phone's system lists several, each covering the scripts the others miss,
/// so they are held as an ordered stack and tried in turn. Each keeps its
/// own metrics since a system font need not share MiSans' units-per-em or
/// height.
#[derive(Clone)]
pub(crate) struct Fallback {
    pub(crate) font: FontRef<'static>,
    pub(crate) upem: f32,
    pub(crate) height: f32,
}

/// A glyph together with the font it came from: `0` is the main face and
/// `1..` indexes the fallback stack. Glyph ids of different fonts live in
/// different spaces, so carrying the choice with the id keeps `ink_of` and
/// `kern` from looking a glyph up in the wrong font.
#[derive(Clone, Copy)]
pub(crate) struct Glyph {
    pub(crate) id: GlyphId,
    /// 0 = main face, otherwise the fallback at `font - 1`.
    pub(crate) font: u16,
}

/// One weight instance of a typeface. MiSans ships as a variable font, so
/// every UI weight is the same file with a different `wght` coordinate.
pub struct Face {
    pub(crate) font: FontRef<'static>,
    /// The system fonts used in order for characters the main one lacks.
    pub(crate) fallback: Vec<Fallback>,
    upem: f32,
    height: f32,
    /// What drawing text in the face has worked out, kept: outlining a
    /// glyph of a variable font, its points moved for the weight, and
    /// rasterizing it cost more than all else a page draws.
    known: RefCell<Known>,
}

/// A glyph's ink: coverage from 0 to 255 for each pixel of a `w` × `h`
/// box whose top-left corner lies (`x`, `y`) from the whole pixel holding
/// the pen position.
pub(crate) struct Ink {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub cov: Vec<u8>,
}

/// Glyphs are drawn this many positions to a pixel each way, and their
/// ink kept for each.
pub(crate) const SUBPIXELS: f32 = 4.0;

/// So many glyph inks at the most are kept; past that, they are drawn
/// anew.
const GLYPHS_KEPT: usize = 16_384;

/// Which font (0 main, else fallback index), glyph, size and quarter-pixel a
/// drawn glyph's ink was cached for.
type InkKey = (u16, u16, u32, u8, u8);

#[derive(Default)]
struct Known {
    /// Each character's glyph and advance, unscaled.
    chars: HashMap<char, (Glyph, f32)>,
    /// The reference ideograph's ink extent at each em size.
    inks: HashMap<u32, (f32, f32)>,
    /// Each glyph's ink at each size and position within a pixel; nothing
    /// for a glyph without an outline. The key's second field tells which
    /// font the glyph id belongs to (0 main, else a fallback index).
    glyphs: HashMap<InkKey, Option<Rc<Ink>>>,
}

impl Face {
    fn new(data: &'static [u8], index: u32, weight: f32) -> Result<Self> {
        Self::with_fallback(data, index, weight, Vec::new())
    }

    /// A face with an ordered fallback stack turned to for characters it
    /// lacks.
    fn with_fallback(data: &'static [u8], index: u32, weight: f32, fallback: Vec<Fallback>) -> Result<Self> {
        let mut font =
            FontRef::try_from_slice_and_index(data, index).map_err(|e| anyhow!("parse font: {e}"))?;
        font.set_variation(b"wght", weight);
        let upem = font.units_per_em().ok_or_else(|| anyhow!("font has no units-per-em"))?;
        let height = font.height_unscaled();
        Ok(Face { font, fallback, upem, height, known: RefCell::new(Known::default()) })
    }

    /// The font a glyph came from: the main face, or one of the fallbacks.
    fn font_of(&self, g: &Glyph) -> &FontRef<'static> {
        if g.font == 0 { &self.font } else { &self.fallback[g.font as usize - 1].font }
    }

    /// The scale a glyph's own font must be drawn at to look the size the
    /// main face does at `scale`. The main face keeps `scale` unchanged, so
    /// every visual match measured against MiSans stays exactly as it was.
    fn scale_for(&self, g: &Glyph, scale: PxScale) -> PxScale {
        if g.font > 0 {
            let f = &self.fallback[g.font as usize - 1];
            return PxScale::from(scale.x * f.height * self.upem / (f.upem * self.height));
        }
        scale
    }

    /// The ascent-minus-descent a glyph's advance is measured against.
    fn height_for(&self, g: &Glyph) -> f32 {
        if g.font > 0 { self.fallback[g.font as usize - 1].height } else { self.height }
    }

    /// The glyph for `ch`, and how far it advances the pen at `scale`. A
    /// character the main face does not draw is taken from the first
    /// fallback that has it, so the system's whole font stack is covered.
    pub(crate) fn glyph(&self, ch: char, scale: PxScale) -> (Glyph, f32) {
        let (g, advance) = *self.known.borrow_mut().chars.entry(ch).or_insert_with(|| {
            let id = self.font.glyph_id(ch);
            if id.0 != 0 {
                return (Glyph { id, font: 0 }, self.font.h_advance_unscaled(id));
            }
            for (n, f) in self.fallback.iter().enumerate() {
                let id = f.font.glyph_id(ch);
                if id.0 != 0 {
                    return (Glyph { id, font: n as u16 + 1 }, f.font.h_advance_unscaled(id));
                }
            }
            (Glyph { id, font: 0 }, self.font.h_advance_unscaled(id))
        });
        let scaled = self.scale_for(&g, scale);
        (g, advance * scaled.x / self.height_for(&g))
    }

    /// The ink of glyph `g` at `scale`, drawn `qx` and `qy` quarters of a
    /// pixel right of and below a whole pixel.
    pub(crate) fn ink_of(&self, g: Glyph, scale: PxScale, qx: u8, qy: u8) -> Option<Rc<Ink>> {
        let key = (g.id.0, g.font, scale.x.to_bits(), qx, qy);
        if let Some(ink) = self.known.borrow().glyphs.get(&key) {
            return ink.clone();
        }
        let ink = self.ink_of_uncached(g, scale, qx, qy);
        let mut known = self.known.borrow_mut();
        if known.glyphs.len() >= GLYPHS_KEPT {
            known.glyphs.clear();
        }
        known.glyphs.insert(key, ink.clone());
        ink
    }

    /// [`Self::ink_of`] without what it keeps: the glyph's outline filled
    /// into a box as wide and as tall as its ink, in whichever of the main
    /// face and its fallbacks the glyph came from.
    fn ink_of_uncached(&self, g: Glyph, scale: PxScale, qx: u8, qy: u8) -> Option<Rc<Ink>> {
        let at = ab_glyph::point(qx as f32 / SUBPIXELS, qy as f32 / SUBPIXELS);
        let font = self.font_of(&g);
        let s = self.scale_for(&g, scale);
        let outline = font.outline(g.id)?;
        let factor = font.as_scaled(s).scale_factor();
        let b = outline.px_bounds(factor, at);
        let (w, h) = (b.width() as u32, b.height() as u32);
        if w == 0 || h == 0 {
            return Some(Rc::new(Ink { x: b.min.x as i32, y: b.min.y as i32, w, h, cov: Vec::new() }));
        }
        // ab_glyph's own `draw` rasterises into a box exactly as wide as the
        // ink, and its rasterizer writes a pixel's coverage to the flat
        // array by index: a line that reaches past the box's left edge, by
        // a rounding of its position, has a negative column, and the index
        // that comes to is the end of the row above rather than one to
        // leave out. That row's end then carries coverage it never drew,
        // which fills the glyph's whole box in for the quarter of a pixel
        // where it happens. So the outline is filled here instead, into a
        // box with spare columns on both sides for whatever reaches past
        // either edge, and only the ink's own columns are kept.
        const SPARE: usize = 2;
        let span = w as usize + SPARE * 2;
        let mut raster = ab_glyph_rasterizer::Rasterizer::new(span, h as usize);
        let offset = at - b.min + ab_glyph::point(SPARE as f32, 0.0);
        let up = |p: &ab_glyph::Point| ab_glyph::point(p.x * factor.horizontal, p.y * -factor.vertical) + offset;
        for curve in &outline.curves {
            match *curve {
                ab_glyph::OutlineCurve::Line(p0, p1) => raster.draw_line(up(&p0), up(&p1)),
                ab_glyph::OutlineCurve::Quad(p0, p1, p2) => raster.draw_quad(up(&p0), up(&p1), up(&p2)),
                ab_glyph::OutlineCurve::Cubic(p0, p1, p2, p3) => raster.draw_cubic(up(&p0), up(&p1), up(&p2), up(&p3)),
            }
        }
        let mut cov = vec![0u8; (w * h) as usize];
        raster.for_each_pixel(|index, coverage| {
            let (x, y) = (index % span, index / span);
            if x >= SPARE && x < SPARE + w as usize {
                cov[y * w as usize + (x - SPARE)] = (coverage.clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        });
        Some(Rc::new(Ink { x: b.min.x as i32, y: b.min.y as i32, w, h, cov }))
    }

    /// Kerning between two glyphs. Glyphs from different fonts do not kern
    /// against each other; a pair from the main face keeps the exact kerning
    /// it had before there was a fallback.
    pub(crate) fn kern(&self, a: Glyph, b: Glyph, scale: PxScale) -> f32 {
        if a.font != b.font {
            return 0.0;
        }
        self.font_of(&a).as_scaled(self.scale_for(&b, scale)).kern(a.id, b.id)
    }

    /// ab_glyph scales by ascent-minus-descent; the UI sizes text by the em,
    /// the same way Android `sp` values are defined.
    pub fn scale(&self, em_px: f32) -> PxScale {
        PxScale::from(em_px * self.height / self.upem)
    }

    /// Whether the typeface draws `ch` itself.
    pub fn has(&self, ch: char) -> bool {
        self.font.glyph_id(ch).0 != 0
    }

    /// Vertical ink extent of the reference ideograph 「中」 relative to the
    /// baseline (negative is above). Rows centre text on this, as the stock
    /// settings do.
    pub fn ink(&self, em_px: f32) -> (f32, f32) {
        if let Some(&ink) = self.known.borrow().inks.get(&em_px.to_bits()) {
            return ink;
        }
        let ink = self.bounds('中', em_px);
        self.known.borrow_mut().inks.insert(em_px.to_bits(), ink);
        ink
    }

    /// The line text is set on, above and below the baseline (negative is
    /// above): the face's ascent and descent, which a text field's cursor
    /// spans.
    pub fn line(&self, em_px: f32) -> (f32, f32) {
        let k = em_px / self.upem;
        (-self.font.ascent_unscaled() * k, -self.font.descent_unscaled() * k)
    }

    /// Height of a capital letter above the baseline, for Latin lettering
    /// placed by its cap line.
    pub fn cap(&self, em_px: f32) -> f32 {
        -self.bounds('H', em_px).0
    }

    /// Where the ink of `text` set at `em_px` starts and ends along the
    /// line, from where the pen starts: its glyphs' leftmost ink and their
    /// rightmost, from their outlines, unrounded. The pen moves as a run of
    /// text is drawn, kerning and all.
    pub fn ink_span(&self, text: &str, em_px: f32) -> (f32, f32) {
        let scale = self.scale(em_px);
        let k = em_px / self.upem;
        let (mut pen, mut prev, mut span) = (0.0, None, (f32::MAX, f32::MIN));
        for ch in text.chars() {
            let (g, advance) = self.glyph(ch, scale);
            if let Some(p) = prev {
                pen += self.kern(p, g, scale);
            }
            let outline = self.font_of(&g).outline(g.id);
            if let Some(o) = outline {
                let k = if g.font > 0 { em_px / self.fallback[g.font as usize - 1].upem } else { k };
                span = (span.0.min(pen + o.bounds.min.x * k), span.1.max(pen + o.bounds.max.x * k));
            }
            pen += advance;
            prev = Some(g);
        }
        span
    }

    /// How far along the line the pen stands before each character of
    /// `text` set at `em_px` and after the last, kerning and all: one
    /// more place than the text has characters.
    pub fn stops(&self, text: &str, em_px: f32) -> Vec<f32> {
        let scale = self.scale(em_px);
        let (mut pen, mut prev) = (0.0, None);
        let mut stops = vec![0.0];
        for ch in text.chars() {
            let (g, advance) = self.glyph(ch, scale);
            if let Some(p) = prev {
                pen += self.kern(p, g, scale);
            }
            pen += advance;
            prev = Some(g);
            stops.push(pen);
        }
        stops
    }

    fn bounds(&self, ch: char, em_px: f32) -> (f32, f32) {
        let glyph = self.font.glyph_id(ch).with_scale_and_position(self.scale(em_px), ab_glyph::point(0.0, 0.0));
        let og = self.font.outline_glyph(glyph).unwrap_or_else(|| panic!("font has no outline for {ch:?}"));
        let b = og.px_bounds();
        (b.min.y, b.max.y)
    }
}

/// `wght` per text role, fitted on Xiaomi 17 Ultra screenshots:
/// for each string, the size and weight whose rendering matches the ink
/// width, height and colour-normalised coverage (`skyward-preview --match`).
pub struct Weights {
    pub title: f32,
    pub heading: f32,
    pub label: f32,
    pub body: f32,
    pub value: f32,
    pub badge: f32,
    pub status: f32,
    pub strong: f32,
    pub speed: f32,
    pub display: f32,
}

pub const STOCK_WEIGHTS: Weights = Weights {
    title: 322.0,
    heading: 365.0,
    label: 370.0,
    body: 315.0,
    value: 320.0,
    badge: 505.0,
    status: 485.0,
    strong: 545.0,
    speed: 680.0,
    display: 480.0,
};

pub struct Fonts {
    /// Large page title.
    pub title: Face,
    /// Row, card and grid-value titles.
    pub heading: Face,
    /// Section captions.
    pub label: Face,
    /// Subtitles, placeholders and explanatory text.
    pub body: Face,
    /// Trailing values.
    pub value: Face,
    pub badge: Face,
    pub status: Face,
    /// Digits inside the battery pill.
    pub strong: Face,
    /// How fast data goes, in the status bar.
    pub speed: Face,
    /// The About page wordmark.
    pub display: Face,
    /// The terminal's monospaced face, for the characters it has.
    pub mono: Face,
    /// What the UI typeface says about itself.
    pub info: FontInfo,
    /// What the monospaced typeface says about itself.
    pub mono_info: FontInfo,
    data: &'static [u8],
    index: u32,
    /// The phone's system fonts, in the order the system lists them, held
    /// for characters the main face lacks and for faces made later at an
    /// arbitrary weight. The bytes are read once and live for the process.
    sys: Vec<(&'static [u8], u32)>,
}

/// A font file the system configuration names, and the language of the
/// family that named it.
struct Candidate {
    name: String,
    lang: Option<String>,
}

/// One system font the recovery read from the installed system, kept as
/// bytes that live for the process.
#[derive(Clone, Copy)]
pub struct SystemFont {
    pub(crate) data: &'static [u8],
    pub(crate) index: u32,
}

/// The system fonts the recovery read, in the order the system lists them.
/// Every font covers the scripts the ones before it miss, so together they
/// draw what the phone's whole font stack draws.
#[derive(Clone, Default)]
pub struct SystemFonts {
    fonts: Vec<SystemFont>,
}

impl SystemFont {
    /// Ask the installed system which of its fonts to use, reading the same
    /// configuration Android itself reads: `fonts.xml` names the default
    /// families and `font_fallback.xml` the ones that cover a script the
    /// default misses. On this phone both are written by the vendor from
    /// `miui_fonts.xml` / `miui_font_fallback.xml`; the recovery mounts the
    /// system under `/mnt/system`, so callers pass each file at its mounted
    /// path together with the directories its fonts live in.
    ///
    /// The order the system lists its fonts is its priority: the default
    /// family (sans-serif, usually Roboto) comes first and the script
    /// fallbacks (zh-Hans, a CJK font) later. Keep every file that draws a
    /// Chinese character, in that order, as one stack: the phone draws what
    /// it draws because a later font fills the characters an earlier one
    /// lacks, and single-file fallback left rare glyphs blank. Replacing the
    /// default font - even with one given CJK glyphs - is honoured because
    /// it keeps its place at the head of the stack. Within a collection only
    /// the Simplified face is taken, to pick the mainland glyph set.
    pub fn discover(configs: &[PathBuf], font_dirs: &[PathBuf]) -> Option<SystemFonts> {
        // Read every configuration, not just the first that has entries:
        // fonts.xml names the defaults, font_fallback.xml the rest of the
        // stack. Keep the system's order and drop files named twice.
        let mut entries: Vec<Candidate> = Vec::new();
        for config in configs {
            let Ok(text) = std::fs::read_to_string(config) else { continue };
            for entry in Self::font_entries(&text) {
                if !entries.iter().any(|e| e.name == entry.name) {
                    entries.push(entry);
                }
            }
        }
        let mut fonts: Vec<SystemFont> = Vec::new();
        for entry in entries {
            for dir in font_dirs {
                let path = dir.join(&entry.name);
                let Ok(bytes) = std::fs::read(&path) else { continue };
                let count = ttf_parser::fonts_in_collection(&bytes).unwrap_or(1);
                let mut best: Option<(u32, i32)> = None;
                for index in 0..count {
                    let Ok(face) = ttf_parser::Face::parse(&bytes, index) else { continue };
                    if face.glyph_index('中').is_none() {
                        continue;
                    }
                    let score = Self::face_score(&face, &entry.name, entry.lang.as_deref());
                    if best.is_none_or(|(_, held)| score > held) {
                        best = Some((index, score));
                    }
                }
                if let Some((index, _)) = best {
                    fonts.push(SystemFont { data: Box::leak(bytes.into_boxed_slice()), index });
                }
                break;
            }
        }
        (!fonts.is_empty()).then_some(SystemFonts { fonts })
    }

    /// A font file named by the system configuration, with the language of
    /// the family that named it (`zh-Hans` for Simplified Chinese).
    fn font_entries(text: &str) -> Vec<Candidate> {
        let Ok(doc) = roxmltree::Document::parse(text) else { return Vec::new() };
        let mut entries: Vec<Candidate> = Vec::new();
        for node in doc.descendants().filter(|n| n.has_tag_name("font")) {
            let name = node
                .attribute("fname")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| node.text().map(str::trim).filter(|s| !s.is_empty()));
            if let Some(name) = name
                && !name.contains('/')
                && !entries.iter().any(|e| e.name == name)
            {
                let lang = node
                    .ancestors()
                    .find(|a| a.has_tag_name("family"))
                    .and_then(|f| f.attribute("lang"))
                    .map(str::to_string);
                entries.push(Candidate { name: name.to_string(), lang });
            }
        }
        entries
    }

    /// Whether a face's family name marks it as Simplified Chinese. The CJK
    /// collections name their regional faces "Noto Sans CJK SC", "… TC",
    /// "… JP" and so on; vendor fonts say "Simplified" or "Hans".
    fn is_sc_family(family: &str) -> bool {
        let f = family.to_ascii_lowercase();
        f.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word == "sc" || word == "hans" || word == "simplified")
    }

    /// How well a face suits the pages: highest for a Simplified Chinese
    /// face, then for one a `zh-Hans` family asked for, then for a file whose
    /// own name says SC. Ties fall back to the system's order.
    fn face_score(face: &ttf_parser::Face, file: &str, lang: Option<&str>) -> i32 {
        let mut score = 0;
        let family = face
            .names()
            .into_iter()
            .find(|n| n.name_id == ttf_parser::name_id::FAMILY && n.is_unicode())
            .and_then(|n| n.to_string())
            .unwrap_or_default();
        if Self::is_sc_family(&family) {
            score += 4;
        }
        if lang.is_some_and(|l| l.to_ascii_lowercase().contains("hans")) {
            score += 2;
        }
        // Filenames glue the region on: NotoSansSC, MiSansSC. A plain
        // contains is right here, where a face name needs whole words.
        let f = file.to_ascii_lowercase();
        if f.contains("sc-") || f.contains("sc.") || f.ends_with("sc") {
            score += 1;
        }
        score
    }

    /// Read every `candidates` file that is both readable and a font init
    /// can parse, in order, as a one-file-per-font stack. A collection's face
    /// is chosen by its index. Kept for when no configuration can be read.
    pub fn probe(candidates: &[(PathBuf, u32)]) -> Option<SystemFonts> {
        let mut fonts = Vec::new();
        for (path, index) in candidates {
            let Ok(bytes) = std::fs::read(path) else { continue };
            if ttf_parser::Face::parse(&bytes, *index).is_err() {
                continue;
            }
            fonts.push(SystemFont { data: Box::leak(bytes.into_boxed_slice()), index: *index });
        }
        (!fonts.is_empty()).then_some(SystemFonts { fonts })
    }
}

/// A typeface's own name, version and copyright, from its name table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontInfo {
    pub family: String,
    pub version: String,
    /// The copyright notice, when the font carries one; some leave it to the
    /// licence file that comes with them.
    pub copyright: Option<String>,
}

impl FontInfo {
    fn read(data: &[u8], index: u32) -> Result<FontInfo> {
        let face = ttf_parser::Face::parse(data, index).map_err(|e| anyhow!("parse font: {e}"))?;
        let name = |id: u16| -> Option<String> {
            face.names().into_iter().filter(|n| n.name_id == id && n.is_unicode()).find_map(|n| n.to_string())
        };
        let needed = |id: u16| name(id).ok_or_else(|| anyhow!("the font names no entry {id}"));
        let version = needed(ttf_parser::name_id::VERSION)?;
        Ok(FontInfo {
            family: needed(ttf_parser::name_id::FAMILY)?,
            // "Version 4.009" names the version twice in a row labelled 版本.
            version: version.trim_prefix("Version ").to_string(),
            copyright: name(ttf_parser::name_id::COPYRIGHT_NOTICE),
        })
    }
}

/// Read a font file for the life of the process: the faces borrow its bytes.
fn leak(path: &Path) -> Result<&'static [u8]> {
    let bytes = std::fs::read(path).map_err(|e| anyhow!("read font {}: {e}", path.display()))?;
    Ok(Box::leak(bytes.into_boxed_slice()))
}

impl Fonts {
    /// The UI typeface from `path` (face `index` of a collection) and the
    /// terminal's monospaced one from `mono`.
    pub fn load(path: impl AsRef<Path>, index: u32, mono: impl AsRef<Path>) -> Result<Self> {
        Self::load_with(path, index, mono, &STOCK_WEIGHTS)
    }

    pub fn load_with(path: impl AsRef<Path>, index: u32, mono: impl AsRef<Path>, w: &Weights) -> Result<Self> {
        Self::from_bytes(leak(path.as_ref())?, index, leak(mono.as_ref())?, Vec::new(), w)
    }

    /// The UI typeface for the recovery, which can use the phone's system
    /// font. With `use_system` the first system font is the main face and the
    /// bundled one starts the fallback stack; otherwise the bundled face is
    /// main and the whole system stack backs it up for characters it lacks.
    /// When no system font could be read, the bundled face is used alone.
    pub fn load_system(
        path: impl AsRef<Path>,
        index: u32,
        mono: impl AsRef<Path>,
        system: Option<SystemFonts>,
        use_system: bool,
    ) -> Result<Self> {
        let bundled = leak(path.as_ref())?;
        let mono = leak(mono.as_ref())?;
        let stack: Vec<(&'static [u8], u32)> = system
            .map(|s| s.fonts.into_iter().map(|f| (f.data, f.index)).collect())
            .unwrap_or_default();
        // With the system font chosen as the main face, the rest of its
        // stack covers what it lacks and the bundled font is the last
        // resort. Otherwise the bundled face is main and the system stack
        // is what it falls back to, possibly empty.
        let (data, face_index, sys) = if use_system && !stack.is_empty() {
            let mut rest = stack[1..].to_vec();
            rest.push((bundled, index));
            (stack[0].0, stack[0].1, rest)
        } else {
            (bundled, index, stack)
        };
        Self::from_bytes(data, face_index, mono, sys, &STOCK_WEIGHTS)
    }

    /// The faces over font files already read: one copy of the bytes backs
    /// every weight instance. `system` is the ordered `(bytes, face index)`
    /// stack to turn to for characters `data` does not draw; empty means the
    /// face stands alone.
    fn from_bytes(
        data: &'static [u8],
        index: u32,
        mono_data: &'static [u8],
        system: Vec<(&'static [u8], u32)>,
        w: &Weights,
    ) -> Result<Self> {
        // Each weight is its own parsed face, so build a matching fallback
        // stack for it: the same weight on each font, for a consistent look.
        let fallbacks = |wght: f32| -> Vec<Fallback> {
            system.iter().filter_map(|(bytes, i)| {
                let mut font = FontRef::try_from_slice_and_index(bytes, *i).ok()?;
                font.set_variation(b"wght", wght);
                let (upem, height) = (font.units_per_em()?, font.height_unscaled());
                Some(Fallback { font, upem, height })
            }).collect()
        };
        let face = |wght: f32| Face::with_fallback(data, index, wght, fallbacks(wght));
        let sys = system.clone();
        Ok(Fonts {
            title: face(w.title)?,
            heading: face(w.heading)?,
            label: face(w.label)?,
            body: face(w.body)?,
            value: face(w.value)?,
            badge: face(w.badge)?,
            status: face(w.status)?,
            strong: face(w.strong)?,
            speed: face(w.speed)?,
            display: face(w.display)?,
            // A single-weight file: the coordinate asks for the weight it is.
            mono: Face::new(mono_data, 0, 400.0)?,
            info: FontInfo::read(data, index)?,
            mono_info: FontInfo::read(mono_data, 0)?,
            data,
            index,
            sys,
        })
    }

    /// An extra instance at an arbitrary `wght` coordinate.
    pub fn face(&self, weight: f32) -> Result<Face> {
        let fallbacks = self.sys.iter().filter_map(|(bytes, i)| {
            let mut font = FontRef::try_from_slice_and_index(bytes, *i).ok()?;
            font.set_variation(b"wght", weight);
            let (upem, height) = (font.units_per_em()?, font.height_unscaled());
            Some(Fallback { font, upem, height })
        }).collect();
        Face::with_fallback(self.data, self.index, weight, fallbacks)
    }

    /// `(tag, min, default, max)` for every variation axis.
    pub fn axes(&self) -> Vec<(String, f32, f32, f32)> {
        self.title
            .font
            .variations()
            .into_iter()
            .map(|a| (String::from_utf8_lossy(&a.tag).into_owned(), a.min_value, a.default_value, a.max_value))
            .collect()
    }
}

/// The typefaces the recovery image carries, from the repository. Their
/// files are read once for the whole test program: each read is kept for
/// the life of the process, and MiSans alone is 20 MB.
#[cfg(test)]
pub(crate) fn bundled() -> Fonts {
    static FILES: std::sync::OnceLock<(&'static [u8], &'static [u8])> = std::sync::OnceLock::new();
    let &(data, mono) = FILES.get_or_init(|| {
        let dir = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../resources/fonts"));
        (leak(&dir.join("MiSansVF.ttf")).unwrap(), leak(&dir.join("KirkMono-Regular.ttf")).unwrap())
    });
    Fonts::from_bytes(data, 0, mono, Vec::new(), &STOCK_WEIGHTS).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_as_tall_as_the_stock_search_fields_cursor() {
        // Xiaomi 17 Ultra, 3 px a dp, the search field's 16.9 dp text: its
        // placeholder's ink 47 px tall, its cursor 69 px, measured on screen.
        let f = bundled();
        let em = 16.9 * 3.0;
        let (ink_top, ink_bottom) = f.heading.ink(em);
        let (top, bottom) = f.heading.line(em);
        assert!((ink_bottom - ink_top - 47.0).abs() <= 2.0, "ink {ink_top}..{ink_bottom}");
        assert!((bottom - top - 69.0).abs() <= 2.0, "line {top}..{bottom}");
    }

    #[test]
    fn a_character_the_face_lacks_is_drawn_from_the_fallback() {
        static FILES: std::sync::OnceLock<(&'static [u8], &'static [u8])> = std::sync::OnceLock::new();
        let &(mono, sans) = FILES.get_or_init(|| {
            let dir = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../resources/fonts"));
            (leak(&dir.join("KirkMono-Regular.ttf")).unwrap(), leak(&dir.join("MiSansVF.ttf")).unwrap())
        });
        let build = |with_fallback: bool| {
            let fb = if with_fallback {
                let mut font = FontRef::try_from_slice(sans).unwrap();
                font.set_variation(b"wght", 400.0);
                let (upem, height) = (font.units_per_em().unwrap(), font.height_unscaled());
                vec![Fallback { font, upem, height }]
            } else {
                Vec::new()
            };
            Face::with_fallback(mono, 0, 400.0, fb).unwrap()
        };
        let plain = build(false);
        let with_fb = build(true);
        // KirkMono has no ideograph; MiSans does.
        assert!(!plain.has('中'), "the monospaced face lacks 中");
        let scale = plain.scale(24.0);
        let (plain_g, _) = plain.glyph('中', scale);
        let (fb_g, _) = with_fb.glyph('中', scale);
        assert!(plain_g.id.0 == 0 && plain_g.font == 0, "without a fallback the glyph is missing");
        assert!(fb_g.font == 1 && fb_g.id.0 != 0, "with one it comes from the fallback");
        assert!(with_fb.ink_of(fb_g, scale, 0, 0).is_some(), "and the fallback glyph has ink to draw");
    }

    #[test]
    fn a_later_fallback_draws_what_an_earlier_one_lacks() {
        // The phone's whole font stack is the fallback, not one font: a rare
        // ideograph the first fallback misses must come from a later one.
        let noto = Path::new("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc");
        if !noto.exists() {
            return;
        }
        static FILES: std::sync::OnceLock<(&'static [u8], &'static [u8])> = std::sync::OnceLock::new();
        let &(mono, cjk) = FILES.get_or_init(|| {
            let dir = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../resources/fonts"));
            (leak(&dir.join("KirkMono-Regular.ttf")).unwrap(), leak(noto).unwrap())
        });
        let build = |stack: Vec<Fallback>| Face::with_fallback(mono, 0, 400.0, stack).unwrap();
        let as_fallback = |bytes: &'static [u8], index: u32| {
            let font = FontRef::try_from_slice_and_index(bytes, index).unwrap();
            let (upem, height) = (font.units_per_em().unwrap(), font.height_unscaled());
            Fallback { font, upem, height }
        };
        // A rare extension-B ideograph (U+20BB7) is in the CJK font but not
        // the bundled ones. Written as an escape so the source-level check
        // that every literal glyph is drawn by MiSans stays meaningful.
        let rare_char = '\u{20BB7}';
        // The first fallback is KirkMono, which has none of these; the CJK
        // font supplies the rare glyph from the second slot.
        let first = build(vec![as_fallback(mono, 0)]);
        let second = build(vec![as_fallback(mono, 0), as_fallback(cjk, 2)]);
        let scale = second.scale(24.0);
        let (rare, _) = second.glyph(rare_char, scale);
        assert!(rare.font == 2 && rare.id.0 != 0, "a later fallback must supply the rare glyph");
        assert!(second.ink_of(rare, scale, 0, 0).is_some(), "and its ink can be drawn");
        // With only the first fallback the glyph is absent.
        let (rare0, _) = first.glyph(rare_char, scale);
        assert!(rare0.id.0 == 0, "the short stack has no rare glyph");
    }

    #[test]
    fn the_system_configuration_names_its_fonts() {
        // fonts.xml writes the file as the text of <font>, with <axis>
        // children, and repeats a file for each weight; font_fallback.xml
        // writes it as an fname attribute. Both orders are the system's.
        let fonts_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<familyset version="23">
  <family name="sans-serif">
    <font weight="400" style="normal">Roboto-Regular.ttf
      <axis tag="wght" stylevalue="400" />
    </font>
    <font weight="700" style="normal">Roboto-Regular.ttf
      <axis tag="wght" stylevalue="700" />
    </font>
  </family>
  <family lang="zh-Hans">
    <font weight="400" style="normal">NotoSansCJK-Regular.ttc</font>
  </family>
</familyset>"#;
        let got = SystemFont::font_entries(fonts_xml);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].name, "Roboto-Regular.ttf");
        assert_eq!(got[1].name, "NotoSansCJK-Regular.ttc");
        assert_eq!(got[1].lang.as_deref(), Some("zh-Hans"));

        let fallback_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<familyset version="1">
  <family lang="zh-Hans">
    <font fname="MiSansCJK-Regular.ttf" weight="400" />
  </family>
  <family lang="und-Jpan">
    <font fname="NotoSansCJK-Regular.ttc" />
  </family>
</familyset>"#;
        let got = SystemFont::font_entries(fallback_xml);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].name, "MiSansCJK-Regular.ttf");
        assert_eq!(got[0].lang.as_deref(), Some("zh-Hans"));
        assert_eq!(got[1].name, "NotoSansCJK-Regular.ttc");
        assert_eq!(got[1].lang.as_deref(), Some("und-Jpan"));

        assert!(SystemFont::font_entries("not xml at all").is_empty());
    }

    #[test]
    fn a_simplified_family_name_is_told_from_the_other_regions() {
        // The CJK collections name their faces by region; only one of them
        // is the mainland Simplified Chinese glyph set the reader expects.
        assert!(SystemFont::is_sc_family("Noto Sans CJK SC"));
        assert!(SystemFont::is_sc_family("Source Han Sans Simplified Chinese"));
        assert!(SystemFont::is_sc_family("MiSans SC"));
        assert!(SystemFont::is_sc_family("Noto Sans SC"));
        assert!(!SystemFont::is_sc_family("Noto Sans CJK JP"));
        assert!(!SystemFont::is_sc_family("Noto Sans CJK KR"));
        assert!(!SystemFont::is_sc_family("Noto Sans CJK TC"));
        assert!(!SystemFont::is_sc_family("Noto Sans CJK HK"));
        assert!(!SystemFont::is_sc_family("Noto Sans CJK"));
        // "sans" must not be mistaken for "sc": they are separate words.
        assert!(!SystemFont::is_sc_family("Roboto Sans Regular"));
    }

    #[test]
    fn the_configs_default_font_beats_a_scored_fallback() {
        // Replacing the default font (Roboto-Regular.ttf) with one that draws
        // Chinese must be honoured: it stays first in the stack. The later
        // zh-Hans font must be kept too, so rare glyphs the first misses are
        // still drawn. The order must not be re-sorted by a region's name.
        let cjk = Path::new("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc");
        if !cjk.exists() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("skyward-font-discover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let link = |from: &Path, name: &str| {
            std::fs::hard_link(from, dir.join(name)).unwrap();
            name.to_string()
        };
        let assets = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../resources/fonts"));
        // The default family's file: MiSans draws 中 but its name scores 0.
        let default = link(&assets.join("MiSansVF.ttf"), "Roboto-Regular.ttf");
        // A fallback family named for the script would score higher.
        let fallback = link(cjk, "NotoSansCJK-Regular.ttc");
        let config = dir.join("fonts.xml");
        std::fs::write(&config, format!(
            r#"<familyset><family name="sans-serif"><font>{default}</font></family>
               <family lang="zh-Hans"><font>{fallback}</font></family></familyset>"#
        )).unwrap();

        let got = SystemFont::discover(&[config], std::slice::from_ref(&dir)).unwrap();
        assert_eq!(got.fonts.len(), 2, "both configured fonts must be in the stack");
        let family = FontInfo::read(got.fonts[0].data, got.fonts[0].index).unwrap().family;
        assert_eq!(family, "MiSans VF", "the default font must stay first in the stack");
        let later = FontInfo::read(got.fonts[1].data, got.fonts[1].index).unwrap().family;
        assert_eq!(later, "Noto Sans CJK SC", "the fallback must follow it");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_simplified_face_is_chosen_from_a_collection() {
        // When the build image carries the real collection, check the whole
        // path: every face draws 中, but the SC one must still win.
        let path = Path::new("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc");
        let Ok(bytes) = std::fs::read(path) else { return };
        let count = ttf_parser::fonts_in_collection(&bytes).unwrap_or(1);
        let mut best = (0u32, -1i32);
        for index in 0..count {
            let face = ttf_parser::Face::parse(&bytes, index).unwrap();
            if face.glyph_index('中').is_none() {
                continue;
            }
            let score = SystemFont::face_score(&face, "NotoSansCJK-Regular.ttc", None);
            if score > best.1 {
                best = (index, score);
            }
        }
        let sc = ttf_parser::Face::parse(&bytes, best.0).unwrap();
        let family = sc.names().into_iter()
            .find(|n| n.name_id == ttf_parser::name_id::FAMILY && n.is_unicode())
            .and_then(|n| n.to_string()).unwrap_or_default();
        assert_eq!(family, "Noto Sans CJK SC", "chose {family} at face {}", best.0);
    }

    #[test]
    fn the_loaded_fonts_draw_rare_glyphs_from_the_system_stack() {
        // End to end: with a CJK font in the discovered stack, the UI faces
        // draw an extension-B ideograph neither bundled font has, whether or
        // not the system font is the main face.
        let noto = Path::new("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc");
        if !noto.exists() {
            return;
        }
        let assets = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../resources/fonts"));
        let rare = '\u{20BB7}';
        // First font (the user's default) draws 中 but not the rare glyph;
        // the CJK one after it supplies the missing character.
        let stack = Some(SystemFonts { fonts: vec![
            SystemFont { data: leak(&assets.join("MiSansVF.ttf")).unwrap(), index: 0 },
            SystemFont { data: leak(noto).unwrap(), index: 2 },
        ] });
        for use_system in [false, true] {
            let f = Fonts::load_system(
                assets.join("MiSansVF.ttf"), 0,
                assets.join("KirkMono-Regular.ttf"),
                stack.clone(), use_system,
            ).unwrap();
            let scale = f.body.scale(24.0);
            let (g, _) = f.body.glyph(rare, scale);
            assert!(g.id.0 != 0, "rare glyph must be drawn (use_system={use_system})");
            assert!(f.body.ink_of(g, scale, 0, 0).is_some(), "and have ink to draw");
        }
    }
}
