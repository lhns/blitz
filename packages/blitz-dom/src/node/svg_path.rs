//! Path-only inline SVG (feature `svg-path`): icons without usvg.
//!
//! An inline `<svg>` whose content is only `<path>`, untransformed `<g>`, `<title>` and
//! `<desc>` is a replaced element that paint fills path by path. Anything else that changes
//! the rendering (other elements, transforms, strokes, paint servers, clips, masks, filters)
//! leaves the element blank, sized as if drawn, so complex SVGs degrade to blank, not wrong.
//!
//! Deviations from SVG, both for icon sets: a path without any `fill` takes the CSS `color`
//! (`currentColor`) instead of black, since icon sets and Home Assistant set `fill:
//! currentColor` in stylesheets, which Stylo's servo build cannot express; and `opacity` on a
//! `<g>` or the `<svg>` multiplies into each path's alpha instead of compositing the group,
//! which differs only where its paths overlap.

use std::sync::atomic::{AtomicBool, Ordering};

use blitz_traits::node_id::NodeId;
use kurbo::{Affine, BezPath, Rect};
use markup5ever::ns;
use style::values::computed::Color as ComputedColor;

use crate::BaseDocument;
use crate::node::ElementData;

/// A path-only inline `<svg>`: its sizing attributes and the paths to fill.
#[derive(Debug, Clone)]
pub struct SvgPathData {
    /// The root `width` attribute in px, when it is an absolute length.
    pub width: Option<f32>,
    /// The root `height` attribute in px, when it is an absolute length.
    pub height: Option<f32>,
    /// The root `viewBox`, when valid.
    pub view_box: Option<Rect>,
    /// `preserveAspectRatio`: `None` for `none` (stretch), otherwise the x and y alignment
    /// fractions (0, 0.5 or 1) with `meet`.
    pub align: Option<(f64, f64)>,
    /// The paths in paint order; empty when the content is not supported.
    pub paths: Vec<SvgPath>,
}

/// One filled `<path>`.
#[derive(Debug, Clone)]
pub struct SvgPath {
    /// The `<path>` element, whose CSS `color` resolves `currentColor` at paint time.
    pub node_id: NodeId,
    /// The `d` geometry in user units.
    pub path: BezPath,
    /// The resolved `fill` (possibly `currentColor`).
    pub fill: ComputedColor,
    /// `fill-rule: evenodd`.
    pub even_odd: bool,
    /// `fill-opacity` times every `opacity` from the path up to the `<svg>`.
    pub alpha: f32,
}

/// The fill state inherited down the tree.
#[derive(Clone)]
struct Paint {
    /// `None` for `fill: none`.
    fill: Option<ComputedColor>,
    even_odd: bool,
    fill_opacity: f32,
    /// Not inherited in SVG: the product of the ancestors' group opacities.
    opacity: f32,
}

impl SvgPathData {
    /// Read the `<svg>` element `svg_id` and its subtree. Unsupported content yields no
    /// paths, with a one-time debug log (`tracing` feature).
    pub(crate) fn from_dom(doc: &BaseDocument, svg_id: NodeId) -> Self {
        let el = doc.nodes[svg_id].element_data().expect("an <svg> element");
        let mut data = Self {
            width: attr(el, "width").and_then(parse_px),
            height: attr(el, "height").and_then(parse_px),
            view_box: attr(el, "viewBox").and_then(parse_view_box),
            align: Some((0.5, 0.5)),
            paths: Vec::new(),
        };
        let result = parse_aspect(attr(el, "preserveAspectRatio")).and_then(|align| {
            data.align = align;
            let root = Paint {
                // Deviation: no fill at all means the text colour, not black.
                fill: Some(ComputedColor::CurrentColor),
                even_odd: false,
                fill_opacity: 1.0,
                opacity: 1.0,
            };
            let root = apply(el, root, true)?;
            collect(doc, svg_id, &root, &mut data.paths)
        });
        if let Err(reason) = result {
            data.paths = Vec::new();
            log_unsupported(&reason);
        }
        data
    }

