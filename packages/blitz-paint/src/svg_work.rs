//! A bound on the paint work one SVG draw emits (embedded-browser patch).
//!
//! What anyrender_svg emits for a usvg tree is not what the tree holds: a clip path or mask
//! is drawn again for every element that uses it, text in a clip path as glyph outlines, and a
//! stroke's dashes are expanded by the renderer (0.0001 user units of period over 1000 units
//! is ten million dashes). So the draw is counted where it is emitted, between
//! anyrender_svg and the scene: path segments (dashes expanded), layers (clip, mask, filter,
//! opacity) and glyphs, and the area fills and layers cover in the band, which is what the
//! renderer's time follows. Past the limit nothing more is emitted, the walk stops
//! (`anyrender_svg::render_svg_tree_until`), and the caller covers the image with the
//! placeholder. A wall-clock deadline per band backs the weights up.

use anyrender::{
    AntiAliasing, BoxShadowKind, Filter, Glyph, MaskMode, NonUniformRoundedRect, NormalizedCoord,
    PaintRef, PaintScene, RenderContext,
};
use anyrender_svg::usvg;
use kurbo::{Affine, PathEl, Rect, Shape, Stroke, Vec2};
use peniko::{BlendMode, Color, Fill, FontData, StyleRef};
use std::sync::Arc;

/// Work units: one path segment as emitted.
pub(crate) type Work = u64;
/// A layer (clip, mask, opacity, blend), besides its area: opening and compositing it.
const LAYER: Work = 2048;
/// A layer with a filter, besides its area.
const FILTER_LAYER: Work = 16 * 1024;
/// Device pixels a fill or stroke covers in the band, per unit of work (a band of 400,000
/// units is then about 13 M pixels of coverage, some milliseconds of rasterizing).
const FILL_PX: f64 = 32.0;
/// Device pixels a layer covers in the band, per unit: composited when it closes.
const LAYER_PX: f64 = 16.0;
/// Device pixels a filtered layer covers in the band, per unit: each filter pass reads it.
const FILTER_PX: f64 = 2.0;
/// A glyph: its outline's segments.
const GLYPH: Work = 64;
/// A stroked segment: the renderer expands it into an outline and its tiles (a 70,000
/// segment path stroked held about 690 B a segment while painting).
const STROKE_SEGMENT: Work = 14;
/// A filled segment: its tiles.
const FILL_SEGMENT: Work = 2;
/// The shortest dash period drawn, in device pixels: a shorter one is lengthened to it
/// before the renderer expands it (shorter dashes are not visible apart anyway).
const MIN_DASH_PERIOD: f64 = 1.0;

/// The most work one SVG draw may emit.
pub(crate) const DRAW_WORK: Work = 200_000;
/// The most work the SVG draws of one paint call (a band) may emit together.
pub(crate) const BAND_WORK: Work = 400_000;
/// The most time the SVG draws of one frame (all its paint calls) may take.
pub(crate) const FRAME_TIME: std::time::Duration = if cfg!(debug_assertions) {
    std::time::Duration::from_secs(3)
} else {
    std::time::Duration::from_millis(150)
};
/// The most time the SVG draws of one paint call may take, whatever the weights say (debug
/// builds are many times slower).
pub(crate) const BAND_TIME: std::time::Duration = if cfg!(debug_assertions) {
    std::time::Duration::from_secs(1)
} else {
    std::time::Duration::from_millis(50)
};

/// What a tree's draw at a scale is known to emit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Known {
    /// All of it: this much.
    Done(Work),
    /// Cut short by what the band had left: at least this much.
    AtLeast(Work),
    /// Past `DRAW_WORK`, or past the band's time: the placeholder.
    Over,
}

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
            .find(|(t, s, _)| {
                (*s == scale.to_bits() || *s == ANY_SCALE)
                    && std::ptr::eq(t.as_ptr(), Arc::as_ptr(tree))
            })
            .map(|&(_, _, k)| k)
    })
}

/// Stands for every scale: a tree that ran out of time is over at all of them.
const ANY_SCALE: u64 = u64::MAX;

