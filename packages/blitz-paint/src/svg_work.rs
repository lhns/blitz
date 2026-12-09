//! A bound on the paint work one SVG draw emits (embedded-browser patch).
//!
//! What anyrender_svg emits for a usvg tree is not what the tree holds: a clip path or mask
//! is drawn again for every element that uses it, text in a clip path as glyph outlines, and a
//! stroke's dashes are expanded by the renderer (0.0001 user units of period over 1000 units
//! is ten million dashes). So the draw is counted where it is emitted, between
//! anyrender_svg and the scene: path segments (dashes expanded), layers (clip, mask, filter,
//! opacity) and glyphs. Past the limit nothing more is emitted, and the caller covers the
//! image with the placeholder.

use anyrender::{
    AntiAliasing, BoxShadowKind, Filter, Glyph, MaskMode, NonUniformRoundedRect, NormalizedCoord,
    PaintRef, PaintScene, RenderContext,
};
use anyrender_svg::usvg;
use kurbo::{Affine, PathEl, Shape, Stroke, Vec2};
use peniko::{BlendMode, Color, Fill, FontData, StyleRef};
use std::sync::Arc;

/// Work units: one path segment as emitted.
pub(crate) type Work = u64;
/// A layer (clip, mask, opacity, blend): its pixels while it is open.
const LAYER: Work = 2048;
/// A layer with a filter: its pixels, and the filter's passes over them.
const FILTER_LAYER: Work = 16 * 1024;
/// A glyph: its outline's segments.
const GLYPH: Work = 64;
/// The shortest dash period drawn, in device pixels: a shorter one is lengthened to it
/// before the renderer expands it (shorter dashes are not visible apart anyway).
const MIN_DASH_PERIOD: f64 = 1.0;

/// The most work one SVG draw may emit.
pub(crate) const DRAW_WORK: Work = 200_000;
/// The most work the SVG draws of one paint call (a band) may emit together.
pub(crate) const BAND_WORK: Work = 400_000;

/// What a tree's draw emitted at a scale: its work, or `None` past `DRAW_WORK`.
type Known = Option<Work>;

thread_local! {
    /// Recent draws, so a tree over its limit is not traversed again in every band (and one
    /// within it is placed against the band's work before it is drawn).
    static DRAWS: std::cell::RefCell<Vec<(std::sync::Weak<usvg::Tree>, u64, Known)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// What drawing `tree` at `scale` emitted before, if it was drawn.
pub(crate) fn known(tree: &Arc<usvg::Tree>, scale: f64) -> Option<Known> {
    DRAWS.with_borrow(|draws| {
        draws
            .iter()
            .find(|(t, s, _)| *s == scale.to_bits() && std::ptr::eq(t.as_ptr(), Arc::as_ptr(tree)))
            .map(|&(_, _, k)| k)
    })
}

/// Remembers what drawing `tree` at `scale` emitted.
pub(crate) fn remember(tree: &Arc<usvg::Tree>, scale: f64, known: Known) {
    DRAWS.with_borrow_mut(|draws| {
        draws.retain(|(t, _, _)| t.strong_count() > 0);
        if draws.len() >= 256 {
            draws.remove(0);
        }
        draws.push((Arc::downgrade(tree), scale.to_bits(), known));
    })
}

/// How much a transform scales lengths (the geometric mean of its axes).
pub(crate) fn transform_scale(transform: Affine) -> f64 {
    scale(transform)
}

/// A scene that counts what is emitted into it and drops everything past `limit`.
pub(crate) struct Bounded<'s, S: PaintScene> {
    inner: &'s mut S,
    pub(crate) work: Work,
    limit: Work,
    /// Layers pushed and not popped while over the limit: their pops are dropped too.
    dropped_layers: usize,
}

impl<'s, S: PaintScene> Bounded<'s, S> {
    pub(crate) fn new(inner: &'s mut S, limit: Work) -> Self {
        Self {
            inner,
            work: 0,
            limit,
            dropped_layers: 0,
        }
    }

    /// Whether the draw went past its limit.
    pub(crate) fn exceeded(&self) -> bool {
        self.work > self.limit
    }

    /// Charges `work`; whether it may still be emitted.
    fn charge(&mut self, work: Work) -> bool {
        if self.exceeded() {
            return false;
        }
        self.work = self.work.saturating_add(work);
        !self.exceeded()
    }
}