    /// The CSS intrinsic width, height and aspect ratio.
    pub fn intrinsic_sizes(&self) -> (Option<f32>, Option<f32>, Option<f32>) {
        let ratio = match (self.width, self.height) {
            (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Some(w / h),
            _ => self
                .view_box
                .map(|view_box| (view_box.width() / view_box.height()) as f32),
        };
        (self.width, self.height, ratio)
    }

    /// The transform from user units to a box (in device pixels): the `viewBox` and
    /// `preserveAspectRatio`, or without a `viewBox` user units as CSS px.
    pub fn viewport_transform(&self, content_box: Rect, scale: f64) -> Affine {
        let Some(view_box) = self.view_box else {
            return Affine::new([scale, 0.0, 0.0, scale, content_box.x0, content_box.y0]);
        };
        let sx = content_box.width() / view_box.width();
        let sy = content_box.height() / view_box.height();
        let (sx, sy, tx, ty) = match self.align {
            None => (sx, sy, 0.0, 0.0),
            Some((ax, ay)) => {
                let s = sx.min(sy);
                (
                    s,
                    s,
                    (content_box.width() - view_box.width() * s) * ax,
                    (content_box.height() - view_box.height() * s) * ay,
                )
            }
        };
        Affine::new([
            sx,
            0.0,
            0.0,
            sy,
            content_box.x0 + tx - view_box.x0 * sx,
            content_box.y0 + ty - view_box.y0 * sy,
        ])
    }
}

/// Walk the children of `parent` (the `<svg>` or a `<g>`), adding their paths.
fn collect(
    doc: &BaseDocument,
    parent: NodeId,
    paint: &Paint,
    out: &mut Vec<SvgPath>,
) -> Result<(), String> {
    for &child in doc.nodes[parent].children.iter() {
        let node = &doc.nodes[child];
        // Text and comments draw nothing.
        let Some(el) = node.element_data() else {
            continue;
        };
        let name = el.name.local.as_ref();
        if el.name.ns != ns!(svg) {
            return Err(format!("<{name}> outside the SVG namespace"));
        }
        let hidden = node
            .primary_styles()
            .is_some_and(|style| style.get_box().display.is_none());
        match name {
            "title" | "desc" => {}
            "g" => {
                let paint = apply(el, paint.clone(), false)?;
                if !hidden {
                    collect(doc, child, &paint, out)?;
                }
            }
            "path" => {
                let paint = apply(el, paint.clone(), false)?;
                // A path's own children may only be descriptions.
                for &grandchild in doc.nodes[child].children.iter() {
                    if let Some(inner) = doc.nodes[grandchild].element_data()
                        && !matches!(inner.name.local.as_ref(), "title" | "desc")
                    {
                        return Err(format!("<{}> inside <path>", inner.name.local));
                    }
                }
                let (Some(fill), false) = (paint.fill, hidden) else {
                    continue;
                };
                let d = attr(el, "d").unwrap_or_default();
                if d.trim().is_empty() {
                    continue;
                }
                let path = BezPath::from_svg(d).map_err(|err| format!("path d: {err}"))?;
                // `from_svg` grows the element list as it parses; a path element is 56 bytes.
                let mut elements = path.into_elements();
                elements.shrink_to_fit();
                out.push(SvgPath {
                    node_id: child,
                    path: BezPath::from_vec(elements),
                    fill,
                    even_odd: paint.even_odd,
                    alpha: paint.fill_opacity * paint.opacity,
                });
            }
            other => return Err(format!("<{other}>")),
        }
    }
    Ok(())
}

/// The element's own fill properties over the inherited ones: presentation attributes, then
/// its `style` attribute (which wins). On the root `<svg>` CSS already applies the `style`
/// attribute's box properties (opacity, transform, clip-path...), so only fill and stroke are
/// read from it there.
fn apply(el: &ElementData, mut paint: Paint, is_root: bool) -> Result<Paint, String> {
    for attr in el.attrs() {
        if attr.name.ns == ns!() {
            property(&mut paint, &attr.name.local, &attr.value, false)?;
        }
    }
    if let Some(style) = attr(el, "style") {
        for declaration in style.split(';') {
            let Some((name, value)) = declaration.split_once(':') else {
                continue;
            };
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim();
            let value = value
                .strip_suffix("!important")
                .map(str::trim_end)
                .unwrap_or(value);
            property(&mut paint, &name, value, is_root)?;
        }
    }
    Ok(paint)
}

/// Apply one presentation attribute or declaration. `css_box_only` skips properties that CSS
/// applies to the root `<svg>`'s box itself (from its `style` attribute).
fn property(paint: &mut Paint, name: &str, value: &str, css_box_only: bool) -> Result<(), String> {
    let unsupported = || Err(format!("{name}=\"{value}\""));
    match name {
        "fill" => match value.trim() {
            "inherit" => {}
            v if v.eq_ignore_ascii_case("none") => paint.fill = None,
            v => paint.fill = Some(parse_color(v).ok_or_else(|| format!("fill=\"{v}\""))?),
        },
        "fill-rule" => match value.trim() {
            "nonzero" => paint.even_odd = false,
            "evenodd" => paint.even_odd = true,
            "inherit" => {}
            _ => return unsupported(),
        },
        "fill-opacity" => {
            paint.fill_opacity = parse_opacity(value).ok_or_else(|| name.to_owned())?
        }
        "opacity" if !css_box_only => {
            paint.opacity *= parse_opacity(value).ok_or_else(|| name.to_owned())?
        }
        "stroke" if !value.trim().eq_ignore_ascii_case("none") => return unsupported(),
        "transform" | "clip-path" | "mask" | "filter" | "marker-start" | "marker-mid"
        | "marker-end" | "marker"
            if !css_box_only && !value.trim().eq_ignore_ascii_case("none") =>
        {
            return unsupported();
        }
        _ => {}
    }
    Ok(())
}

/// An attribute without a namespace, by name (`viewBox` and `preserveAspectRatio` have no
/// static atom).
fn attr<'a>(el: &'a ElementData, name: &str) -> Option<&'a str> {
    el.attrs()
        .iter()
        .find(|attr| attr.name.ns == ns!() && &*attr.name.local == name)
        .map(|attr| attr.value.as_str())
}

