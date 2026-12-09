//! Responsive images: `srcset`, `sizes` and `<picture>` (HTML, "update the image data" and
//! "selecting an image source").
//!
//! An `<img>` with a `srcset`, or inside a `<picture>`, picks one URL from its source set: the
//! first `<source>` of the picture whose `media` matches the viewport, whose `type` the embedder
//! decodes and whose `srcset` has a candidate, else the `<img>`'s own `srcset` and `src`. Width
//! descriptors become densities through `sizes` (`100vw` by default). The candidate taken is the
//! smallest whose density reaches the device pixel ratio, else the densest, as browsers do.
//!
//! The image is laid out at its density-corrected size (natural size over density), so a `2x`
//! candidate or a `640w` one under `sizes="320px"` fills the box the page meant. The density is
//! the node's (two images may show one URL at different densities), never the shared cache's.
//!
//! Selection state lives in [`BaseDocument::responsive_images`], keyed by node, for responsive
//! images only: no element pays for it. A plain `<img src>` takes the path it always took.
//!
//! Re-selection runs when the page changes an attribute or a picture's children (the new
//! candidate is always taken), and when the viewport or pixel ratio changes. On the latter the
//! current image is kept while it still covers the display (its density in the new source set
//! reaches the pixel ratio) and the set is the same: a narrower window never fetches a smaller
//! copy of an image already shown. A different set (another `<source>` matched: art
//! direction) is always taken.

use blitz_traits::node_id::NodeId;
use cssparser::Parser;
use markup5ever::{local_name, ns};
use selectors::context::QuirksMode;
use style::media_queries::MediaList;
use style::parser::ParserContext;
use style::stylesheets::{CssRuleType, CustomMediaEvaluator, Origin};
use style::values::specified::source_size_list::SourceSizeList;
use style_traits::ParsingMode;

use crate::BaseDocument;
use crate::layout::damage::ALL_DAMAGE;
use crate::node::{ImageData, RasterImageData, SpecialElementData};
use crate::util::ImageType;

/// The image source a responsive `<img>` currently shows or loads.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Selected {
    /// The resolved URL.
    pub url: String,
    /// Its pixel density: the natural size is divided by it.
    pub density: f64,
    /// The element whose `srcset` it came from: a `<source>` or the `<img>` itself.
    pub set: NodeId,
    /// Its fetch failed. A page change that chooses it again fetches it again; a viewport
    /// change does not (it would refetch a broken URL at every step of a window drag).
    pub failed: bool,
}

/// A descriptor of one `srcset` candidate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Descriptor {
    /// No descriptor: `1x`.
    None,
    /// `Nw`: the image's width in pixels.
    Width(u32),
    /// `Nx`: the pixel density.
    Density(f64),
}

/// Parse a `srcset` attribute (HTML, "parse a srcset attribute"): candidates with an invalid
/// descriptor list are dropped. A `h` descriptor is checked and ignored.
pub fn parse_srcset(input: &str) -> Vec<(String, Descriptor)> {
    let s = input.as_bytes();
    let ws = |c: u8| matches!(c, b'\t' | b'\n' | b'\x0c' | b'\r' | b' ');
    let mut pos = 0;
    let mut out = Vec::new();
    loop {
        while pos < s.len() && (ws(s[pos]) || s[pos] == b',') {
            pos += 1;
        }
        if pos >= s.len() {
            return out;
        }
        let start = pos;
        while pos < s.len() && !ws(s[pos]) {
            pos += 1;
        }
        let mut url = &input[start..pos];
        let mut descriptors: Vec<String> = Vec::new();
        if url.ends_with(',') {
            url = url.trim_end_matches(',');
        } else {
            // The descriptor tokenizer.
            #[derive(PartialEq)]
            enum State {
                In,
                Parens,
                After,
            }
            let mut state = State::In;
            let mut current = String::new();
            loop {
                let c = s.get(pos).copied();
                match state {
                    State::In => match c {
                        Some(c) if ws(c) => {
                            if !current.is_empty() {
                                descriptors.push(std::mem::take(&mut current));
                                state = State::After;
                            }
                        }
                        Some(b',') => {
                            pos += 1;
                            if !current.is_empty() {
                                descriptors.push(std::mem::take(&mut current));
                            }
                            break;
                        }
                        Some(b'(') => {
                            current.push('(');
                            state = State::Parens;
                        }
                        None => {
                            if !current.is_empty() {
                                descriptors.push(std::mem::take(&mut current));
                            }
                            break;
                        }
                        Some(_) => push_char(&mut current, input, &mut pos),
                    },
                    State::Parens => match c {
                        Some(b')') => {
                            current.push(')');
                            state = State::In;
                        }
                        None => {
                            descriptors.push(std::mem::take(&mut current));
                            break;
                        }
                        Some(_) => push_char(&mut current, input, &mut pos),
                    },
                    State::After => match c {
                        Some(c) if ws(c) => {}
                        None => break,
                        Some(_) => {
                            state = State::In;
                            // Reconsume this character in the descriptor state.
                            continue;
                        }
                    },
                }
                pos += 1;
            }
        }
        if let Some(d) = parse_descriptors(&descriptors) {
            out.push((url.to_owned(), d));
        }
    }
}