/// Remembers that `tree` ran out of time: the placeholder at every scale from now on.
pub(crate) fn remember_timed_out(tree: &Arc<usvg::Tree>) {
    // What was known at single scales no longer counts.
    DRAWS.with_borrow_mut(|draws| {
        draws.retain(|(t, _, _)| !std::ptr::eq(t.as_ptr(), Arc::as_ptr(tree)))
    });
    remember(tree, f64::from_bits(ANY_SCALE), Known::Over);
}

/// Remembers what drawing `tree` at `scale` emitted.
pub(crate) fn remember(tree: &Arc<usvg::Tree>, scale: f64, known: Known) {
    DRAWS.with_borrow_mut(|draws| {
        draws.retain(|(t, s, _)| {
            t.strong_count() > 0
                && !(*s == scale.to_bits() && std::ptr::eq(t.as_ptr(), Arc::as_ptr(tree)))
        });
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
    /// The band painted, in scene coordinates: area outside it costs nothing.
    band: Rect,
    /// Past it, nothing more is emitted.
    deadline: Option<std::time::Instant>,
    pub(crate) timed_out: bool,
    /// A path too large for what is left was met (`should_stop_at`).
    oversize: std::cell::Cell<bool>,
    /// Layers pushed and not popped while over the limit: their pops are dropped too.
    dropped_layers: usize,
}

impl<'s, S: PaintScene> Bounded<'s, S> {
    pub(crate) fn new(
        inner: &'s mut S,
        limit: Work,
        band: Rect,
        deadline: Option<std::time::Instant>,
    ) -> Self {
        Self {
            inner,
            work: 0,
            limit,
            band,
            deadline,
            timed_out: false,
            oversize: std::cell::Cell::new(false),
            dropped_layers: 0,
        }
    }

    /// Whether the draw went past its limit or its deadline.
    pub(crate) fn exceeded(&self) -> bool {
        self.work > self.limit || self.timed_out || self.oversize.get()
    }

    /// Whether the walk should stop before `node`: past the limit or the deadline, or a path
    /// whose segments alone would take it past the limit (stopped before it is converted).
    pub(crate) fn should_stop_at(&self, node: &usvg::Node) -> bool {
        if self.should_stop() {
            return true;
        }
        if let usvg::Node::Path(path) = node
            && path.is_visible()
        {
            let segments = path.data().len() as Work;
            let per = path.fill().map_or(0, |_| FILL_SEGMENT)
                + path.stroke().map_or(0, |_| STROKE_SEGMENT);
            if self.work.saturating_add(per.saturating_mul(segments)) > self.limit {
                self.oversize.set(true);
                return true;
            }
        }
        false
    }

    /// Whether the walk should stop (checked before each node).
    pub(crate) fn should_stop(&self) -> bool {
        self.exceeded()
            || self
                .deadline
                .is_some_and(|d| std::time::Instant::now() >= d)
    }

    /// Charges `work`; whether it may still be emitted.
    fn charge(&mut self, work: Work) -> bool {
        if self.exceeded() {
            return false;
        }
        if self
            .deadline
            .is_some_and(|d| std::time::Instant::now() >= d)
        {
            self.timed_out = true;
            return false;
        }
        self.work = self.work.saturating_add(work);
        !self.exceeded()
    }

    /// Work for the pixels a stroke covers in the band: its length times its width (each
    /// segment is rasterized, overlapping or not), in the share of its bounds in the band.
    fn stroke_area(&self, style: &Stroke, shape: &impl Shape, transform: Affine) -> Work {
        let grow = style.width / 2.0 + 1.0;
        let bounds = transform.transform_rect_bbox(shape.bounding_box().inflate(grow, grow));
        let inside = bounds.intersect(self.band);
        let share = if bounds.area() > 0.0 {
            (inside.width().max(0.0) * inside.height().max(0.0) / bounds.area()).min(1.0)
        } else {
            0.0
        };
        if share == 0.0 {
            return 0;
        }
        let length: f64 = shape
            .path_segments(0.1)
            .map(|s| kurbo::ParamCurveArclen::arclen(&s, 0.5))
            .sum();
        let s = scale(transform);
        let px = length * s * (style.width * s + 2.0) * share;
        let units = (px / FILL_PX).ceil();
        if units.is_finite() {
            units as Work
        } else {
            Work::MAX
        }
    }

    /// Work for `px_per_unit` pixels of `shape`'s device bounds (grown by `grow`) in the band.
    fn area(&self, shape: &impl Shape, transform: Affine, grow: f64, px_per_unit: f64) -> Work {
        let bounds = transform
            .transform_rect_bbox(shape.bounding_box().inflate(grow, grow))
            .intersect(self.band);
        let px = bounds.width().max(0.0) * bounds.height().max(0.0);
        let units = (px / px_per_unit).ceil();
        if units.is_finite() {
            units as Work
        } else {
            Work::MAX
        }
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
    let base = STROKE_SEGMENT * segments(shape) + 2;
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
            FILTER_LAYER + self.area(clip, transform, 0.0, FILTER_PX)
        } else {
            LAYER + self.area(clip, transform, 0.0, LAYER_PX)
        };
        if self.dropped_layers > 0 || self.exceeded() || !self.charge(work + segments(clip)) {
            self.dropped_layers += 1;
            return;
        }
        self.inner
            .push_layer(fill, blend, alpha, transform, clip, filter, backdrop_filter)
    }

    fn push_clip_layer(&mut self, fill: Fill, transform: Affine, clip: &impl Shape) {
        if self.dropped_layers > 0
            || self.exceeded()
            || !self.charge(LAYER + self.area(clip, transform, 0.0, LAYER_PX) + segments(clip))
        {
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
        if self.dropped_layers > 0
            || self.exceeded()
            || !self.charge(LAYER + self.area(clip, transform, 0.0, LAYER_PX) + segments(clip))
        {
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
        let area = self.stroke_area(style, shape, transform);
        if !self.charge(work.saturating_add(area)) {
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
        if self.exceeded()
            || !self.charge(
                FILL_SEGMENT * segments(shape) + 1 + self.area(shape, transform, 0.0, FILL_PX),
            )
        {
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
        let mut bounded = Bounded::new(&mut scene, 100, Rect::new(0.0, 0.0, 1000.0, 1000.0), None);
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
        let mut bounded = Bounded::new(&mut scene, LAYER + 10, Rect::new(0.0, 0.0, 9.0, 9.0), None);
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

    #[test]
    fn fills_and_layers_are_counted_by_their_area_in_the_band() {
        let mut scene = Scene::new();
        let band = Rect::new(0.0, 0.0, 1024.0, 32.0);
        let big = Rect::new(0.0, 0.0, 1024.0, 600.0);
        let mut bounded = Bounded::new(&mut scene, Work::MAX, band, None);
        bounded.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::BLACK,
            None,
            &big,
            AntiAliasing::Enabled,
        );
        // Only the band's 1024 x 32 pixels count.
        let fill = bounded.work;
        assert!((1024..1100).contains(&fill), "{fill}");
        bounded.push_layer(
            Fill::NonZero,
            BlendMode::default(),
            0.5,
            Affine::IDENTITY,
            &big,
            None,
            None,
        );
        bounded.pop_layer();
        assert!(bounded.work - fill >= LAYER + 2048);
    }

    #[test]
    fn a_draw_stops_at_its_deadline() {
        let mut scene = Scene::new();
        let past = std::time::Instant::now();
        let mut bounded = Bounded::new(
            &mut scene,
            Work::MAX,
            Rect::new(0.0, 0.0, 9.0, 9.0),
            Some(past),
        );
        assert!(bounded.should_stop());
        let rect = Rect::new(0.0, 0.0, 9.0, 9.0);
        bounded.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::BLACK,
            None,
            &rect,
            AntiAliasing::Enabled,
        );
        assert!(bounded.timed_out && bounded.exceeded());
        assert!(scene.commands.is_empty());
    }
}
