use std::collections::HashMap;
use std::sync::Arc;

use fontdb::{Database, Family, Query, Stretch, Style, Weight};
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::zeno::Format;
use swash::FontRef;

use crate::boxdraw;
use crate::config::FontConfig;

pub const ATLAS_SIZE: u32 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    pub ch: char,
    pub bold: bool,
    pub italic: bool,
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

/// Pure-Rust font loader + glyph rasterizer + dynamic RGBA8 shelf atlas (`fontdb` + `swash`).
pub struct FontAtlas {
    db: Database,
    scale_ctx: ScaleContext,
    regular: Option<LoadedFace>,
    bold: Option<LoadedFace>,
    italic: Option<LoadedFace>,
    bold_italic: Option<LoadedFace>,
    has_distinct_bold: bool,
    fallbacks: Vec<LoadedFace>,
    px_size: f32,
    scale_factor: f32,
    thicken: f32,
    gamma: f32,
    box_drawing: bool,
    metrics: CellMetrics,
    cache: HashMap<GlyphKey, CachedGlyph>,
    pending_uploads: Vec<AtlasUpload>,
    atlas_cleared: bool,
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
            regular: None,
            bold: None,
            italic: None,
            bold_italic: None,
            has_distinct_bold: false,
            fallbacks: Vec::new(),
            px_size: 16.0,
            scale_factor: 1.0,
            thicken: cfg.thicken,
            gamma: cfg.gamma,
            box_drawing: cfg.box_drawing,
            metrics: CellMetrics {
                width: 9,
                height: 18,
                baseline: 14,
            },
            cache: HashMap::new(),
            pending_uploads: Vec::new(),
            atlas_cleared: true,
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
        // Convert CSS/point size (96 DPI standard: 1pt = 4/3 px) scaled by Wayland scale factor.
        self.px_size = (cfg.size * (96.0 / 72.0) * self.scale_factor).clamp(6.0, 192.0);

        self.regular = self.load_face(&cfg.family, Weight::NORMAL, Style::Normal)
            .or_else(|| self.load_monospace(Weight::NORMAL, Style::Normal));
        self.bold = self.load_face(&cfg.family, Weight::BOLD, Style::Normal)
            .or_else(|| self.load_monospace(Weight::BOLD, Style::Normal));
        self.italic = self.load_face(&cfg.family, Weight::NORMAL, Style::Italic)
            .or_else(|| self.load_monospace(Weight::NORMAL, Style::Italic));
        self.bold_italic = self.load_face(&cfg.family, Weight::BOLD, Style::Italic)
            .or_else(|| self.load_monospace(Weight::BOLD, Style::Italic));
        self.has_distinct_bold = match (&self.regular, &self.bold) {
            (Some(r), Some(b)) => r.id != b.id,
            _ => false,
        };

        self.fallbacks.clear();
        for fb in &cfg.fallback {
            if let Some(face) = self.load_face(fb, Weight::NORMAL, Style::Normal) {
                self.fallbacks.push(face);
            }
        }
        // Always append generic monospace + sans-serif fallbacks for coverage.
        if let Some(face) = self.load_monospace(Weight::NORMAL, Style::Normal) {
            self.fallbacks.push(face);
        }
        if let Some(face) = self.load_generic(Family::SansSerif, Weight::NORMAL, Style::Normal) {
            self.fallbacks.push(face);
        }

