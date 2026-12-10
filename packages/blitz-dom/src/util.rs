use crate::node::{Node, NodeData};
use color::{AlphaColor, Srgb};
use keyboard_types::Modifiers;
use std::borrow::Cow;
use style::color::AbsoluteColor;

#[cfg(target_os = "macos")]
pub(crate) const ACTION_MOD: Modifiers = Modifiers::META;
#[cfg(not(target_os = "macos"))]
pub(crate) const ACTION_MOD: Modifiers = Modifiers::CONTROL;

pub type Color = AlphaColor<Srgb>;

/// Decode raw font bytes, decompressing WOFF/WOFF2 if the `woff` feature is enabled.
/// Returns the original slice unchanged for TTF/OTF input, and also on decompression
/// failure. With the `woff` feature disabled, all input passes through unchanged.
pub fn decode_font_bytes(bytes: &[u8]) -> Cow<'_, [u8]> {
    if bytes.len() < 4 {
        return Cow::Borrowed(bytes);
    }
    match &bytes[0..4] {
        #[cfg(feature = "woff")]
        b"wOFF" => wuff::decompress_woff1(bytes)
            .map(Cow::Owned)
            .unwrap_or_else(|_| {
                #[cfg(feature = "tracing")]
                tracing::warn!("Failed to decompress woff1 font");
                Cow::Borrowed(bytes)
            }),
        #[cfg(feature = "woff")]
        b"wOF2" => wuff::decompress_woff2(bytes)
            .map(Cow::Owned)
            .unwrap_or_else(|_| {
                #[cfg(feature = "tracing")]
                tracing::warn!("Failed to decompress woff2 font");
                Cow::Borrowed(bytes)
            }),
        _ => Cow::Borrowed(bytes),
    }
}

#[cfg(feature = "svg")]
use std::sync::{Arc, LazyLock};

#[cfg(feature = "svg")]
use usvg::fontdb;
#[cfg(feature = "svg")]
pub(crate) static FONT_DB: LazyLock<Arc<fontdb::Database>> = LazyLock::new(|| {
    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    Arc::new(db)
});

/// Which kind of CSS image layer list (`background-image` or `mask-image`) to
/// flush from style to dedicated storage on the node.
#[derive(Clone, Copy, Debug)]
pub enum ImageLayerKind {
    Background,
    Mask,
}