/// Append the (possibly multi-byte) character at `*pos` and leave `*pos` on its last byte, so
/// the tokenizer's `pos += 1` steps past it.
fn push_char(current: &mut String, input: &str, pos: &mut usize) {
    let ch = input[*pos..].chars().next().unwrap_or('\u{FFFD}');
    current.push(ch);
    *pos += ch.len_utf8() - 1;
}

fn parse_descriptors(descriptors: &[String]) -> Option<Descriptor> {
    let (mut width, mut density, mut h) = (None::<u32>, None::<f64>, None::<u32>);
    for d in descriptors {
        let (value, kind) = d.split_at(d.len() - d.chars().last()?.len_utf8());
        match kind {
            "w" if valid_integer(value) => {
                if width.is_some() || density.is_some() {
                    return None;
                }
                width = Some(value.parse().ok().filter(|&w: &u32| w > 0)?);
            }
            "x" if valid_float(value) => {
                if width.is_some() || density.is_some() || h.is_some() {
                    return None;
                }
                density = Some(value.parse().ok().filter(|&x: &f64| x >= 0.0)?);
            }
            "h" if valid_integer(value) => {
                if h.is_some() || density.is_some() {
                    return None;
                }
                h = Some(value.parse().ok().filter(|&v: &u32| v > 0)?);
            }
            _ => return None,
        }
    }
    if h.is_some() && width.is_none() {
        return None;
    }
    Some(match (width, density) {
        (Some(w), _) => Descriptor::Width(w),
        (_, Some(x)) => Descriptor::Density(x),
        _ => Descriptor::None,
    })
}

/// A valid non-negative integer: ASCII digits only.
fn valid_integer(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// A valid floating-point number (HTML): `-`? digits (`.` digits)? or `.` digits, then an
/// optional exponent.
fn valid_float(s: &str) -> bool {
    let b = s.strip_prefix('-').unwrap_or(s).as_bytes();
    let digits = |b: &[u8], i: &mut usize| {
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        *i > start
    };
    let mut i = 0;
    let int = digits(b, &mut i);
    let mut frac = false;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        frac = digits(b, &mut i);
        if !frac {
            return false;
        }
    }
    if !int && !frac {
        return false;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
            i += 1;
        }
        if !digits(b, &mut i) {
            return false;
        }
    }
    i == b.len()
}

/// Pick from candidates with their densities: the first of the smallest density that is at
/// least `ratio`, else the first of the largest. `None` for an empty set.
pub fn choose(candidates: &[(&str, f64)], ratio: f64) -> Option<usize> {
    let covering = candidates
        .iter()
        .enumerate()
        .filter(|(_, (_, d))| *d >= ratio)
        .min_by(|a, b| a.1.1.total_cmp(&b.1.1).then(a.0.cmp(&b.0)));
    covering
        .or_else(|| {
            candidates
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.1.total_cmp(&b.1.1).then(b.0.cmp(&a.0)))
        })
        .map(|(i, _)| i)
}

/// The MIME types the default embedder decodes: the formats of Blitz's own image handler.
pub fn default_image_type(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) || (cfg!(feature = "svg") && mime == "image/svg+xml")
}

/// A source set ready to choose from: raw URLs and densities.
struct SourceSet {
    set: NodeId,
    candidates: Vec<(String, f64)>,
}

impl BaseDocument {
    /// The pixel ratio images are chosen for: [`DocumentConfig::image_pixel_ratio`](crate::DocumentConfig::image_pixel_ratio),
    /// else the viewport's scale.
    pub fn image_pixel_ratio(&self) -> f64 {
        self.image_pixel_ratio
            .map_or(self.viewport.scale_f64(), f64::from)
    }

    /// Change the pixel ratio images are chosen for (`None`: the viewport's scale). Responsive
    /// images are chosen again, as on a viewport change.
    pub fn set_image_pixel_ratio(&mut self, ratio: Option<f32>) {
        if self.image_pixel_ratio != ratio {
            self.image_pixel_ratio = ratio;
            self.reselect_images();
        }
    }

    /// The URL a responsive image shows or is loading (`currentSrc`), if the node is one.
    pub fn current_image_src(&self, node_id: NodeId) -> Option<&str> {
        self.responsive_images
            .get(&node_id)
            .map(|s| s.url.as_str())
            .filter(|u| !u.is_empty())
    }

    /// Whether `node_id` is a responsive image: an `<img>` with a `srcset` or in a `<picture>`.
    fn is_responsive(&self, node_id: NodeId) -> bool {
        let node = &self.nodes[node_id];
        node.element_data()
            .is_some_and(|e| e.attr(local_name!("srcset")).is_some())
            || node.parent.is_some_and(|p| {
                self.nodes[p]
                    .data
                    .is_element_with_tag_name(&local_name!("picture"))
            })
    }