        self.metrics = self.compute_metrics(cfg.line_height);
        self.reset_atlas();
    }

    pub fn metrics(&self) -> CellMetrics {
        self.metrics
    }

    pub fn take_atlas_cleared(&mut self) -> bool {
        std::mem::replace(&mut self.atlas_cleared, false)
    }

    pub fn drain_uploads(&mut self) -> Vec<AtlasUpload> {
        std::mem::take(&mut self.pending_uploads)
    }

    /// Look up or rasterize a glyph into the atlas.
    pub fn get_or_rasterize(&mut self, key: GlyphKey) -> Option<CachedGlyph> {
        if let Some(&cached) = self.cache.get(&key) {
            return Some(cached);
        }
        if key.ch.is_control() || key.ch == ' ' {
            return None;
        }

        let (rgba, width, height, left, top, is_color) = self.rasterize_char(key)?;
        if width == 0 || height == 0 || width >= ATLAS_SIZE || height >= ATLAS_SIZE {
            return None;
        }

        // Shelf pack with 1px padding to prevent texture bleeding.
        if self.shelf_x + width + 1 >= ATLAS_SIZE {
            self.shelf_x = 1;
            self.shelf_y += self.shelf_h + 1;
            self.shelf_h = 0;
        }
        if self.shelf_y + height + 1 >= ATLAS_SIZE {
            // Atlas full: reset and re-pack cleanly.
            self.reset_atlas();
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

        let entry = CachedGlyph {
            x,
            y,
            width,
            height,
            left,
            top,
            is_color,
        };
        self.cache.insert(key, entry);
        Some(entry)
    }

    fn reset_atlas(&mut self) {
        self.cache.clear();
        self.pending_uploads.clear();
        self.shelf_x = 1;
        self.shelf_y = 1;
        self.shelf_h = 0;
        self.atlas_cleared = true;
    }

    fn load_face(&self, family: &str, weight: Weight, style: Style) -> Option<LoadedFace> {
        let fam = match family.to_ascii_lowercase().as_str() {
            "monospace" => Family::Monospace,
            "sans-serif" | "sans" => Family::SansSerif,
            "serif" => Family::Serif,
            _ => Family::Name(family),
        };
        self.load_generic(fam, weight, style)
    }

    fn load_monospace(&self, weight: Weight, style: Style) -> Option<LoadedFace> {
        self.load_generic(Family::Monospace, weight, style)
            .or_else(|| {
                // If system has no generic monospace alias, grab any monospaced face in fontdb.
                let id = self
                    .db
                    .faces()
                    .find(|f| f.monospaced && f.weight == weight && f.style == style)
                    .or_else(|| self.db.faces().find(|f| f.monospaced))
                    .or_else(|| self.db.faces().next())?
                    .id;
                self.load_by_id(id)
            })
    }

    fn load_generic(&self, family: Family<'_>, weight: Weight, style: Style) -> Option<LoadedFace> {
        let id = self.db.query(&Query {
            families: &[family],
            weight,
            stretch: Stretch::Normal,
            style,
        })?;
        self.load_by_id(id)
    }

    fn load_by_id(&self, id: fontdb::ID) -> Option<LoadedFace> {
        let face_info = self.db.face(id)?;
        let index = face_info.index;
        let data = match &face_info.source {
            fontdb::Source::Binary(b) => Arc::new(b.as_ref().as_ref().to_vec()),
            fontdb::Source::File(path) => Arc::new(std::fs::read(path).ok()?),
            fontdb::Source::SharedFile(_, b) => Arc::new(b.as_ref().as_ref().to_vec()),
        };
        Some(LoadedFace { id, data, index })
    }

    fn compute_metrics(&self, line_height: f32) -> CellMetrics {
        let Some(face) = self.regular.as_ref() else {
            return CellMetrics {
                width: (self.px_size * 0.6).round().max(4.0) as u32,
                height: (self.px_size * line_height).round().max(8.0) as u32,
                baseline: (self.px_size * 0.85).round() as i32,
            };
        };
        let Some(font) = face.as_font_ref() else {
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

    fn rasterize_char(&mut self, key: GlyphKey) -> Option<(Vec<u8>, u32, u32, i32, i32, bool)> {
        // Render box-drawing, block elements, and Powerline glyphs procedurally at exact
        // integer cell bounds so borders connect seamlessly with zero gaps.
        if self.box_drawing
            && boxdraw::is_box_drawing(key.ch)
            && let Some(rgba) = boxdraw::rasterize(key.ch, self.metrics.width, self.metrics.height)
        {
            return Some((
                rgba,
                self.metrics.width,
                self.metrics.height,
                0,
                self.metrics.baseline,
                false,
            ));
        }

        let primary = match (key.bold, key.italic) {
            (true, true) => self
                .bold_italic
                .as_ref()
                .or(self.bold.as_ref())
                .or(self.regular.as_ref()),
            (true, false) => self.bold.as_ref().or(self.regular.as_ref()),
            (false, true) => self.italic.as_ref().or(self.regular.as_ref()),
            (false, false) => self.regular.as_ref(),
        };

        let synthetic_bold = key.bold && !self.has_distinct_bold;
        let embolden = (self.thicken + if synthetic_bold { 0.5 } else { 0.0 }) * self.scale_factor;

        // Try primary styled face first, then regular, then fallback chain.
        let candidates = primary
            .into_iter()
            .chain(self.regular.as_ref())
            .chain(self.fallbacks.iter());

        for face in candidates {
            let Some(font) = face.as_font_ref() else {
                continue;
            };
            let gid = font.charmap().map(key.ch);
            if gid == 0 {
                continue;
            }
            if let Some(res) = render_glyph(
                &mut self.scale_ctx,
                font,
                gid,
                self.px_size,
                embolden,
                self.gamma,
            ) {
                return Some(res);
            }
        }
        None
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
            Some(ig) if a > 0 && a < 255 => {
                (((a as f32 / 255.0).powf(ig)) * 255.0).round().clamp(0.0, 255.0) as u8
            }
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

    Some((rgba, w, h, image.placement.left, image.placement.top, is_color))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_metrics_and_rasterizes_ascii() {
        let cfg = FontConfig::default();
        let mut atlas = FontAtlas::new(&cfg, 1.0);
        let m = atlas.metrics();
        assert!(m.width >= 4 && m.height >= 8);

        // If the host has at least one system font, rasterizing 'A' must produce pixels
        // and thickening + gamma should increase total ink coverage over raw outlines.
        if atlas.regular.is_some() {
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
}