impl ImageLayerKind {
    pub fn image_type(self, idx: usize) -> ImageType {
        match self {
            Self::Background => ImageType::Background(idx),
            Self::Mask => ImageType::Mask(idx),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ImageType {
    Image,
    Background(usize),
    Mask(usize),
}

/// A point
#[derive(Clone, Debug, Copy, Eq, PartialEq)]
pub struct Point<T> {
    /// The x coordinate
    pub x: T,
    /// The y coordinate
    pub y: T,
}

impl Point<f64> {
    pub const ZERO: Self = Point { x: 0.0, y: 0.0 };
}

// Debug print an RcDom
pub fn walk_tree(indent: usize, node: &Node) {
    // Skip all-whitespace text nodes entirely
    if let NodeData::Text(data) = &node.data {
        if data.content.chars().all(|c| c.is_ascii_whitespace()) {
            return;
        }
    }

    print!("{}", " ".repeat(indent));
    let id = node.id;
    match &node.data {
        NodeData::Document(_) => println!("#Document {id}"),

        NodeData::Text(data) => {
            if data.content.chars().all(|c| c.is_ascii_whitespace()) {
                println!("{id} #text: <whitespace>");
            } else {
                let content = data.content.trim();
                if content.len() > 10 {
                    println!(
                        "#text {id}: {}...",
                        content
                            .split_at(content.char_indices().take(10).last().unwrap().0)
                            .0
                            .escape_default()
                    )
                } else {
                    println!("#text {id}: {}", data.content.trim().escape_default())
                }
            }
        }

        NodeData::Comment { .. } => println!("<!-- COMMENT {id} -->"),

        NodeData::AnonymousBlock(_) => println!("{id} AnonymousBlock"),

        NodeData::Element(data) => {
            print!("<{} {id}", data.name.local);
            for attr in data.attrs.iter() {
                print!(" {}=\"{}\"", attr.name.local, attr.value);
            }
            if !node.children.is_empty() {
                println!(">");
            } else {
                println!("/>");
            }
        } // NodeData::Doctype {
          //     ref name,
          //     ref public_id,
          //     ref system_id,
          // } => println!("<!DOCTYPE {} \"{}\" \"{}\">", name, public_id, system_id),
          // NodeData::ProcessingInstruction { .. } => unreachable!(),
    }

    if !node.children.is_empty() {
        for child_id in node.children.iter() {
            walk_tree(indent + 2, node.with(*child_id));
        }

        if let NodeData::Element(data) = &node.data {
            println!("{}</{}>", " ".repeat(indent), data.name.local);
        }
    }
}

/// Parse an SVG from its serialized `source`.
///
/// Pass `images` (the document URL and image cache) for an inline `<svg>` or
/// the root of an SVG document. The mutator loads the hrefs of its `<image>`
/// and `<feImage>` elements like `<img src>`, so usvg resolves them from the
/// image cache. Images still loading are left out until they arrive and
/// reconstruct the `<svg>`.
///
/// Pass `None` for SVG images (`<img src="x.svg">`, CSS images), which don't
/// load external resources, as browsers render them in "secure animated mode".
///
/// Either way usvg never reads a local file.
///
/// SVG images are parsed within the limits [`with_svg_limits`] set, if any.
#[cfg(feature = "svg")]
pub(crate) fn parse_svg(
    source: &[u8],
    images: Option<(
        &crate::url::DocumentUrl,
        &std::collections::HashMap<String, crate::node::ImageData>,
    )>,
) -> Result<crate::node::SvgImageData, usvg::Error> {
    let limits = SVG_LIMITS.with_borrow(|l| l.clone());
    parse_svg_within(source, images, limits.as_ref())
}

/// The budget usvg charges an SVG's tree to, nested SVG images included (embedded-browser
/// patch).
#[cfg(feature = "svg")]
pub use usvg::Budget as SvgBudget;

/// What one SVG may build (embedded-browser patch): set for SVG images with
/// [`with_svg_limits`], for inline `<svg>` with [`BaseDocument::set_svg_limits`].
///
/// With limits, an SVG also fails when it uses a `<pattern>` (anyrender_svg renders each
/// tile at its size, whatever the budget) or `<feImage>` (rendered outside the paint bound) and leaves out a `data:` raster with more than
/// `image_pixels` pixels (usvg charges the pixels of the others, decoded at every paint), and
/// fails when groups with layers nest deeper than [`MAX_LAYER_DEPTH`]. A failed SVG spends
/// its budget, so [`SvgBudget::exceeded`] tells it apart.
///
/// [`BaseDocument::set_svg_limits`]: crate::BaseDocument::set_svg_limits
#[cfg(feature = "svg")]
#[derive(Clone)]
pub struct SvgLimits {
    pub budget: Arc<SvgBudget>,
    pub image_pixels: u64,
    /// For an SVG image: what the image handler decodes instead when the SVG is over its
    /// budget (a placeholder, as for other refused images). Unused for inline `<svg>`.
    pub placeholder: Option<blitz_traits::net::Bytes>,
}

/// The placeholder of the limits set on this thread, if the SVG parsed in them went over its
/// budget; taken, so it is decoded once.
#[cfg(feature = "svg")]
pub(crate) fn take_svg_placeholder() -> Option<blitz_traits::net::Bytes> {
    SVG_LIMITS.with_borrow_mut(|l| {
        let l = l.as_mut()?;
        if !l.budget.exceeded() {
            return None;
        }
        l.placeholder.take()
    })
}

/// How an embedder gives each inline `<svg>` its limits (`BaseDocument::set_svg_limits`).
#[cfg(feature = "svg")]
pub type SvgLimitsFn = Arc<dyn Fn(&crate::BaseDocument, crate::NodeId) -> SvgLimits + Send + Sync>;

#[cfg(feature = "svg")]
thread_local! {
    static SVG_LIMITS: std::cell::RefCell<Option<SvgLimits>> = const { std::cell::RefCell::new(None) };
}

/// Runs `f` with SVG images (`<img src="x.svg">`, CSS images) parsed on this thread within
/// `limits` (embedded-browser patch). An image handler parses what it is handed in
/// [`NetHandler::bytes`](blitz_traits::net::NetHandler::bytes), so call it there.
#[cfg(feature = "svg")]
pub fn with_svg_limits<R>(limits: SvgLimits, f: impl FnOnce() -> R) -> R {
    let old = SVG_LIMITS.replace(Some(limits));
    let r = f();
    SVG_LIMITS.set(old);
    r
}

/// [`parse_svg`] within `limits`, if any.
#[cfg(feature = "svg")]
pub(crate) fn parse_svg_within(
    source: &[u8],
    images: Option<(
        &crate::url::DocumentUrl,
        &std::collections::HashMap<String, crate::node::ImageData>,
    )>,
    limits: Option<&SvgLimits>,
) -> Result<crate::node::SvgImageData, usvg::Error> {
    let default_data = usvg::ImageHrefResolver::default_data_resolver();
    let resolve_data: usvg::ImageHrefDataResolverFn = match limits.cloned() {
        None => default_data,
        Some(limits) => Box::new(move |mime, data, opts| {
            let kind = default_data(mime, data, opts)?;
            charge_image(&kind, &limits).then_some(kind)
        }),
    };
    let string_limits = limits.cloned();
    let options = usvg::Options {
        fontdb: Arc::clone(&*FONT_DB),
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data,
            resolve_string: Box::new(move |href, _| {
                let (base_url, image_cache) = images?;
                let kind =
                    svg_image_kind(image_cache.get(base_url.resolve_relative(href)?.as_str())?)?;
                match &string_limits {
                    // A copy of a loaded image, built outside usvg: charged here.
                    Some(limits) => {
                        if let usvg::ImageKind::SVG(tree) = &kind {
                            limits.budget.charge_tree(tree.root());
                        }
                        charge_image(&kind, limits).then_some(kind)
                    }
                    None => Some(kind),
                }
            }),
        },
        budget: limits.map(|l| Arc::clone(&l.budget)),
        // usvg parses and converts recursively, a few KB of stack per level.
        max_depth: if limits.is_some() {
            MAX_DEPTH
        } else {
            usvg::DEFAULT_MAX_DEPTH
        },
        ..Default::default()
    };
    // The XML tree is parsed first and held through the conversion: charged while it is.
    // SVGZ is decompressed by the embedder, within its own limit.
    let xml = match limits {
        Some(limits) => {
            if source.starts_with(&[0x1f, 0x8b]) {
                limits.budget.charge(0, u64::MAX);
                return Err(usvg::Error::ElementsLimitReached);
            }
            let text = std::str::from_utf8(source).map_err(|_| usvg::Error::NotAnUtf8Str)?;
            let xml = SvgBudget::xml_bytes(text);
            if !limits.budget.charge(0, xml) {
                return Err(usvg::Error::ElementsLimitReached);
            }
            xml
        }
        None => 0,
    };
    let svg = crate::node::SvgImageData::from_data(source, &options);
    if let Some(limits) = limits {
        limits.budget.refund(xml);
        // Deeper than `MAX_DEPTH`: refused as over the budget.
        if let Err(usvg::Error::ParsingFailed(usvg::roxmltree::Error::NodesLimitReached)) = svg {
            limits.budget.charge(0, u64::MAX);
            return Err(usvg::Error::ElementsLimitReached);
        }
    }
    let mut svg = svg?;
    if let Some(limits) = limits {
        svg.cost = limits.budget.bytes();
        if layer_depth(svg.tree.root()) > MAX_LAYER_DEPTH {
            limits.budget.charge(0, u64::MAX);
            return Err(usvg::Error::ElementsLimitReached);
        }
        if !paintable(&svg.tree) {
            limits.budget.charge(0, u64::MAX);
            return Err(usvg::Error::ElementsLimitReached);
        }
    }
    Ok(svg)
}

/// The most groups that paint into a layer of their own (opacity, clip, mask, filter, blend)
/// may nest: each nested layer holds its own pixels while it paints (900 nested opacity
/// groups painted 17-21 MB). Deeper SVGs fail.
#[cfg(feature = "svg")]
pub const MAX_LAYER_DEPTH: usize = 64;

/// How deeply elements may nest in an SVG parsed with limits (usvg's default: 1024). usvg
/// parses, converts and anyrender_svg paints recursively: 900 levels overflowed a 2 MB test
/// thread's stack, 128 stay well within it.
#[cfg(feature = "svg")]
pub const MAX_DEPTH: u32 = 128;

/// How deeply groups with layers nest in `root`, inside masks, clip paths and SVG images too.
#[cfg(feature = "svg")]
fn layer_depth(root: &usvg::Group) -> usize {
    let mut max = 0;
    let mut stack = vec![(root, 0usize)];
    while let Some((g, depth)) = stack.pop() {
        let depth = depth + usize::from(g.should_isolate());

        max = max.max(depth);
        if let Some(clip) = g.clip_path() {
            stack.push((clip.root(), depth));
        }
        for mask in std::iter::successors(g.mask(), |m| m.mask()) {
            stack.push((mask.root(), depth));
        }
        for child in g.children() {
            match child {
                usvg::Node::Group(c) => stack.push((c, depth)),
                usvg::Node::Image(i) => {
                    if let usvg::ImageKind::SVG(tree) = i.kind() {
                        stack.push((tree.root(), depth));
                    }
                }
                _ => {}
            }
        }
    }
    max
}

/// Whether `tree` uses nothing the paint bound cannot see: no `<pattern>` (anyrender_svg
/// renders each tile at its size) and no `<feImage>` (rendered into a scene of its own,
/// outside the paint counter).
#[cfg(feature = "svg")]
fn paintable(tree: &usvg::Tree) -> bool {
    tree.patterns().is_empty()
        && !tree.filters().iter().any(|f| {
            (f.primitives().iter()).any(|p| matches!(p.kind(), usvg::filter::Kind::Image(_)))
        })
}

/// Whether an image inside an SVG is within `limits`: a raster within the pixel cap, an SVG
/// without a pattern. Spends the budget if not.
#[cfg(feature = "svg")]
fn charge_image(kind: &usvg::ImageKind, limits: &SvgLimits) -> bool {
    let ok = match kind {
        usvg::ImageKind::SVG(tree) => paintable(tree),
        usvg::ImageKind::JPEG(data)
        | usvg::ImageKind::PNG(data)
        | usvg::ImageKind::GIF(data)
        | usvg::ImageKind::WEBP(data) => imagesize::blob_size(data)
            .ok()
            .map(|s| (s.width as u64).saturating_mul(s.height as u64))
            .is_some_and(|px| px <= limits.image_pixels),
    };
    if !ok {
        limits.budget.charge(0, u64::MAX);
    }
    ok
}

/// A loaded image as an image usvg can render
#[cfg(feature = "svg")]
fn svg_image_kind(image: &crate::node::ImageData) -> Option<usvg::ImageKind> {
    use crate::node::ImageData;
    match image {
        // TODO: hand usvg the decoded pixels instead of re-encoding them once
        // usvg supports that: https://github.com/linebender/resvg/issues/1096
        ImageData::Raster(raster) => {
            encode_png(raster).map(|png| usvg::ImageKind::PNG(Arc::new(png)))
        }
        ImageData::Svg(svg) => Some(usvg::ImageKind::SVG((*svg.tree).clone())),
        ImageData::None => None,
    }
}

#[cfg(feature = "svg")]
fn encode_png(image: &crate::node::RasterImageData) -> Option<Vec<u8>> {
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, image.width, image.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fastest);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(image.data.data()).ok()?;
    writer.finish().ok()?;
    Some(png)
}

pub trait ToColorColor {
    /// Converts a color into the `AlphaColor<Srgb>` type from the `color` crate
    fn as_color_color(&self) -> Color;
}
impl ToColorColor for AbsoluteColor {
    fn as_color_color(&self) -> Color {
        Color::new(
            *self
                .to_color_space(style::color::ColorSpace::Srgb)
                .raw_components(),
        )
    }
}

#[cfg(all(test, feature = "svg"))]
mod svg_tests {
    use super::parse_svg;