/// A CSS colour (including `currentColor`), as Stylo parses author styles.
fn parse_color(value: &str) -> Option<ComputedColor> {
    use style::properties::{
        PropertyDeclaration, PropertyId, SourcePropertyDeclaration, parse_one_declaration_into,
    };
    use style::stylesheets::{CssRuleType, Origin};
    use style_traits::ParsingMode;

    let property = PropertyId::parse_enabled_for_all_content("color").ok()?;
    let mut declarations = SourcePropertyDeclaration::default();
    parse_one_declaration_into(
        &mut declarations,
        property,
        value,
        Origin::Author,
        &crate::url::DocumentUrl::default().url_extra_data(),
        None,
        ParsingMode::DEFAULT,
        style::context::QuirksMode::NoQuirks,
        CssRuleType::Style,
    )
    .ok()?;
    match declarations.drain().declarations.next()? {
        PropertyDeclaration::Color(color) => color.0.to_computed_color(None).ok(),
        _ => None,
    }
}

/// A number or percentage, clamped to 0-1.
fn parse_opacity(value: &str) -> Option<f32> {
    let value = value.trim();
    let number = match value.strip_suffix('%') {
        Some(percent) => percent.trim().parse::<f32>().ok()? / 100.0,
        None => value.parse::<f32>().ok()?,
    };
    number.is_finite().then(|| number.clamp(0.0, 1.0))
}