    fn parser_context<'a>(
        url_data: &'a style::stylesheets::UrlExtraData,
        mode: ParsingMode,
    ) -> ParserContext<'a> {
        ParserContext::new(
            Origin::Author,
            url_data,
            Some(CssRuleType::Style),
            mode,
            QuirksMode::NoQuirks,
            Default::default(),
            None,
            None,
            Default::default(),
        )
    }

    /// `sizes` evaluated against the viewport, in CSS px (`100vw` when absent or invalid).
    fn source_size(&self, sizes: Option<&str>) -> f64 {
        let url_data = self.url.url_extra_data();
        let context = Self::parser_context(&url_data, ParsingMode::DEFAULT);
        let list = match sizes {
            Some(sizes) => SourceSizeList::parse(&context, &mut Parser::new(sizes)),
            None => SourceSizeList::empty(),
        };
        list.evaluate(self.stylist.device(), QuirksMode::NoQuirks)
            .to_f64_px()
    }

    fn media_matches(&self, media: &str) -> bool {
        let url_data = self.url.url_extra_data();
        let mut context = Self::parser_context(&url_data, ParsingMode::DEFAULT);
        let list = MediaList::parse(&mut context, &mut Parser::new(media));
        list.evaluate(
            self.stylist.device(),
            QuirksMode::NoQuirks,
            &mut CustomMediaEvaluator::none(),
        )
    }

    fn type_supported(&self, ty: &str) -> bool {
        let essence = ty.split(';').next().unwrap_or("").trim();
        // An empty `type` names no format (as Chromium treats it).
        essence.is_empty() || (self.image_types)(&essence.to_ascii_lowercase())
    }

    /// The source set of one `srcset`, with `w` descriptors turned into densities by `sizes`,
    /// duplicate densities dropped (the first kept). `src` is the `<img>`'s, added as `1x`
    /// when the set has no `1x` and no width descriptor.
    fn source_set(
        &self,
        set: NodeId,
        srcset: Option<&str>,
        sizes: Option<&str>,
        src: Option<&str>,
    ) -> SourceSet {
        let parsed = srcset.map(parse_srcset).unwrap_or_default();
        let has_width = parsed
            .iter()
            .any(|(_, d)| matches!(d, Descriptor::Width(_)));
        let size = if has_width {
            self.source_size(sizes)
        } else {
            0.0
        };
        let mut candidates: Vec<(String, f64)> = Vec::with_capacity(parsed.len() + 1);
        for (url, d) in parsed {
            let density = match d {
                Descriptor::None => 1.0,
                Descriptor::Density(x) => x,
                Descriptor::Width(w) => f64::from(w) / size,
            };
            if !candidates.iter().any(|(_, x)| *x == density) {
                candidates.push((url, density));
            }
        }
        if let Some(src) = src.filter(|s| !s.is_empty()) {
            if !has_width && !candidates.iter().any(|(_, x)| *x == 1.0) {
                candidates.push((src.to_owned(), 1.0));
            }
        }
        SourceSet { set, candidates }
    }

    /// The source set the HTML spec's "update the source set" gives `img_id`.
    fn img_source_set(&self, img_id: NodeId) -> Option<SourceSet> {
        let img = self.nodes[img_id].element_data()?;
        if let Some(parent) = self.nodes[img_id].parent {
            let picture = &self.nodes[parent];
            if picture
                .data
                .is_element_with_tag_name(&local_name!("picture"))
            {
                for &child in &picture.children {
                    if child == img_id {
                        break;
                    }
                    let Some(el) = self.nodes[child].element_data() else {
                        continue;
                    };
                    if el.name.ns != ns!(html) || el.name.local != local_name!("source") {
                        continue;
                    }
                    let Some(srcset) = el.attr(local_name!("srcset")) else {
                        continue;
                    };
                    if el
                        .attr(local_name!("media"))
                        .is_some_and(|m| !self.media_matches(m))
                    {
                        continue;
                    }
                    if el
                        .attr(local_name!("type"))
                        .is_some_and(|t| !self.type_supported(t))
                    {
                        continue;
                    }
                    // A source without `sizes` takes the img's ("update the source set").
                    let sizes = el
                        .attr(local_name!("sizes"))
                        .or_else(|| img.attr(local_name!("sizes")));
                    let set = self.source_set(child, Some(srcset), sizes, None);
                    if !set.candidates.is_empty() {
                        return Some(set);
                    }
                }
            }
        }
        Some(self.source_set(
            img_id,
            img.attr(local_name!("srcset")),
            img.attr(local_name!("sizes")),
            img.attr(local_name!("src")),
        ))
    }

    /// Choose the image of a responsive `<img>` and show or fetch it. `environment`: the
    /// viewport or pixel ratio changed, rather than the page.
    ///
    /// Returns `false` when `img_id` is not a responsive image, for the caller's plain `src` path.
    pub(crate) fn update_responsive_image(&mut self, img_id: NodeId, environment: bool) -> bool {
        let is_img = self
            .get_node(img_id)
            .and_then(|n| n.element_data())
            .is_some_and(|e| e.name.ns == ns!(html) && e.name.local == local_name!("img"));
        if !is_img || !self.nodes[img_id].flags.is_in_document() || !self.is_responsive(img_id) {
            self.responsive_images.remove(&img_id);
            return false;
        }
        let ratio = self.image_pixel_ratio();
        let set = self.img_source_set(img_id);
        let chosen = set.as_ref().and_then(|set| {
            let list: Vec<(&str, f64)> = set
                .candidates
                .iter()
                .map(|(u, d)| (u.as_str(), *d))
                .collect();
            let i = choose(&list, ratio)?;
            let url = self.resolve_url(list[i].0)?;
            Some(Selected {
                url: url.to_string(),
                density: list[i].1,
                set: set.set,
                failed: false,
            })
        });
        let Some(mut next) = chosen else {
            // Nothing to show: the image stays as it was, as for a removed `src`. The entry
            // (with no URL) keeps the node in line for a viewport change.
            self.responsive_images.insert(
                img_id,
                Selected {
                    url: String::new(),
                    density: 1.0,
                    set: img_id,
                    failed: false,
                },
            );
            return true;
        };
        if let Some(current) = self.responsive_images.get(&img_id) {
            if *current == next || (environment && current.failed && current.url == next.url) {
                return true;
            }
            // Keep a larger image already chosen from the same set while it still covers.
            if environment && !current.failed && current.set == next.set && current.url != next.url
            {
                let kept = set.as_ref().and_then(|set| {
                    set.candidates.iter().find_map(|(u, d)| {
                        let url = self.resolve_url(u)?;
                        (url.as_str() == current.url && *d >= ratio).then_some(*d)
                    })
                });
                if let Some(density) = kept {
                    next = Selected {
                        url: current.url.clone(),
                        density,
                        set: current.set,
                        failed: false,
                    };
                }
            }
            if *current == next {
                return true;
            }
        }
        let url = next.url.clone();
        self.responsive_images.insert(img_id, next);
        if let Some(image) = self.image_cache.get(&url).cloned() {
            self.show_image(img_id, &image);
        } else if let Ok(url) = url::Url::parse(&url) {
            self.fetch_image(url, img_id, ImageType::Image);
        }
        true
    }

    /// Whether `node_id` still wants the image of `url`, and at which density: a responsive
    /// image wants its selection, a plain `<img>` its `src`, SVG `<image>` any it asked for.
    pub(crate) fn wanted_density(&self, node_id: NodeId, url: &str) -> Option<f64> {
        if let Some(selected) = self.responsive_images.get(&node_id) {
            return (selected.url == url).then_some(selected.density);
        }
        let el = self.get_node(node_id)?.element_data()?;
        if el.name.ns != ns!(html) || el.name.local != local_name!("img") {
            return Some(1.0);
        }
        let src = el.attr(local_name!("src"))?;
        // An absolute `src` (a `data:` URL of a few hundred KB, say) is compared as it is:
        // parsing it again costs more than the image's own delivery.
        if src == url {
            return Some(1.0);
        }
        (self.resolve_url(src)?.as_str() == url).then_some(1.0)
    }

    /// Show `image` on the `<img>` `node_id`, at the node's density.
    pub(crate) fn show_image(&mut self, node_id: NodeId, image: &ImageData) {
        let density = self
            .responsive_images
            .get(&node_id)
            .map_or(1.0, |s| s.density);
        let image = with_density(image, density);
        let node = &mut self.nodes[node_id];
        let Some(element) = node.element_data_mut() else {
            return;
        };
        #[cfg(feature = "custom-widget")]
        if element.custom_widget_data().is_some() {
            return;
        }
        element.special_data = SpecialElementData::Image(Box::new(image));
        node.clear_layout_cache();
        node.insert_damage(ALL_DAMAGE);
    }

    /// Choose every responsive image again, after a viewport or pixel-ratio change.
    pub(crate) fn reselect_images(&mut self) {
        let ids: Vec<NodeId> = self.responsive_images.keys().copied().collect();
        for id in ids {
            self.update_responsive_image(id, true);
        }
    }
}