    fn limits(max_bytes: u64) -> super::SvgLimits {
        super::SvgLimits {
            budget: std::sync::Arc::new(super::SvgBudget::new(50_000, max_bytes)),
            image_pixels: 64,
            placeholder: None,
        }
    }

    #[test]
    fn svg_images_are_parsed_within_the_limits() {
        // 10^4 copies of a rect: over 64 KB.
        let mut chain = String::new();
        for i in 1..=4 {
            chain += &format!(
                "<g id='g{i}'>{}</g>",
                format!("<use href='#g{}'/>", i - 1).repeat(10)
            );
        }
        let src = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='9' height='9'><defs><rect id='g0' width='1' height='1'/>{chain}</defs><use href='#g4'/></svg>"
        );
        let l = limits(64 << 10);
        assert!(super::with_svg_limits(l.clone(), || parse_svg(src.as_bytes(), None)).is_err());
        assert!(l.budget.exceeded());
        // Without limits it parses, as upstream.
        assert!(parse_svg(src.as_bytes(), None).is_ok());
        // A small one is charged what it builds.
        let l = limits(64 << 10);
        let icon = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M0 0h24v24H0z"/></svg>"#;
        assert!(super::with_svg_limits(l.clone(), || parse_svg(icon, None)).is_ok());
        assert!(l.budget.nodes() == 1 && l.budget.bytes() > 0);
    }