/// How much a transform scales lengths (the geometric mean of its axes).
fn scale(transform: Affine) -> f64 {
    transform.determinant().abs().sqrt()
}

/// Segments of `shape`.
fn segments(shape: &impl Shape) -> Work {
    shape
        .path_elements(0.1)
        .filter(|el| !matches!(el, PathEl::MoveTo(_)))
        .count() as Work
}

/// `style` with its dash period at least `MIN_DASH_PERIOD` device pixels, and the segments
/// the renderer expands its stroke of `shape` to.
fn dashed(style: &Stroke, transform: Affine, shape: &impl Shape) -> (Option<Stroke>, Work) {
    let base = 2 * segments(shape) + 2;
    if style.dash_pattern.is_empty() {
        return (None, base);
    }
    let pattern: f64 = style.dash_pattern.iter().map(|d| d.abs()).sum();
    let period = if style.dash_pattern.len() % 2 == 1 {
        2.0 * pattern
    } else {
        pattern
    };
    let device = period * scale(transform);
    let mut adjusted = None;
    let device = if device < MIN_DASH_PERIOD {
        if device.is_nan() || device <= 0.0 {
            // No period (or not a number): drawn solid.
            let mut s = style.clone();
            s.dash_pattern.clear();
            return (Some(s), base);
        }
        let k = MIN_DASH_PERIOD / device;
        let mut s = style.clone();
        for d in s.dash_pattern.iter_mut() {
            *d *= k;
        }
        s.dash_offset *= k;
        adjusted = Some(s);
        MIN_DASH_PERIOD
    } else {
        device
    };
    let length: f64 = shape
        .path_segments(0.1)
        .map(|s| kurbo::ParamCurveArclen::arclen(&s, 0.5))
        .sum();
    let dashes = (length * scale(transform) / device).ceil();
    let dashes = if dashes.is_finite() {
        dashes as Work
    } else {
        Work::MAX
    };
    (
        adjusted,
        base.saturating_add(dashes.saturating_mul(style.dash_pattern.len() as Work)),
    )
}

impl<S: PaintScene> RenderContext for Bounded<'_, S> {
    fn try_register_custom_resource(
        &mut self,
        resource: Box<dyn std::any::Any>,
    ) -> Result<anyrender::ResourceId, anyrender::RegisterResourceError> {
        self.inner.try_register_custom_resource(resource)
    }

    fn unregister_resource(&mut self, resource_id: anyrender::ResourceId) {
        self.inner.unregister_resource(resource_id)
    }

    fn renderer_specific_context(&self) -> Option<Box<dyn std::any::Any>> {
        self.inner.renderer_specific_context()
    }
}