/// `image` at `density`: its natural size divided by it, rounded, at least 1 px. Pixels are
/// shared, not copied. SVG images keep their own size.
fn with_density(image: &ImageData, density: f64) -> ImageData {
    match image {
        ImageData::Raster(r) if density > 0.0 && density != 1.0 && density.is_finite() => {
            let scale = |v: u32| ((f64::from(v) / density).round() as u32).max(1);
            ImageData::Raster(Box::new(RasterImageData {
                natural_width: scale(r.natural_width),
                natural_height: scale(r.natural_height),
                ..(**r).clone()
            }))
        }
        _ => image.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Vec<(String, Descriptor)> {
        parse_srcset(s)
    }

    #[test]
    fn srcset_parses_descriptors() {
        use Descriptor::*;
        assert_eq!(
            p("a.png 1x, b.png 2x,c.png 3.5x"),
            vec![
                ("a.png".into(), Density(1.0)),
                ("b.png".into(), Density(2.0)),
                ("c.png".into(), Density(3.5)),
            ]
        );
        assert_eq!(
            p(" a 240w,b 1024w "),
            vec![("a".into(), Width(240)), ("b".into(), Width(1024))]
        );
        assert_eq!(p("a"), vec![("a".into(), None)]);
        assert_eq!(p("a,,, b"), vec![("a".into(), None), ("b".into(), None)]);
        // A width with a future-compat height is a width; height alone is an error.
        assert_eq!(p("a 100w 50h"), vec![("a".into(), Width(100))]);
        assert_eq!(p("a 50h"), vec![]);
    }

    #[test]
    fn srcset_drops_invalid_candidates() {
        use Descriptor::*;
        for bad in [
            "a 1x 2x",
            "a 100w 1x",
            "a 0w",
            "a -1x",
            "a 1.5w",
            "a 1e",
            "a x",
            "a 1q",
            "a +1x",
            "a 1.x",
        ] {
            assert_eq!(
                p(&format!("{bad}, z 2x")),
                vec![("z".into(), Density(2.0))],
                "{bad}"
            );
        }
        assert_eq!(p("a 1e1x"), vec![("a".into(), Density(10.0))]);
        assert_eq!(p("a .5x"), vec![("a".into(), Density(0.5))]);
        // Parentheses keep commas and spaces inside one (invalid) descriptor.
        assert_eq!(p("a (x, y) 1x, b 2x"), vec![("b".into(), Density(2.0))]);
    }

    #[test]
    fn srcset_urls_keep_their_commas() {
        use Descriptor::*;
        assert_eq!(
            p("data:image/png;base64,AAA= 1x, b,c 2x"),
            vec![
                ("data:image/png;base64,AAA=".into(), Density(1.0)),
                ("b,c".into(), Density(2.0)),
            ]
        );
        // Trailing commas end the URL (and the candidate).
        assert_eq!(
            p("a.png,b.png 2x"),
            vec![("a.png,b.png".into(), Density(2.0))]
        );
        assert_eq!(
            p("a.png, b.png,"),
            vec![("a.png".into(), None), ("b.png".into(), None)]
        );
    }

    #[test]
    fn choose_takes_the_smallest_that_covers() {
        let set = [("a", 0.5), ("b", 1.25), ("c", 2.0), ("d", 1.0)];
        assert_eq!(choose(&set, 1.0), Some(3));
        assert_eq!(choose(&set, 1.1), Some(1));
        assert_eq!(choose(&set, 2.0), Some(2));
        // None covers: the densest.
        assert_eq!(choose(&set, 3.0), Some(2));
        assert_eq!(choose(&[], 1.0), None);
    }

    #[test]
    fn floats_follow_the_html_grammar() {
        for ok in ["1", "1.5", ".5", "-1", "1e3", "1E-3", "0.0"] {
            assert!(valid_float(ok), "{ok}");
        }
        for bad in ["", "1.", "+1", "e3", "1e", "1.5.", "--1", " 1"] {
            assert!(!valid_float(bad), "{bad}");
        }
    }
}

/// Selection in a document: the requests made, the image each node shows.
#[cfg(test)]
mod doc_tests {
    use std::sync::{Arc, Mutex};

    use blitz_traits::net::{NetHandler, NetProvider, Request};
    use blitz_traits::shell::{ColorScheme, Viewport};
    use markup5ever::{LocalName, QualName, ns};

    use crate::node::{ImageData, SpecialElementData};
    use crate::{Attribute, BaseDocument, DocumentConfig, NodeId};

    #[derive(Default)]
    struct Rec(Mutex<Vec<(String, Box<dyn NetHandler>)>>);

    impl NetProvider for Rec {
        fn fetch(&self, _doc: usize, request: Request, handler: Box<dyn NetHandler>) {
            self.0
                .lock()
                .unwrap()
                .push((request.url.to_string(), handler));
        }
    }

    struct T {
        doc: BaseDocument,
        net: Arc<Rec>,
        body: NodeId,
        /// Requests already looked at by `fetched`.
        seen: usize,
    }

    const BASE: &str = "http://x.test/";

    fn doc(width: u32, ratio: f32) -> T {
        let net = Arc::new(Rec::default());
        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(width, 600, 1.0, ColorScheme::Light)),
            base_url: Some(BASE.into()),
            net_provider: Some(net.clone()),
            image_pixel_ratio: Some(ratio),
            image_types: Some(|t| matches!(t, "image/jpeg" | "image/png")),
            ..Default::default()
        });
        let root = doc.root_node().id;
        let mut m = doc.mutate();
        let html = m.create_element(q("html"), vec![]);
        let body = m.create_element(q("body"), vec![]);
        m.append_children(html, &[body]);
        m.append_children(root, &[html]);
        drop(m);
        T {
            doc,
            net,
            body,
            seen: 0,
        }
    }

    fn q(tag: &str) -> QualName {
        QualName::new(None, ns!(html), LocalName::from(tag))
    }

    fn attr(name: &str) -> QualName {
        QualName::new(None, ns!(), LocalName::from(name))
    }

    impl T {
        fn el(&mut self, tag: &str, attrs: &[(&str, &str)]) -> NodeId {
            let attrs = attrs
                .iter()
                .map(|(n, v)| Attribute {
                    name: attr(n),
                    value: (*v).into(),
                })
                .collect();
            self.doc.mutate().create_element(q(tag), attrs)
        }

        /// Append `children` to `parent`, or to the body.
        fn add(&mut self, parent: Option<NodeId>, children: &[NodeId]) {
            let parent = parent.unwrap_or(self.body);
            self.doc.mutate().append_children(parent, children);
        }

        /// The URLs requested since the last call, relative to `BASE`.
        fn fetched(&mut self) -> Vec<String> {
            let all = self.net.0.lock().unwrap();
            let new = all[self.seen..]
                .iter()
                .map(|(u, _)| u.strip_prefix(BASE).unwrap_or(u).to_owned())
                .collect();
            self.seen = all.len();
            new
        }

        /// Answer the request for `url` with a `w` x `h` image.
        fn deliver(&mut self, url: &str, w: u32, h: u32) {
            let full = format!("{BASE}{url}");
            let handler = {
                let mut all = self.net.0.lock().unwrap();
                let i = all.iter().position(|(u, _)| *u == full).expect("requested");
                all.remove(i).1
            };
            self.seen -= 1;
            let rgba = Arc::new(vec![0u8; (w * h * 4) as usize]);
            handler.pixels(full, (w, h), (w, h), rgba);
            self.doc.handle_messages();
        }

        /// Answer the request for `url` as from `final_url`: a `w` x `h` image, or bytes that
        /// are no image.
        fn answer_as(&mut self, url: &str, final_url: &str, size: Option<(u32, u32)>) {
            let full = format!("{BASE}{url}");
            let handler = {
                let mut all = self.net.0.lock().unwrap();
                let i = all.iter().position(|(u, _)| *u == full).expect("requested");
                all.remove(i).1
            };
            self.seen -= 1;
            let final_url = format!("{BASE}{final_url}");
            match size {
                Some((w, h)) => {
                    let rgba = Arc::new(vec![0u8; (w * h * 4) as usize]);
                    handler.pixels(final_url, (w, h), (w, h), rgba);
                }
                None => handler.bytes(final_url, blitz_traits::net::Bytes::from_static(b"<html>")),
            }
            self.doc.handle_messages();
        }

        /// Fail the request for `url`.
        fn fail(&mut self, url: &str) {
            let full = format!("{BASE}{url}");
            let handler = {
                let mut all = self.net.0.lock().unwrap();
                let i = all.iter().position(|(u, _)| *u == full).expect("requested");
                all.remove(i).1
            };
            self.seen -= 1;
            handler.error(full, "HTTP 503".into());
            self.doc.handle_messages();
        }

        /// The natural size of the image `node` shows.
        fn shown(&self, node: NodeId) -> Option<(u32, u32)> {
            match &self.doc.get_node(node)?.element_data()?.special_data {
                SpecialElementData::Image(image) => match &**image {
                    ImageData::Raster(r) => Some((r.natural_width, r.natural_height)),
                    _ => None,
                },
                _ => None,
            }
        }

        fn resize(&mut self, width: u32) {
            self.doc
                .set_viewport(Viewport::new(width, 600, 1.0, ColorScheme::Light));
            self.doc.resolve(0.0);
        }
    }

    const WIDTHS: &str = "w240.jpg 240w, w320.jpg 320w, w480.jpg 480w, w640.jpg 640w, \
                          w800.jpg 800w, w1024.jpg 1024w";

    #[test]
    fn plain_src_loads_as_before() {
        let mut t = doc(1024, 1.0);
        let img = t.el("img", &[("src", "a.png")]);
        t.add(None, &[img]);
        assert_eq!(t.fetched(), ["a.png"]);
        t.deliver("a.png", 100, 50);
        assert_eq!(t.shown(img), Some((100, 50)));
        assert_eq!(t.doc.current_image_src(img), None);
    }

    #[test]
    fn x_descriptors_follow_the_pixel_ratio() {
        for (ratio, want, shown) in [
            (1.0, "a1.png", (200, 100)),
            (1.5, "a2.png", (100, 50)),
            (2.0, "a2.png", (100, 50)),
            (3.0, "a3.png", (67, 33)),
        ] {
            let mut t = doc(1024, ratio);
            let img = t.el(
                "img",
                &[("src", "a1.png"), ("srcset", "a2.png 2x, a3.png 3x")],
            );
            t.add(None, &[img]);
            assert_eq!(t.fetched(), [want], "ratio {ratio}");
            // A 200 x 100 image at its density.
            t.deliver(want, 200, 100);
            assert_eq!(t.shown(img), Some(shown), "ratio {ratio}");
        }
    }

    #[test]
    fn w_descriptors_use_sizes() {
        // 50vw of 1024 is 512 px: 640w (density 1.25) is the smallest that covers it.
        let mut t = doc(1024, 1.0);
        let img = t.el(
            "img",
            &[
                ("src", "w480.jpg"),
                ("srcset", WIDTHS),
                ("sizes", "(min-width: 768px) 50vw, 100vw"),
            ],
        );
        t.add(None, &[img]);
        assert_eq!(t.fetched(), ["w640.jpg"]);
        t.deliver("w640.jpg", 640, 360);
        assert_eq!(t.shown(img), Some((512, 288)));
        assert_eq!(t.doc.current_image_src(img), Some("http://x.test/w640.jpg"));

        // Under 768 px it is 100vw: 600 px needs 640w; 400 needs 480w; at 2x 400 needs 800w.
        for (width, ratio, want) in [
            (600, 1.0, "w640.jpg"),
            (400, 1.0, "w480.jpg"),
            (400, 2.0, "w800.jpg"),
        ] {
            let mut t = doc(width, ratio);
            let img = t.el(
                "img",
                &[
                    ("srcset", WIDTHS),
                    ("sizes", "(min-width: 768px) 50vw, 100vw"),
                ],
            );
            t.add(None, &[img]);
            assert_eq!(t.fetched(), [want], "{width} at {ratio}");
        }

        // No `sizes`: 100vw. A fixed length; one larger than every candidate takes the largest.
        for (sizes, want) in [
            (None, "w1024.jpg"),
            (Some("300px"), "w320.jpg"),
            (Some("2000px"), "w1024.jpg"),
        ] {
            let mut t = doc(1024, 1.0);
            let mut attrs = vec![("srcset", WIDTHS)];
            attrs.extend(sizes.map(|s| ("sizes", s)));
            let img = t.el("img", &attrs);
            t.add(None, &[img]);
            assert_eq!(t.fetched(), [want], "{sizes:?}");
        }
    }

    #[test]
    fn src_is_not_a_candidate_beside_widths() {
        let mut t = doc(1024, 1.0);
        let img = t.el(
            "img",
            &[
                ("src", "big.jpg"),
                ("srcset", "w240.jpg 240w"),
                ("sizes", "100px"),
            ],
        );
        t.add(None, &[img]);
        assert_eq!(t.fetched(), ["w240.jpg"]);
        // A srcset of only invalid candidates leaves `src`.
        let img = t.el(
            "img",
            &[("src", "a.png"), ("srcset", "b.png 0w, c.png 1x 2x")],
        );
        t.add(None, &[img]);
        assert_eq!(t.fetched(), ["a.png"]);
    }

    #[test]
    fn picture_takes_the_first_source_that_matches() {
        let mut t = doc(1024, 1.0);
        let picture = t.el("picture", &[]);
        let avif = t.el("source", &[("srcset", "a.avif"), ("type", "image/avif")]);
        let wide = t.el(
            "source",
            &[("srcset", "wide.jpg"), ("media", "(min-width: 2000px)")],
        );
        let empty = t.el(
            "source",
            &[("srcset", "x 0w"), ("media", "(min-width: 100px)")],
        );
        let mid = t.el(
            "source",
            &[
                ("srcset", "mid1.jpg 1x, mid2.jpg 2x"),
                ("media", "(max-width: 1100px)"),
                ("type", "image/jpeg; q=1"),
            ],
        );
        let img = t.el("img", &[("src", "fallback.png")]);
        t.add(Some(picture), &[avif, wide, empty, mid, img]);
        t.add(None, &[picture]);
        assert_eq!(t.fetched(), ["mid1.jpg"]);

        // Wider than 1100 px nothing matches: the img's own src (art direction switches).
        t.resize(1200);
        assert_eq!(t.fetched(), ["fallback.png"]);

        // A picture with nothing to show yet still follows the viewport.
        let mut t = doc(1024, 1.0);
        let picture = t.el("picture", &[]);
        let s = t.el(
            "source",
            &[("srcset", "wide.jpg"), ("media", "(min-width: 1100px)")],
        );
        let img = t.el("img", &[]);
        t.add(Some(picture), &[s, img]);
        t.add(None, &[picture]);
        assert_eq!(t.fetched(), Vec::<String>::new());
        assert_eq!(t.doc.current_image_src(img), None);
        t.resize(1200);
        assert_eq!(t.fetched(), ["wide.jpg"]);
        // A source with sizes: its own, not the img's; without: the img's.
        let mut t = doc(1024, 1.0);
        let picture = t.el("picture", &[]);
        let s = t.el("source", &[("srcset", WIDTHS), ("sizes", "240px")]);
        let img = t.el("img", &[("sizes", "1000px"), ("srcset", WIDTHS)]);
        t.add(Some(picture), &[s, img]);
        t.add(None, &[picture]);
        assert_eq!(t.fetched(), ["w240.jpg"]);
        t.doc.mutate().clear_attribute(s, attr("sizes"));
        assert_eq!(t.fetched(), ["w1024.jpg"]);
        t.doc.mutate().set_attribute(img, attr("sizes"), "400px");
        assert_eq!(t.fetched(), ["w480.jpg"]);
    }

    #[test]
    fn scripts_switch_srcset_and_sources() {
        // A lazy loader: data-srcset copied to srcset later.
        let mut t = doc(1024, 1.0);
        let img = t.el(
            "img",
            &[
                ("src", "placeholder.png"),
                ("data-srcset", WIDTHS),
                ("sizes", "300px"),
            ],
        );
        t.add(None, &[img]);
        assert_eq!(t.fetched(), ["placeholder.png"]);
        t.doc.mutate().set_attribute(img, attr("srcset"), WIDTHS);
        assert_eq!(t.fetched(), ["w320.jpg"]);
        // The placeholder arrives late: it is not shown over the selection.
        t.deliver("placeholder.png", 1, 1);
        assert_eq!(t.shown(img), None);
        t.deliver("w320.jpg", 320, 180);
        assert_eq!(t.shown(img), Some((300, 169)));
        // `sizes` changed by script: chosen again.
        t.doc.mutate().set_attribute(img, attr("sizes"), "700px");
        assert_eq!(t.fetched(), ["w800.jpg"]);
        // Removing srcset: back to src (in the image cache, so no request).
        t.doc.mutate().clear_attribute(img, attr("srcset"));
        assert_eq!(t.fetched(), Vec::<String>::new());
        assert_eq!(t.shown(img), Some((1, 1)));

        // A picture built by script, then a source inserted before the img.
        let mut t = doc(1024, 1.0);
        let picture = t.el("picture", &[]);
        let img = t.el("img", &[("src", "a.png")]);
        t.add(Some(picture), &[img]);
        t.add(None, &[picture]);
        assert_eq!(t.fetched(), ["a.png"]);
        let s = t.el("source", &[("srcset", "b.jpg")]);
        t.doc.mutate().insert_nodes_before(img, &[s]);
        assert_eq!(t.fetched(), ["b.jpg"]);
        // Its media set by script so it no longer matches: back to a.png (still pending).
        t.doc
            .mutate()
            .set_attribute(s, attr("media"), "(max-width: 10px)");
        assert_eq!(t.fetched(), Vec::<String>::new());
        assert_eq!(t.doc.current_image_src(img), Some("http://x.test/a.png"));
        t.deliver("b.jpg", 10, 10);
        assert_eq!(t.shown(img), None);
        t.deliver("a.png", 20, 10);
        assert_eq!(t.shown(img), Some((20, 10)));
        // The source removed: still a.png, nothing fetched.
        t.doc.mutate().remove_node(s);
        assert_eq!(t.fetched(), Vec::<String>::new());
    }

    #[test]
    fn resize_fetches_only_to_grow() {
        let mut t = doc(1024, 1.0);
        let img = t.el("img", &[("srcset", WIDTHS)]);
        t.add(None, &[img]);
        assert_eq!(t.fetched(), ["w1024.jpg"]);
        t.deliver("w1024.jpg", 1024, 512);
        assert_eq!(t.shown(img), Some((1024, 512)));
        // Narrower: the larger image is kept, at its new density (laid out at 100vw).
        t.resize(500);
        assert_eq!(t.fetched(), Vec::<String>::new());
        assert_eq!(
            t.doc.current_image_src(img),
            Some("http://x.test/w1024.jpg")
        );
        assert_eq!(t.shown(img), Some((500, 250)));
        // Wider than it covers: the larger candidate is fetched; the old image shows meanwhile.
        let mut t = doc(300, 1.0);
        let img = t.el("img", &[("srcset", WIDTHS)]);
        t.add(None, &[img]);
        assert_eq!(t.fetched(), ["w320.jpg"]);
        t.deliver("w320.jpg", 320, 160);
        t.resize(700);
        assert_eq!(t.fetched(), ["w800.jpg"]);
        assert_eq!(
            t.shown(img),
            Some((300, 150)),
            "the old image until the new one arrives"
        );
        // The pixel ratio counts as a change of environment: at 2x none covers 700 px, so
        // the largest.
        t.doc.set_image_pixel_ratio(Some(2.0));
        assert_eq!(t.fetched(), ["w1024.jpg"]);
        t.deliver("w800.jpg", 800, 400);
        assert_eq!(t.shown(img), Some((300, 150)), "w800 arrived too late");
        t.deliver("w1024.jpg", 1024, 512);
        assert_eq!(t.shown(img), Some((700, 350)));
    }

    #[test]
    fn a_failed_image_is_fetched_again_when_chosen_again() {
        let mut t = doc(1024, 1.0);
        let img = t.el("img", &[("srcset", "a.png 1x, b.png 2x")]);
        let plain = t.el("img", &[("src", "p.png")]);
        t.add(None, &[img, plain]);
        assert_eq!(t.fetched(), ["a.png", "p.png"]);
        t.fail("a.png");
        t.fail("p.png");
        // The page sets the same srcset again (a retry) and a new src: both fetch.
        t.doc
            .mutate()
            .set_attribute(img, attr("srcset"), "a.png 1x, b.png 2x");
        t.doc.mutate().set_attribute(plain, attr("src"), "p.png");
        assert_eq!(t.fetched(), ["a.png", "p.png"]);
        // A resize that chooses the same failed candidate does not fetch it again.
        t.fail("a.png");
        t.resize(900);
        assert_eq!(t.fetched(), Vec::<String>::new());
        t.doc
            .mutate()
            .set_attribute(img, attr("srcset"), "a.png 1x, b.png 2x");
        assert_eq!(t.fetched(), ["a.png"]);
        t.deliver("a.png", 10, 10);
        assert_eq!(t.shown(img), Some((10, 10)));
    }

    #[test]
    fn an_image_answered_from_another_url_is_filed_under_the_one_asked_for() {
        // A provider that followed a redirect answers with the final URL.
        let mut t = doc(1024, 1.0);
        let img = t.el("img", &[("srcset", "old.png 1x")]);
        let plain = t.el("img", &[("src", "plain.png")]);
        t.add(None, &[img, plain]);
        assert_eq!(t.fetched(), ["old.png", "plain.png"]);
        t.answer_as("old.png", "new.png", Some((8, 4)));
        assert_eq!(t.shown(img), Some((8, 4)));
        // An undecodable body behind a redirect fails the URL asked for, so it can be retried.
        t.answer_as("plain.png", "elsewhere.html", None);
        t.doc
            .mutate()
            .set_attribute(plain, attr("src"), "plain.png");
        assert_eq!(t.fetched(), ["plain.png"]);
    }

    #[test]
    fn one_url_two_densities() {
        let mut t = doc(1024, 1.0);
        let a = t.el("img", &[("srcset", "p.png 2x")]);
        let b = t.el("img", &[("src", "p.png")]);
        t.add(None, &[a, b]);
        assert_eq!(t.fetched(), ["p.png"]);
        t.deliver("p.png", 100, 100);
        assert_eq!(t.shown(a), Some((50, 50)));
        assert_eq!(t.shown(b), Some((100, 100)));
    }
}