    #[test]
    fn the_xml_tree_is_charged_before_it_is_parsed() {
        // roxmltree reserves a node per `<` and an attribute per `=`, even in a comment:
        // 72 MB for 1 MB.
        let src = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='9' height='9'><!--{}--></svg>",
            "=".repeat(1 << 20)
        );
        let l = limits(16 << 20);
        assert!(super::with_svg_limits(l.clone(), || parse_svg(src.as_bytes(), None)).is_err());
        assert!(l.budget.exceeded());
        // Given back once parsed: what is charged is what the tree holds.
        let l = limits(16 << 20);
        let icon = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M0 0h24v24H0z"/></svg>"#;
        assert!(super::with_svg_limits(l.clone(), || parse_svg(icon, None)).is_ok());
        assert!(l.budget.bytes() < l.budget.peak());
    }

    #[test]
    fn fe_image_spends_the_limits() {
        let fe = |inner: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='9' height='9'><filter id='f'><feImage href='#r'/></filter><rect id='r' width='9' height='9'/>{inner}</svg>"
            )
        };
        let src = fe("<rect width='9' height='9' filter='url(#f)'/>");
        let l = limits(1 << 20);
        assert!(super::with_svg_limits(l.clone(), || parse_svg(src.as_bytes(), None)).is_err());
        assert!(l.budget.exceeded());
        assert!(parse_svg(src.as_bytes(), None).is_ok());
        // Inside SVG data in an `<image>`, too.
        let nested = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='9' height='9'><image width='9' height='9' href='data:image/svg+xml;base64,{}'/></svg>",
            base64(src.as_bytes())
        );
        let l = limits(1 << 20);
        assert!(super::with_svg_limits(l.clone(), || parse_svg(nested.as_bytes(), None)).is_err());
    }

    #[test]
    fn layers_nest_at_most_64_deep() {
        // usvg recurses per level, with large frames in debug builds: on a thread with room
        // for it, as the embedder runs usvg (not a default 2 MB one).
        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(layers_nest_at_most_64_deep_on_a_large_stack)
            .unwrap()
            .join()
            .unwrap();
    }

    fn layers_nest_at_most_64_deep_on_a_large_stack() {
        // Deeper than `MAX_DEPTH`: refused before usvg recurses that far.
        let deep = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='9' height='9'>{}{}</svg>",
            "<g>".repeat(900),
            "</g>".repeat(900)
        );
        let l = limits(16 << 20);
        assert!(super::with_svg_limits(l.clone(), || parse_svg(deep.as_bytes(), None)).is_err());
        assert!(l.budget.exceeded());
        let nest = |n: usize| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='9' height='9'>{}<rect width='9' height='9'/>{}</svg>",
                "<g opacity='0.99'>".repeat(n),
                "</g>".repeat(n)
            )
        };
        let l = limits(16 << 20);
        assert!(super::with_svg_limits(l.clone(), || parse_svg(nest(64).as_bytes(), None)).is_ok());
        let l = limits(16 << 20);
        assert!(
            super::with_svg_limits(l.clone(), || parse_svg(nest(65).as_bytes(), None)).is_err()
        );
        assert!(l.budget.exceeded());
        assert!(parse_svg(nest(65).as_bytes(), None).is_ok());
    }

    #[test]
    fn patterns_and_large_data_rasters_spend_the_limits() {
        let pattern = br#"<svg xmlns="http://www.w3.org/2000/svg" width="9" height="9"><pattern id="p" width="4000" height="4000" patternUnits="userSpaceOnUse"><rect width="9" height="9"/></pattern><rect width="9" height="9" fill="url(#p)"/></svg>"#;
        let l = limits(1 << 20);
        assert!(super::with_svg_limits(l.clone(), || parse_svg(pattern, None)).is_err());
        assert!(l.budget.exceeded());
        assert!(parse_svg(pattern, None).is_ok());
        // A 16 x 16 PNG in an `<image>`: over 64 pixels.
        let mut png = Vec::new();
        let mut enc = png::Encoder::new(&mut png, 16, 16);
        enc.set_color(png::ColorType::Rgba);
        enc.write_header()
            .unwrap()
            .write_image_data(&[0; 16 * 16 * 4])
            .unwrap();
        let b64 = base64(&png);
        let src = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='9' height='9'><image width='9' height='9' href='data:image/png;base64,{b64}'/></svg>"
        );
        let l = limits(1 << 20);
        assert!(super::with_svg_limits(l.clone(), || parse_svg(src.as_bytes(), None)).is_err());
        let mut l = limits(1 << 20);
        l.image_pixels = 256;
        assert!(super::with_svg_limits(l.clone(), || parse_svg(src.as_bytes(), None)).is_ok());
        // Its pixels, decoded at every paint, are charged.
        assert!(l.budget.bytes() >= 8 * 256);
    }

    fn base64(data: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for c in data.chunks(3) {
            let n = u32::from(c[0]) << 16
                | u32::from(*c.get(1).unwrap_or(&0)) << 8
                | u32::from(*c.get(2).unwrap_or(&0));
            for i in 0..4 {
                out.push(if i <= c.len() {
                    A[(n >> (18 - 6 * i) & 63) as usize] as char
                } else {
                    '='
                });
            }
        }
        out
    }

    #[test]
    fn svg_without_xmlns_parses() {
        let src = br#"<svg viewBox="0 0 24 24"><path d="M0 0h24v24H0z"/></svg>"#;
        let svg = parse_svg(src, None).unwrap();
        assert!(!svg.tree.root().children().is_empty());
    }

    #[test]
    fn missing_height_is_computed_from_width_and_viewbox_ratio() {
        let src = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100" width="200"><rect width="100%" height="100%" fill="green"/></svg>"#;
        let svg = parse_svg(src, None).unwrap();
        assert_eq!(svg.intrinsic_width(), Some(200.0));
        assert_eq!(svg.intrinsic_height(), None);
        assert_eq!(svg.viewbox_aspect_ratio(), Some(1.0));
        assert_eq!(svg.tree.size().width(), 200.0);
        assert_eq!(svg.intrinsic_size(), (200.0, 200.0));
    }

    #[test]
    fn viewbox_only_has_no_intrinsic_dimensions() {
        let src = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 485 58"></svg>"#;
        let svg = parse_svg(src, None).unwrap();
        assert_eq!(svg.intrinsic_width(), None);
        assert_eq!(svg.intrinsic_height(), None);
        // The aspect ratio is still available from the viewBox.
        assert!((svg.aspect_ratio() - (485.0 / 58.0)).abs() < 1e-3);
    }

    #[test]
    fn absolute_dimensions_are_intrinsic() {
        let src = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="16" viewBox="0 0 48 32"></svg>"#;
        let svg = parse_svg(src, None).unwrap();
        assert_eq!(svg.intrinsic_width(), Some(24.0));
        assert_eq!(svg.intrinsic_height(), Some(16.0));
    }

    #[test]
    fn percentage_dimensions_are_not_intrinsic() {
        let src = br#"<svg xmlns="http://www.w3.org/2000/svg" width="100%" height="50%" viewBox="0 0 200 100"></svg>"#;
        let svg = parse_svg(src, None).unwrap();
        assert_eq!(svg.intrinsic_width(), None);
        assert_eq!(svg.intrinsic_height(), None);
    }

    #[test]
    fn unit_lengths_are_intrinsic() {
        let src = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24px" height="1.5em" viewBox="0 0 48 32"></svg>"#;
        let svg = parse_svg(src, None).unwrap();
        assert!(svg.intrinsic_width().is_some());
        assert!(svg.intrinsic_height().is_some());
    }

    #[test]
    fn non_numeric_dimensions_are_not_intrinsic() {
        let src = br#"<svg xmlns="http://www.w3.org/2000/svg" width="auto" height="foo" viewBox="0 0 200 100"></svg>"#;
        let svg = parse_svg(src, None).unwrap();
        assert_eq!(svg.intrinsic_width(), None);
        assert_eq!(svg.intrinsic_height(), None);
    }
}

/// Creates an markup5ever::QualName.
/// Given a local name and an optional namespace
#[macro_export]
macro_rules! qual_name {
    ($local:tt $(, $ns:ident)?) => {
        $crate::QualName {
            prefix: None,
            ns: $crate::ns!($($ns)?),
            local: $crate::local_name!($local),
        }
    };
}