/// An absolute length in px (`24` or `24px`); other units and percentages are left to CSS.
fn parse_px(value: &str) -> Option<f32> {
    let value = value.trim();
    let number = value.strip_suffix("px").unwrap_or(value).trim();
    number
        .parse::<f32>()
        .ok()
        .filter(|n| n.is_finite() && *n >= 0.0)
}

/// `min-x min-y width height`, separated by spaces and/or commas, with a positive size.
fn parse_view_box(value: &str) -> Option<Rect> {
    let mut numbers = value
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<f64>().ok().filter(|n| n.is_finite()));
    let [x, y, w, h] = [
        numbers.next()??,
        numbers.next()??,
        numbers.next()??,
        numbers.next()??,
    ];
    (numbers.next().is_none() && w > 0.0 && h > 0.0).then(|| Rect::new(x, y, x + w, y + h))
}

/// `preserveAspectRatio`: alignment with `meet`, or `none`. `slice` (which would need a clip)
/// is unsupported.
fn parse_aspect(value: Option<&str>) -> Result<Option<(f64, f64)>, String> {
    let Some(value) = value else {
        return Ok(Some((0.5, 0.5)));
    };
    let mut words = value.split_ascii_whitespace();
    let align = words.next().unwrap_or("xMidYMid");
    let meet = words.next().unwrap_or("meet");
    if meet != "meet" || words.next().is_some() {
        return Err(format!("preserveAspectRatio=\"{value}\""));
    }
    if align == "none" {
        return Ok(None);
    }
    let fraction = |s: &str| match s {
        "Min" => Some(0.0),
        "Mid" => Some(0.5),
        "Max" => Some(1.0),
        _ => None,
    };
    let parsed = align
        .strip_prefix('x')
        .and_then(|rest| Some((fraction(rest.get(0..3)?)?, rest.get(3..)?)))
        .and_then(|(x, rest)| Some((x, fraction(rest.strip_prefix('Y')?)?)));
    parsed
        .map(Some)
        .ok_or_else(|| format!("preserveAspectRatio=\"{value}\""))
}

