use std::collections::HashMap;
use std::sync::Arc;

use fontdb::{Database, Family, Query, Stretch, Style, Weight};
use swash::FontRef;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::shape::ShapeContext;
use swash::zeno::Format;

use crate::boxdraw;
use crate::config::{FontConfig, SymbolMapRule};

pub const ATLAS_SIZE: u32 = 2048;
const MAX_SHAPED_RUN_CACHE: usize = 4096;
const ASCII_START: u32 = 0x20;
const ASCII_COUNT: usize = 96; // 0x20..0x80

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    pub ch: char,
    pub bold: bool,
    pub italic: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ShapedGlyphKey {
    face_idx: usize,
    gid: u16,
    synthetic_bold: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ShapeRunKey {
    bold: bool,
    italic: bool,
    text: String,
    widths: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct CachedGlyph {
    /// Atlas UV coordinates in pixels.
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// Placement offset relative to cell origin (x = left bearing, y = top from baseline).
    pub left: i32,
    pub top: i32,
    /// True for color emoji (RGBA), false for alpha-mask text glyphs.
    pub is_color: bool,
}

/// A shaped glyph positioned relative to the start of a text run.
#[derive(Debug, Clone, Copy)]
pub struct ShapedGlyph {
    pub glyph: CachedGlyph,
    /// Cell offset from the start of the shaped run (in columns).
    pub col_offset: f32,
    /// Extra sub-cell x/y offset from OpenType positioning (combining marks / kerning).
    pub x_offset: f32,
    pub y_offset: f32,
}

/// Pending rectangular RGBA8 upload into the GPU glyph atlas.
pub struct AtlasUpload {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct CellMetrics {
    pub width: u32,
    pub height: u32,
    pub baseline: i32,
}

struct LoadedFace {
    id: fontdb::ID,
    data: Arc<Vec<u8>>,
    index: u32,
}

impl LoadedFace {
    fn as_font_ref(&self) -> Option<FontRef<'_>> {
        FontRef::from_index(&self.data, self.index as usize)
    }
}

struct CompiledSymbolRule {
    rule: SymbolMapRule,
    face_idx: usize,
}

/// Fast heuristic: does a single character potentially participate in an OpenType
/// programming ligature or complex script shaping when adjacent to other characters?
#[inline]
pub fn char_may_ligate(ch: char) -> bool {
    let cp = ch as u32;
    if cp < 0x80 {
        // ASCII letters/digits/space never start programming ligatures on their own;
        // operator/punctuation symbols (`->`, `=>`, `!=`, `::`, `<=`, `||`, `/*`, etc.) do.
        !ch.is_ascii_alphanumeric() && ch != ' '
    } else {
        // Non-Latin scripts (Arabic, Indic, Thai, etc.) or combining marks may need shaping;
        // single Nerd Font / Latin-ext / box-drawing glyphs do not.
        matches!(
            cp,
            0x0300..=0x036F // Combining Diacritical Marks
            | 0x0590..=0x10FF // Hebrew, Arabic, Syriac, Indic, Thai, Lao, Tibetan, Myanmar
            | 0x1700..=0x1DFF // Tagalog..Combining Diacritical Supplement
            | 0x200C..=0x200D // ZWNJ / ZWJ
            | 0xFE00..=0xFE0F // Variation Selectors
            | 0xFE20..=0xFE2F // Combining Half Marks
        )
    }
}

/// Pure-Rust font loader + OpenType shaper (`swash::shape`) + glyph rasterizer
/// + dynamic RGBA8 shelf atlas (`fontdb` + `swash`).
pub struct FontAtlas {
    db: Database,
    scale_ctx: ScaleContext,
    shape_ctx: ShapeContext,
    faces: Vec<LoadedFace>,
    regular_idx: Option<usize>,
    bold_idx: Option<usize>,
    italic_idx: Option<usize>,
    bold_italic_idx: Option<usize>,
    has_distinct_bold: bool,
    fallback_indices: Vec<usize>,
    symbol_rules: Vec<CompiledSymbolRule>,
    px_size: f32,
    scale_factor: f32,
    thicken: f32,
    gamma: f32,
    box_drawing: bool,
    ligatures: bool,
    metrics: CellMetrics,
    /// O(1) flat cache for printable ASCII `0x20..0x80` × 4 `(bold, italic)` styles.
    /// Outer `Option` = populated?, inner `Option` = glyph present (or cached miss).
    ascii_cache: [Option<Option<CachedGlyph>>; ASCII_COUNT * 4],
    /// Non-ASCII glyph cache (also caches `None` misses so missing glyphs never re-scan fonts).
    cache: HashMap<GlyphKey, Option<CachedGlyph>>,
    shaped_cache: HashMap<ShapedGlyphKey, Option<CachedGlyph>>,
    /// Cached OpenType-shaped text runs so static/repeating TUI runs never re-run `swash::shape`.
    run_cache: HashMap<ShapeRunKey, Vec<ShapedGlyph>>,
    pending_uploads: Vec<AtlasUpload>,
    atlas_cleared: bool,
    needs_reset_before_frame: bool,
    shelf_x: u32,
    shelf_y: u32,
    shelf_h: u32,
}

impl FontAtlas {
    pub fn new(cfg: &FontConfig, scale_factor: f64) -> Self {
        let mut db = Database::new();
        db.load_system_fonts();

        let mut atlas = Self {
            db,
            scale_ctx: ScaleContext::new(),
            shape_ctx: ShapeContext::new(),
            faces: Vec::new(),
            regular_idx: None,
            bold_idx: None,
            italic_idx: None,
            bold_italic_idx: None,
            has_distinct_bold: false,
            fallback_indices: Vec::new(),
            symbol_rules: Vec::new(),
            px_size: 16.0,
            scale_factor: 1.0,
            thicken: cfg.thicken,
            gamma: cfg.gamma,
            box_drawing: cfg.box_drawing,
            ligatures: cfg.ligatures,
            metrics: CellMetrics {
                width: 9,
                height: 18,
                baseline: 14,
            },
            ascii_cache: [None; ASCII_COUNT * 4],
            cache: HashMap::new(),
            shaped_cache: HashMap::new(),
            run_cache: HashMap::new(),
            pending_uploads: Vec::new(),
            atlas_cleared: true,
            needs_reset_before_frame: false,
            shelf_x: 1,
            shelf_y: 1,
            shelf_h: 0,
        };
        atlas.reconfigure(cfg, scale_factor);
        atlas
    }

    pub fn reconfigure(&mut self, cfg: &FontConfig, scale_factor: f64) {
        self.scale_factor = scale_factor.max(0.5) as f32;
        self.thicken = cfg.thicken.clamp(0.0, 2.0);
        self.gamma = cfg.gamma.clamp(0.5, 3.0);
        self.box_drawing = cfg.box_drawing;
        self.ligatures = cfg.ligatures;
        self.px_size = (cfg.size * (96.0 / 72.0) * self.scale_factor).clamp(6.0, 192.0);

        self.faces.clear();
        self.fallback_indices.clear();
        self.symbol_rules.clear();

        self.regular_idx = self
            .load_face_idx(&cfg.family, Weight::NORMAL, Style::Normal)
            .or_else(|| self.load_monospace_idx(Weight::NORMAL, Style::Normal));
        self.bold_idx = self
            .load_face_idx(&cfg.family, Weight::BOLD, Style::Normal)
            .or_else(|| self.load_monospace_idx(Weight::BOLD, Style::Normal));
        self.italic_idx = self
            .load_face_idx(&cfg.family, Weight::NORMAL, Style::Italic)
            .or_else(|| self.load_monospace_idx(Weight::NORMAL, Style::Italic));
        self.bold_italic_idx = self
            .load_face_idx(&cfg.family, Weight::BOLD, Style::Italic)
            .or_else(|| self.load_monospace_idx(Weight::BOLD, Style::Italic));

        self.has_distinct_bold = match (self.regular_idx, self.bold_idx) {
            (Some(r), Some(b)) => self.faces[r].id != self.faces[b].id,
            _ => false,
        };

        // Compile per-Unicode-range symbol_map rules first.
        for rule in &cfg.symbol_map {
            if let Some(face_idx) = self.load_face_idx(&rule.family, Weight::NORMAL, Style::Normal)
            {
                self.symbol_rules.push(CompiledSymbolRule {
                    rule: rule.clone(),
                    face_idx,
                });
            }
        }

        for fb in &cfg.fallback {
            if let Some(idx) = self.load_face_idx(fb, Weight::NORMAL, Style::Normal) {
                self.fallback_indices.push(idx);
            }
        }
        if let Some(idx) = self.load_monospace_idx(Weight::NORMAL, Style::Normal) {
            self.fallback_indices.push(idx);
        }
        if let Some(idx) = self.load_generic_idx(Family::SansSerif, Weight::NORMAL, Style::Normal) {
            self.fallback_indices.push(idx);
        }

        self.metrics = self.compute_metrics(cfg.line_height);
        self.reset_atlas();
    }

    /// Must be called at the start of a frame so any deferred atlas reset happens
    /// cleanly before new `GlyphInstance` UVs are emitted.
    pub fn begin_frame(&mut self) {
        if self.needs_reset_before_frame {
            self.reset_atlas();
            self.needs_reset_before_frame = false;
        }
    }

    pub fn metrics(&self) -> CellMetrics {
        self.metrics
    }

    pub fn ligatures_enabled(&self) -> bool {
        self.ligatures
    }

    pub fn box_drawing_enabled(&self) -> bool {
        self.box_drawing
    }

    pub fn take_atlas_cleared(&mut self) -> bool {
        std::mem::replace(&mut self.atlas_cleared, false)
    }

    pub fn drain_uploads(&mut self) -> Vec<AtlasUpload> {
        std::mem::take(&mut self.pending_uploads)
    }

    #[inline]
    fn ascii_slot(ch: char, bold: bool, italic: bool) -> Option<usize> {
        let cp = ch as u32;
        if (ASCII_START..ASCII_START + ASCII_COUNT as u32).contains(&cp) {
            let style = (usize::from(bold) << 1) | usize::from(italic);
            Some(style * ASCII_COUNT + (cp - ASCII_START) as usize)
        } else {
            None
        }
    }

    /// Look up or rasterize a single character (including procedural box-drawing & `symbol_map`).
    /// Printable ASCII hits a flat O(1) array with zero hashing; missing glyphs are cached as `None`.
    #[inline]
    pub fn get_or_rasterize(&mut self, key: GlyphKey) -> Option<CachedGlyph> {
        if key.ch == ' ' || key.ch.is_control() {
            return None;
        }

        if let Some(slot) = Self::ascii_slot(key.ch, key.bold, key.italic) {
            if let Some(cached) = self.ascii_cache[slot] {
                return cached;
            }
            let entry = self.rasterize_char(key);
            self.ascii_cache[slot] = Some(entry);
            return entry;
        }

        if let Some(&cached) = self.cache.get(&key) {
            return cached;
        }
        let entry = self.rasterize_char(key);
        self.cache.insert(key, entry);
        entry
    }

    fn rasterize_char(&mut self, key: GlyphKey) -> Option<CachedGlyph> {
        if self.box_drawing
            && boxdraw::is_box_drawing(key.ch)
            && let Some(rgba) = boxdraw::rasterize(key.ch, self.metrics.width, self.metrics.height)
        {
            return self.pack_into_atlas(
                rgba,
                self.metrics.width,
                self.metrics.height,
                0,
                self.metrics.baseline,
                false,
            );
        }

        let (face_idx, gid) = self.resolve_face_for_char(key.ch, key.bold, key.italic)?;
        let synthetic_bold = key.bold && !self.has_distinct_bold;
        self.get_or_rasterize_gid(face_idx, gid, synthetic_bold)
    }

    /// Shape a contiguous same-style run of terminal cells via `swash::shape` (cached by run
    /// contents), unlocking OpenType programming ligatures (`=>`, `!=`, `->`, `::`),
    /// combining marks, and multi-codepoint ZWJ emoji clusters.
    pub fn shape_run(
        &mut self,
        cell_texts: &[&str],
        cell_widths: &[u8],
        bold: bool,
        italic: bool,
    ) -> &[ShapedGlyph] {
        if cell_texts.is_empty() {
            return &[];
        }

        let mut full = String::with_capacity(cell_texts.len() * 2);
        for txt in cell_texts {
            if txt.is_empty() {
                full.push(' ');
            } else {
                full.push_str(txt);
            }
        }

        let run_key = ShapeRunKey {
            bold,
            italic,
            text: full,
            widths: cell_widths.to_vec(),
        };

        if self.run_cache.contains_key(&run_key) {
            return self.run_cache.get(&run_key).map_or(&[], Vec::as_slice);
        }

        let shaped = self.shape_run_uncached(&run_key.text, cell_texts, cell_widths, bold, italic);

        if self.run_cache.len() >= MAX_SHAPED_RUN_CACHE {
            self.run_cache.clear();
        }
        self.run_cache.insert(run_key.clone(), shaped);
        self.run_cache.get(&run_key).map_or(&[], Vec::as_slice)
    }

    fn shape_run_uncached(
        &mut self,
        full: &str,
        cell_texts: &[&str],
        cell_widths: &[u8],
        bold: bool,
        italic: bool,
    ) -> Vec<ShapedGlyph> {
        // Choose face for the run: check symbol_map for first char, else styled primary face.
        let first_ch = cell_texts
            .iter()
            .find_map(|s| s.chars().next())
            .unwrap_or(' ');
        let Some(face_idx) = self.resolve_face_idx_for_run(first_ch, bold, italic) else {
            return Vec::new();
        };

        // Verify the chosen face supports every base character in the run; if not,
        // fall back cleanly to per-cell shaping so fallback/emoji faces still render.
        let all_supported = {
            let Some(font) = self.faces[face_idx].as_font_ref() else {
                return Vec::new();
            };
            let cmap = font.charmap();
            cell_texts.iter().all(|s| {
                s.chars()
                    .next()
                    .is_none_or(|c| c == ' ' || c.is_control() || cmap.map(c) != 0)
            })
        };

        if !all_supported {
            return self.shape_cells_individually(cell_texts, cell_widths, bold, italic);
        }

        // Record each cell's byte offset in `full` -> cell column.
        let mut byte_to_col: Vec<(usize, u32)> = Vec::with_capacity(cell_texts.len());
        let mut byte_off: usize = 0;
        let mut col: u32 = 0;
        for (txt, &w) in cell_texts.iter().zip(cell_widths.iter()) {
            byte_to_col.push((byte_off, col));
            byte_off += if txt.is_empty() { 1 } else { txt.len() };
            col += w as u32;
        }

        let synthetic_bold = bold && !self.has_distinct_bold;
        let ligatures = self.ligatures;
        let px_size = self.px_size;
        let cell_w = self.metrics.width.max(1) as f32;

        // Collect shaped (gid, col_offset, x_off, y_off) before rasterizing to satisfy borrows.
        let mut raw_glyphs: Vec<(u16, f32, f32, f32)> = Vec::with_capacity(cell_texts.len());
        {
            let Some(font) = self.faces[face_idx].as_font_ref() else {
                return Vec::new();
            };
            let mut builder = self.shape_ctx.builder(font).size(px_size);
            if ligatures {
                builder = builder.features(&[("calt", 1u16), ("liga", 1u16), ("clig", 1u16)]);
            } else {
                builder = builder.features(&[("calt", 0u16), ("liga", 0u16), ("clig", 0u16)]);
            }
            let mut shaper = builder.build();
            shaper.add_str(full);
            shaper.shape_with(|cluster| {
                let byte_pos = cluster.source.start as usize;
                let start_col = match byte_to_col.binary_search_by_key(&byte_pos, |&(b, _)| b) {
                    Ok(i) => byte_to_col[i].1,
                    Err(i) => byte_to_col[i.saturating_sub(1)].1,
                };
                let mut pen_x = 0.0_f32;
                for g in cluster.glyphs {
                    if g.id != 0 {
                        raw_glyphs.push((g.id, start_col as f32 + pen_x / cell_w, g.x, -g.y));
                    }
                    pen_x += g.advance;
                }
            });
        }

        let mut out = Vec::with_capacity(raw_glyphs.len());
        for (gid, col_offset, x_offset, y_offset) in raw_glyphs {
            if let Some(glyph) = self.get_or_rasterize_gid(face_idx, gid, synthetic_bold) {
                out.push(ShapedGlyph {
                    glyph,
                    col_offset,
                    x_offset,
                    y_offset,
                });
            }
        }
        out
    }

    fn shape_cells_individually(
        &mut self,
        cell_texts: &[&str],
        cell_widths: &[u8],
        bold: bool,
        italic: bool,
    ) -> Vec<ShapedGlyph> {
        let mut out = Vec::new();
        let mut col: u32 = 0;
        let synthetic_bold = bold && !self.has_distinct_bold;
        let px_size = self.px_size;
        let cell_w = self.metrics.width.max(1) as f32;

        for (txt, &w) in cell_texts.iter().zip(cell_widths.iter()) {
            let Some(first_ch) = txt.chars().next() else {
                col += w as u32;
                continue;
            };
            if first_ch.is_control() || first_ch == ' ' {
                col += w as u32;
                continue;
            }

            if txt.chars().count() == 1 {
                if let Some(glyph) = self.get_or_rasterize(GlyphKey {
                    ch: first_ch,
                    bold,
                    italic,
                }) {
                    out.push(ShapedGlyph {
                        glyph,
                        col_offset: col as f32,
                        x_offset: 0.0,
                        y_offset: 0.0,
                    });
                }
            } else if let Some((face_idx, _)) = self.resolve_face_for_char(first_ch, bold, italic) {
                // Multi-codepoint grapheme cluster (combining mark or ZWJ emoji): shape it with swash.
                let mut raw: Vec<(u16, f32, f32, f32)> = Vec::new();
                if let Some(font) = self.faces[face_idx].as_font_ref() {
                    let mut shaper = self.shape_ctx.builder(font).size(px_size).build();
                    shaper.add_str(txt);
                    shaper.shape_with(|cluster| {
                        let mut pen_x = 0.0_f32;
                        for g in cluster.glyphs {
                            if g.id != 0 {
                                raw.push((g.id, col as f32 + pen_x / cell_w, g.x, -g.y));
                            }
                            pen_x += g.advance;
                        }
                    });
                }
                for (gid, col_offset, x_offset, y_offset) in raw {
                    if let Some(glyph) = self.get_or_rasterize_gid(face_idx, gid, synthetic_bold) {
                        out.push(ShapedGlyph {
                            glyph,
                            col_offset,
                            x_offset,
                            y_offset,
                        });
                    }
                }
            }
            col += w as u32;
        }
        out
    }

    fn get_or_rasterize_gid(
        &mut self,
        face_idx: usize,
        gid: u16,
        synthetic_bold: bool,
    ) -> Option<CachedGlyph> {
        let key = ShapedGlyphKey {
            face_idx,
            gid,
            synthetic_bold,
        };
        if let Some(&cached) = self.shaped_cache.get(&key) {
            return cached;
        }

        let embolden = (self.thicken + if synthetic_bold { 0.5 } else { 0.0 }) * self.scale_factor;
        let font = self.faces.get(face_idx)?.as_font_ref()?;
        let entry = render_glyph(
            &mut self.scale_ctx,
            font,
            gid,
            self.px_size,
            embolden,
            self.gamma,
        )
        .and_then(|(rgba, width, height, left, top, is_color)| {
            self.pack_into_atlas(rgba, width, height, left, top, is_color)
        });
        self.shaped_cache.insert(key, entry);
        entry
    }

    fn pack_into_atlas(
        &mut self,
        rgba: Vec<u8>,
        width: u32,
        height: u32,
        left: i32,
        top: i32,
        is_color: bool,
    ) -> Option<CachedGlyph> {
        if width == 0 || height == 0 || width >= ATLAS_SIZE || height >= ATLAS_SIZE {
            return None;
        }

        if self.shelf_x + width + 1 >= ATLAS_SIZE {
            self.shelf_x = 1;
            self.shelf_y += self.shelf_h + 1;
            self.shelf_h = 0;
        }
        if self.shelf_y + height + 1 >= ATLAS_SIZE {
            // Defer atlas wipe to the start of the next frame so glyphs already
            // emitted for this frame keep valid UV coordinates.
            self.needs_reset_before_frame = true;
            return None;
        }

        let x = self.shelf_x;
        let y = self.shelf_y;
        self.shelf_x += width + 1;
        self.shelf_h = self.shelf_h.max(height);

        self.pending_uploads.push(AtlasUpload {
            x,
            y,
            width,
            height,
            rgba,
        });

        Some(CachedGlyph {
            x,
            y,
            width,
            height,
            left,
            top,
            is_color,
        })
    }

    fn reset_atlas(&mut self) {
        self.ascii_cache = [None; ASCII_COUNT * 4];
        self.cache.clear();
        self.shaped_cache.clear();
        self.run_cache.clear();
        self.pending_uploads.clear();
        self.shelf_x = 1;
        self.shelf_y = 1;
        self.shelf_h = 0;
        self.atlas_cleared = true;
    }

    fn primary_idx(&self, bold: bool, italic: bool) -> Option<usize> {
        match (bold, italic) {
            (true, true) => self.bold_italic_idx.or(self.bold_idx).or(self.regular_idx),
            (true, false) => self.bold_idx.or(self.regular_idx),
            (false, true) => self.italic_idx.or(self.regular_idx),
            (false, false) => self.regular_idx,
        }
    }

    fn resolve_face_idx_for_run(&self, ch: char, bold: bool, italic: bool) -> Option<usize> {
        for sr in &self.symbol_rules {
            if sr.rule.contains(ch) {
                return Some(sr.face_idx);
            }
        }
        self.primary_idx(bold, italic)
    }

    fn resolve_face_for_char(&self, ch: char, bold: bool, italic: bool) -> Option<(usize, u16)> {
        // 1. User `symbol_map` Unicode-range overrides take highest priority.
        for sr in &self.symbol_rules {
            if sr.rule.contains(ch)
                && let Some(font) = self.faces[sr.face_idx].as_font_ref()
            {
                let gid = font.charmap().map(ch);
                if gid != 0 {
                    return Some((sr.face_idx, gid));
                }
            }
        }

        // 2. Primary styled face, then regular, then fallback chain.
        let primary = self.primary_idx(bold, italic);
        for idx in primary
            .into_iter()
            .chain(self.regular_idx)
            .chain(self.fallback_indices.iter().copied())
        {
            if let Some(font) = self.faces[idx].as_font_ref() {
                let gid = font.charmap().map(ch);
                if gid != 0 {
                    return Some((idx, gid));
                }
            }
        }
        None
    }

    fn load_face_idx(&mut self, family: &str, weight: Weight, style: Style) -> Option<usize> {
        let fam = match family.to_ascii_lowercase().as_str() {
            "monospace" => Family::Monospace,
            "sans-serif" | "sans" => Family::SansSerif,
            "serif" => Family::Serif,
            _ => Family::Name(family),
        };
        self.load_generic_idx(fam, weight, style)
    }

    fn load_monospace_idx(&mut self, weight: Weight, style: Style) -> Option<usize> {
        self.load_generic_idx(Family::Monospace, weight, style)
            .or_else(|| {
                let id = self
                    .db
                    .faces()
                    .find(|f| f.monospaced && f.weight == weight && f.style == style)
                    .or_else(|| self.db.faces().find(|f| f.monospaced))
                    .or_else(|| self.db.faces().next())?
                    .id;
                self.push_face_by_id(id)
            })
    }

    fn load_generic_idx(
        &mut self,
        family: Family<'_>,
        weight: Weight,
        style: Style,
    ) -> Option<usize> {
        let id = self.db.query(&Query {
            families: &[family],
            weight,
            stretch: Stretch::Normal,
            style,
        })?;
        self.push_face_by_id(id)
    }

    fn push_face_by_id(&mut self, id: fontdb::ID) -> Option<usize> {
        if let Some(pos) = self.faces.iter().position(|f| f.id == id) {
            return Some(pos);
        }
        let face_info = self.db.face(id)?;
        let index = face_info.index;
        let data = match &face_info.source {
            fontdb::Source::Binary(b) => Arc::new(b.as_ref().as_ref().to_vec()),
            fontdb::Source::File(path) => Arc::new(std::fs::read(path).ok()?),
            fontdb::Source::SharedFile(_, b) => Arc::new(b.as_ref().as_ref().to_vec()),
        };
        let idx = self.faces.len();
        self.faces.push(LoadedFace { id, data, index });
        Some(idx)
    }

    fn compute_metrics(&self, line_height: f32) -> CellMetrics {
        let Some(idx) = self.regular_idx else {
            return CellMetrics {
                width: (self.px_size * 0.6).round().max(4.0) as u32,
                height: (self.px_size * line_height).round().max(8.0) as u32,
                baseline: (self.px_size * 0.85).round() as i32,
            };
        };
        let Some(font) = self.faces[idx].as_font_ref() else {
            return CellMetrics {
                width: (self.px_size * 0.6).round().max(4.0) as u32,
                height: (self.px_size * line_height).round().max(8.0) as u32,
                baseline: (self.px_size * 0.85).round() as i32,
            };
        };

        let m = font.metrics(&[]).scale(self.px_size);
        let glyph_metrics = font.glyph_metrics(&[]).scale(self.px_size);
        let m_gid = font.charmap().map('0');
        let advance = if m_gid != 0 {
            glyph_metrics.advance_width(m_gid)
        } else {
            self.px_size * 0.6
        };

        let raw_h = (m.ascent + m.descent + m.leading).max(self.px_size);
        let cell_h = (raw_h * line_height).ceil().max(8.0) as u32;
        let cell_w = advance.round().max(4.0) as u32;
        let extra = (cell_h as f32 - (m.ascent + m.descent)) * 0.5;
        let baseline = (m.ascent + extra.max(0.0)).round() as i32;

        CellMetrics {
            width: cell_w,
            height: cell_h,
            baseline,
        }
    }
}

fn render_glyph(
    scale_ctx: &mut ScaleContext,
    font: FontRef<'_>,
    gid: u16,
    px_size: f32,
    embolden: f32,
    gamma: f32,
) -> Option<(Vec<u8>, u32, u32, i32, i32, bool)> {
    let mut scaler = scale_ctx.builder(font).size(px_size).hint(true).build();
    let mut renderer = Render::new(&[
        Source::ColorOutline(0),
        Source::ColorBitmap(StrikeWith::BestFit),
        Source::Outline,
    ]);
    renderer.format(Format::Alpha);
    if embolden > 0.0 {
        renderer.embolden(embolden);
    }
    let image = renderer.render(&mut scaler, gid)?;

    let w = image.placement.width;
    let h = image.placement.height;
    if w == 0 || h == 0 {
        return None;
    }

    let inv_gamma = if gamma > 0.0 && (gamma - 1.0).abs() > 0.01 {
        Some(1.0 / gamma)
    } else {
        None
    };
    let adjust_alpha = |a: u8| -> u8 {
        match inv_gamma {
            Some(ig) if a > 0 && a < 255 => (((a as f32 / 255.0).powf(ig)) * 255.0)
                .round()
                .clamp(0.0, 255.0) as u8,
            _ => a,
        }
    };

    let (rgba, is_color) = match image.content {
        swash::scale::image::Content::Color => (image.data, true),
        swash::scale::image::Content::Mask => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for a in image.data {
                out.extend_from_slice(&[255, 255, 255, adjust_alpha(a)]);
            }
            (out, false)
        }
        swash::scale::image::Content::SubpixelMask => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for &[r, g, b] in image.data.as_chunks::<3>().0 {
                let a = ((r as u16 + g as u16 + b as u16) / 3) as u8;
                out.extend_from_slice(&[255, 255, 255, adjust_alpha(a)]);
            }
            (out, false)
        }
    };

    Some((
        rgba,
        w,
        h,
        image.placement.left,
        image.placement.top,
        is_color,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_metrics_shapes_runs_and_rasterizes_ascii_and_boxdraw() {
        let cfg = FontConfig::default();
        let mut atlas = FontAtlas::new(&cfg, 1.0);
        let m = atlas.metrics();
        assert!(m.width >= 4 && m.height >= 8);

        if atlas.regular_idx.is_some() {
            let g = atlas
                .get_or_rasterize(GlyphKey {
                    ch: 'A',
                    bold: false,
                    italic: false,
                })
                .expect("should rasterize 'A'");
            assert!(g.width > 0 && g.height > 0);
            let thickened_sum: u64 = atlas
                .drain_uploads()
                .iter()
                .flat_map(|u| u.rgba.iter().skip(3).step_by(4))
                .map(|&a| a as u64)
                .sum();

            let raw_cfg = FontConfig {
                thicken: 0.0,
                gamma: 1.0,
                ..FontConfig::default()
            };
            let mut raw_atlas = FontAtlas::new(&raw_cfg, 1.0);
            let _ = raw_atlas.get_or_rasterize(GlyphKey {
                ch: 'A',
                bold: false,
                italic: false,
            });
            let raw_sum: u64 = raw_atlas
                .drain_uploads()
                .iter()
                .flat_map(|u| u.rgba.iter().skip(3).step_by(4))
                .map(|&a| a as u64)
                .sum();
            assert!(
                thickened_sum > raw_sum,
                "expected thickened/gamma ink ({thickened_sum}) > raw ({raw_sum})"
            );

            // Shape a multi-character run (e.g. `=> !=`) via swash::shape and verify cache hit.
            let len1 = atlas
                .shape_run(&["=", ">", " ", "!", "="], &[1, 1, 1, 1, 1], false, false)
                .len();
            let len2 = atlas
                .shape_run(&["=", ">", " ", "!", "="], &[1, 1, 1, 1, 1], false, false)
                .len();
            assert!(len1 > 0 && len1 == len2);
            assert!(!atlas.run_cache.is_empty());
        }

        // Procedural box-drawing fills exact cell bounds.
        let bx = atlas
            .get_or_rasterize(GlyphKey {
                ch: '╔',
                bold: false,
                italic: false,
            })
            .expect("box drawing must rasterize");
        assert_eq!(bx.width, m.width);
        assert_eq!(bx.height, m.height);
        assert_eq!(bx.left, 0);
        assert_eq!(bx.top, m.baseline);
    }

    #[test]
    fn parses_symbol_map_ranges() {
        let r = SymbolMapRule::parse_range("U+E000-U+F8FF", "Nerd".into()).unwrap();
        assert!(r.contains('\u{E0A0}'));
        assert!(!r.contains('A'));
        let single = SymbolMapRule::parse_range("U+2192", "Math".into()).unwrap();
        assert!(single.contains('→'));
    }
}