impl<S: PaintScene> PaintScene for Bounded<'_, S> {
    fn reset(&mut self) {
        self.inner.reset()
    }

    fn push_layer(
        &mut self,
        fill: Fill,
        blend: impl Into<BlendMode>,
        alpha: f32,
        transform: Affine,
        clip: &impl Shape,
        filter: Option<Arc<Filter>>,
        backdrop_filter: Option<Arc<Filter>>,
    ) {
        let work = if filter.is_some() || backdrop_filter.is_some() {
            FILTER_LAYER
        } else {
            LAYER
        };
        if self.dropped_layers > 0 || self.exceeded() || !self.charge(work + segments(clip)) {
            self.dropped_layers += 1;
            return;
        }
        self.inner
            .push_layer(fill, blend, alpha, transform, clip, filter, backdrop_filter)
    }

    fn push_clip_layer(&mut self, fill: Fill, transform: Affine, clip: &impl Shape) {
        if self.dropped_layers > 0 || self.exceeded() || !self.charge(LAYER + segments(clip)) {
            self.dropped_layers += 1;
            return;
        }
        self.inner.push_clip_layer(fill, transform, clip)
    }

    fn push_mask_layer(
        &mut self,
        fill: Fill,
        mode: MaskMode,
        transform: Affine,
        clip: &impl Shape,
    ) {
        if self.dropped_layers > 0 || self.exceeded() || !self.charge(LAYER + segments(clip)) {
            self.dropped_layers += 1;
            return;
        }
        self.inner.push_mask_layer(fill, mode, transform, clip)
    }

    fn pop_layer(&mut self) {
        if self.dropped_layers > 0 {
            self.dropped_layers -= 1;
            return;
        }
        self.inner.pop_layer()
    }

    fn stroke<'a>(
        &mut self,
        style: &Stroke,
        transform: Affine,
        brush: impl Into<PaintRef<'a>>,
        brush_transform: Option<Affine>,
        shape: &impl Shape,
        anti_aliasing: AntiAliasing,
    ) {
        if self.exceeded() {
            return;
        }
        let (adjusted, work) = dashed(style, transform, shape);
        if !self.charge(work) {
            return;
        }
        let style = adjusted.as_ref().unwrap_or(style);
        self.inner.stroke(
            style,
            transform,
            brush,
            brush_transform,
            shape,
            anti_aliasing,
        )
    }

    fn fill<'a>(
        &mut self,
        style: Fill,
        transform: Affine,
        brush: impl Into<PaintRef<'a>>,
        brush_transform: Option<Affine>,
        shape: &impl Shape,
        anti_aliasing: AntiAliasing,
    ) {
        if self.exceeded() || !self.charge(segments(shape) + 1) {
            return;
        }
        self.inner.fill(
            style,
            transform,
            brush,
            brush_transform,
            shape,
            anti_aliasing,
        )
    }

    fn draw_glyphs<'a, 's: 'a>(
        &'s mut self,
        font: &'a FontData,
        font_size: f32,
        hint: bool,
        normalized_coords: &'a [NormalizedCoord],
        embolden: Vec2,
        style: impl Into<StyleRef<'a>>,
        brush: impl Into<PaintRef<'a>>,
        brush_alpha: f32,
        transform: Affine,
        glyph_transform: Option<Affine>,
        glyphs: impl Iterator<Item = Glyph> + Clone,
        anti_aliasing: AntiAliasing,
    ) {
        let n = glyphs.clone().count() as Work;
        if self.exceeded() || !self.charge(GLYPH.saturating_mul(n)) {
            return;
        }
        self.inner.draw_glyphs(
            font,
            font_size,
            hint,
            normalized_coords,
            embolden,
            style,
            brush,
            brush_alpha,
            transform,
            glyph_transform,
            glyphs,
            anti_aliasing,
        )
    }

    fn draw_box_shadow(
        &mut self,
        transform: Affine,
        box_shape: &NonUniformRoundedRect,
        offset: Vec2,
        spread: f64,
        std_dev: f64,
        color: Color,
        kind: BoxShadowKind,
    ) {
        if self.exceeded() || !self.charge(FILTER_LAYER) {
            return;
        }
        self.inner
            .draw_box_shadow(transform, box_shape, offset, spread, std_dev, color, kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyrender::Scene;
    use kurbo::Line;

    #[test]
    fn a_tiny_dash_period_is_lengthened_and_counted() {
        let line = Line::new((0.0, 0.0), (1000.0, 0.0));
        let mut stroke = Stroke::new(2.0);
        stroke.dash_pattern.push(0.0001);
        let (adjusted, work) = dashed(&stroke, Affine::IDENTITY, &line);
        let adjusted = adjusted.unwrap();
        assert!((adjusted.dash_pattern[0] - 0.5).abs() < 1e-9);
        // 1000 px at a 1 px period.
        assert!((1000..2000).contains(&work), "{work}");
        // Past the limit nothing is emitted.
        let mut scene = Scene::new();
        let mut bounded = Bounded::new(&mut scene, 100);
        bounded.stroke(
            &stroke,
            Affine::IDENTITY,
            Color::BLACK,
            None,
            &line,
            AntiAliasing::Enabled,
        );
        assert!(bounded.exceeded());
    }

    #[test]
    fn layers_past_the_limit_are_dropped_with_their_pops() {
        let mut scene = Scene::new();
        let rect = kurbo::Rect::new(0.0, 0.0, 9.0, 9.0);
        let mut bounded = Bounded::new(&mut scene, LAYER + 10);
        bounded.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &rect);
        bounded.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &rect);
        bounded.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::BLACK,
            None,
            &rect,
            AntiAliasing::Enabled,
        );
        bounded.pop_layer();
        bounded.pop_layer();
        assert!(bounded.exceeded());
        assert_eq!(bounded.dropped_layers, 0);
    }
}