/// Log the first unsupported `<svg>` only: pages repeat the same icon markup.
fn log_unsupported(reason: &str) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        #[cfg(feature = "tracing")]
        tracing::debug!(
            reason,
            "inline <svg> left blank: svg-path draws only <path>, <g>, <title> and <desc>"
        );
        #[cfg(not(feature = "tracing"))]
        let _ = reason;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use style::color::AbsoluteColor;

    fn rgba(color: &ComputedColor, current: AbsoluteColor) -> [f32; 4] {
        let c = color
            .resolve_to_absolute(&current)
            .to_color_space(style::color::ColorSpace::Srgb);
        let [r, g, b] = *c.raw_components().first_chunk::<3>().unwrap();
        [r, g, b, c.alpha]
    }

    fn paint() -> Paint {
        Paint {
            fill: Some(ComputedColor::CurrentColor),
            even_odd: false,
            fill_opacity: 1.0,
            opacity: 1.0,
        }
    }

    #[test]
    fn fill_values() {
        let red = AbsoluteColor::srgb_legacy(255, 0, 0, 1.0);
        let mut p = paint();
        assert_eq!(rgba(p.fill.as_ref().unwrap(), red), [1.0, 0.0, 0.0, 1.0]);
        property(&mut p, "fill", "#00ff00", false).unwrap();
        assert_eq!(rgba(p.fill.as_ref().unwrap(), red), [0.0, 1.0, 0.0, 1.0]);
        property(&mut p, "fill", "inherit", false).unwrap();
        assert_eq!(rgba(p.fill.as_ref().unwrap(), red), [0.0, 1.0, 0.0, 1.0]);
        property(&mut p, "fill", "currentcolor", false).unwrap();
        assert_eq!(rgba(p.fill.as_ref().unwrap(), red), [1.0, 0.0, 0.0, 1.0]);
        property(&mut p, "fill", "rgb(0 0 255 / 50%)", false).unwrap();
        assert_eq!(rgba(p.fill.as_ref().unwrap(), red), [0.0, 0.0, 1.0, 0.5]);
        property(&mut p, "fill", "none", false).unwrap();
        assert!(p.fill.is_none());
        assert!(property(&mut p, "fill", "url(#gradient)", false).is_err());
    }

    #[test]
    fn rendering_changes_fall_back() {
        let mut p = paint();
        assert!(property(&mut p, "stroke", "none", false).is_ok());
        assert!(property(&mut p, "stroke-width", "2", false).is_ok());
        assert!(property(&mut p, "stroke", "red", false).is_err());
        assert!(property(&mut p, "transform", "rotate(45)", false).is_err());
        assert!(property(&mut p, "clip-path", "url(#c)", false).is_err());
        // CSS applies these to the root <svg>'s box from its style attribute.
        assert!(property(&mut p, "transform", "rotate(45)", true).is_ok());
        assert!(property(&mut p, "class", "primary-path", false).is_ok());
    }

    #[test]
    fn opacities_multiply() {
        let mut p = paint();
        property(&mut p, "opacity", "0.5", false).unwrap();
        property(&mut p, "opacity", "50%", false).unwrap();
        property(&mut p, "fill-opacity", ".5", false).unwrap();
        property(&mut p, "fill-rule", "evenodd", false).unwrap();
        assert_eq!(p.opacity, 0.25);
        assert_eq!(p.fill_opacity, 0.5);
        assert!(p.even_odd);
        // The root's CSS opacity is applied by CSS, not again here.
        property(&mut p, "opacity", "0.5", true).unwrap();
        assert_eq!(p.opacity, 0.25);
    }

    #[test]
    fn sizing_attributes() {
        assert_eq!(parse_px("24"), Some(24.0));
        assert_eq!(parse_px("24px"), Some(24.0));
        assert_eq!(parse_px("50%"), None);
        assert_eq!(parse_px("2em"), None);
        assert_eq!(
            parse_view_box("0 0 24 24"),
            Some(Rect::new(0.0, 0.0, 24.0, 24.0))
        );
        assert_eq!(
            parse_view_box("-1,2, 10 20"),
            Some(Rect::new(-1.0, 2.0, 9.0, 22.0))
        );
        assert_eq!(parse_view_box("0 0 0 24"), None);
        assert_eq!(parse_view_box("0 0 24"), None);
        assert_eq!(parse_aspect(None), Ok(Some((0.5, 0.5))));
        assert_eq!(parse_aspect(Some("xMidYMid meet")), Ok(Some((0.5, 0.5))));
        assert_eq!(parse_aspect(Some("xMinYMax")), Ok(Some((0.0, 1.0))));
        assert_eq!(parse_aspect(Some("none")), Ok(None));
        assert!(parse_aspect(Some("xMidYMid slice")).is_err());
    }

    #[test]
    fn view_box_maps_to_the_box() {
        let data = SvgPathData {
            width: None,
            height: None,
            view_box: Some(Rect::new(0.0, 0.0, 24.0, 24.0)),
            align: Some((0.5, 0.5)),
            paths: Vec::new(),
        };
        // 48x24 box: scale 1, centred horizontally.
        let t = data.viewport_transform(Rect::new(10.0, 20.0, 58.0, 44.0), 1.0);
        assert_eq!(
            t * kurbo::Point::new(0.0, 0.0),
            kurbo::Point::new(22.0, 20.0)
        );
        assert_eq!(
            t * kurbo::Point::new(24.0, 24.0),
            kurbo::Point::new(46.0, 44.0)
        );
        assert_eq!(data.intrinsic_sizes(), (None, None, Some(1.0)));
    }
}
