//! An implementation for Html5ever's sink trait, allowing us to parse HTML into a DOM.

use html5ever::ParseOpts;
use html5ever::tokenizer::TokenizerOpts;
use html5ever::tree_builder::TreeBuilderOpts;
use std::borrow::Cow;
use std::cell::{Cell, Ref, RefCell, RefMut};

use blitz_dom::node::Attribute;
use blitz_dom::{DocumentMutator, HtmlParserProvider, NodeId};
use html5ever::{
    QualName,
    tendril::{StrTendril, TendrilSink},
    tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeSink},
};

/// Convert an html5ever Attribute which uses tendril for its value to a blitz Attribute
/// which uses String.
fn html5ever_to_blitz_attr(attr: html5ever::Attribute) -> Attribute {
    Attribute {
        name: attr.name,
        value: attr.value.to_string(),
    }
}

#[derive(Copy, Clone, Default, Debug)]
pub struct HtmlProvider;

impl HtmlParserProvider for HtmlProvider {
    fn parse_inner_html<'m2, 'doc2>(
        &self,
        mutr: &'m2 mut DocumentMutator<'doc2>,
        element_id: NodeId,
        html: &str,
    ) {
        DocumentHtmlParser::parse_inner_html_into_mutator(mutr, element_id, html);
    }

    fn parse_document(
        &self,
        html: &str,
        config: blitz_dom::DocumentConfig,
    ) -> Box<dyn blitz_dom::Document> {
        Box::new(crate::HtmlDocument::from_html(html, config))
    }
}

pub struct DocumentHtmlParser<'m, 'doc> {
    document_mutator: RefCell<&'m mut DocumentMutator<'doc>>,

    /// Errors that occurred during parsing.
    pub errors: RefCell<Vec<Cow<'static, str>>>,

    /// The document's quirks mode.
    pub quirks_mode: Cell<QuirksMode>,
    pub is_xml: bool,

    /// What has been parsed so far, for [`parse_into_mutator_until`](Self::parse_into_mutator_until).
    progress: Cell<ParseProgress>,
}

/// How much of a document has been parsed: passed to the stop callback of
/// [`DocumentHtmlParser::parse_into_mutator_until`].
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct ParseProgress {
    /// Input bytes fed to the parser.
    pub input_bytes: usize,
    /// Nodes created: elements, text nodes and comments.
    pub nodes: usize,
    /// Elements that make a box of their own under the UA stylesheet: every element except
    /// inline text markup (`span`, `a`, `b`, ...) and unrendered head content. A box costs
    /// layout memory (a block's text layout, Taffy's per-box data) on top of its node.
    pub boxes: usize,
    /// Text appended outside `<style>` and `<script>`, in bytes.
    pub text_bytes: usize,
    /// Text appended inside `<style>` (inline CSS), in bytes.
    pub style_bytes: usize,
    /// `{` in that text: about one per CSS rule, the unit stylesheet memory scales with.
    pub style_rules: usize,
    /// Layout text beyond the first [`LONG_TEXT_BYTES`] of a single text node, in bytes. One huge
    /// block of text (a long `<pre>`) costs far more per byte to lay out and paint than
    /// the same text in many blocks, so a caller budgeting memory can charge it extra.
    pub long_text_bytes: usize,
    /// `<link rel=stylesheet>` elements: their sheets load later, so a caller budgeting
    /// memory can reserve room for them.
    pub stylesheet_links: usize,
}

/// Length of a text node from which [`ParseProgress::long_text_bytes`] counts.
pub const LONG_TEXT_BYTES: usize = 16 * 1024;

/// Elements that make no box of their own under the UA stylesheet; see [`ParseProgress::boxes`].
const NO_BOX: [&str; 44] = [
    "a", "abbr", "b", "bdi", "bdo", "big", "br", "cite", "code", "data", "dfn", "em", "font", "i",
    "kbd", "mark", "nobr", "q", "rp", "rt", "ruby", "s", "samp", "small", "span", "strike",
    "strong", "sub", "sup", "time", "tt", "u", "var", "wbr", "html", "head", "meta", "link",
    "script", "style", "title", "base", "noscript", "template",
];

/// Input fed to the parser between two stop checks: 0.5-1 KB, ending just before a `<` when
/// there is one, so a stop usually falls between tags (a `<` in an attribute, comment or
/// script can still cut one; the unfinished token is then dropped).
const CHUNK_BYTES: usize = 512;

impl<'m, 'doc> DocumentHtmlParser<'m, 'doc> {
    #[track_caller]
    /// Get a mutable borrow of the DocumentMutator
    fn mutr(&self) -> RefMut<'_, &'m mut DocumentMutator<'doc>> {
        self.document_mutator.borrow_mut()
    }
}

impl<'m, 'doc> DocumentHtmlParser<'m, 'doc> {
    pub fn new(mutr: &'m mut DocumentMutator<'doc>) -> DocumentHtmlParser<'m, 'doc> {
        DocumentHtmlParser {
            document_mutator: RefCell::new(mutr),
            errors: RefCell::new(Vec::new()),
            quirks_mode: Cell::new(QuirksMode::NoQuirks),
            is_xml: false,
            progress: Cell::new(ParseProgress::default()),
        }
    }

    fn count(&self, f: impl FnOnce(&mut ParseProgress)) {
        let mut p = self.progress.get();
        f(&mut p);
        self.progress.set(p);
    }

    /// After `added` bytes were appended to text node `id`: count what lies past
    /// `LONG_TEXT_BYTES`.
    fn count_long_text(&self, id: NodeId, added: usize) {
        let len = self
            .document_mutator
            .borrow()
            .doc
            .get_node(id)
            .and_then(|n| n.text_data())
            .map_or(0, |t| t.content.len());
        let long = len.saturating_sub(LONG_TEXT_BYTES).min(added);
        self.count(|p| p.long_text_bytes += long);
    }

    /// Count text appended to `parent`; returns whether it is layout text (not CSS or script).
    fn count_text(&self, parent: NodeId, text: &str) -> bool {
        let len = text.len();
        let rules = text.bytes().filter(|&b| b == b'{').count();
        let kind = self
            .document_mutator
            .borrow()
            .element_name(parent)
            .map(|n| n.local.clone());
        let kind = kind.as_ref().map(|l| l.as_ref());
        self.count(|p| match kind {
            Some("style") => {
                p.style_bytes += len;
                p.style_rules += rules;
            }
            Some("script") => {}
            _ => p.text_bytes += len,
        });
        !matches!(kind, Some("style" | "script"))
    }

    /// Detects documents without an XML or DOCTYPE declaration whose root `<html>` element
    /// declares the XHTML namespace (e.g. `<html xmlns="http://www.w3.org/1999/xhtml">`)
    fn root_element_has_xhtml_namespace(html: &str) -> bool {
        let rest = html.trim_start_matches('\u{feff}').trim_start();
        let Some(rest) = rest.strip_prefix("<html") else {
            return false;
        };
        let Some(tag_end) = rest.find('>') else {
            return false;
        };
        rest[..tag_end].contains("xmlns=\"http://www.w3.org/1999/xhtml\"")
            || rest[..tag_end].contains("xmlns='http://www.w3.org/1999/xhtml'")
    }

    pub fn parse_into_mutator<'a, 'd>(mutr: &'a mut DocumentMutator<'d>, html: &str) {
        Self::parse_into_mutator_until(mutr, html, |_| false);
    }

    /// Like [`parse_into_mutator`](Self::parse_into_mutator), but feeds the input in chunks
    /// and calls `stop` after each one (the last included). Once it returns `true`, the rest of the input is
    /// dropped and the parser finishes as if the document ended there: open elements are
    /// closed, and everything already parsed (including `<style>` and `<link>` in the head)
    /// stays. Returns whether the parse stopped early.
    ///
    /// The stop is checked about every 512 bytes of input, just before a `<`: tag-dense markup
    /// such as `<p>x<p>x` makes a box every 4 bytes, so a check every 4 KB let a caller's
    /// budget overshoot by 1000 boxes. It can fall inside the text of a `<style>`, which is
    /// then cut short too. XHTML documents are parsed whole.
    pub fn parse_into_mutator_until<'a, 'd>(
        mutr: &'a mut DocumentMutator<'d>,
        html: &str,
        mut stop: impl FnMut(&ParseProgress) -> bool,
    ) -> bool {
        let is_xhtml_doc = html.starts_with("<?xml")
            || html.starts_with("<!DOCTYPE") && {
                let first_line = html.lines().next().unwrap();
                first_line.contains("XHTML") || first_line.contains("xhtml")
            }
            || Self::root_element_has_xhtml_namespace(html);

        if is_xhtml_doc {
            Self::parse_xml_into_mutator(mutr, html);
        } else {
            // Parse as HTML
            // With scripting on, `<noscript>` is raw text (DocumentConfig::scripting).
            let scripting_enabled = mutr.doc.scripting_enabled();
            let mut sink = DocumentHtmlParser::new(mutr);
            sink.is_xml = false;
            let opts = ParseOpts {
                tokenizer: TokenizerOpts::default(),
                tree_builder: TreeBuilderOpts {
                    exact_errors: false,
                    scripting_enabled,
                    iframe_srcdoc: false,
                    drop_doctype: true,
                    quirks_mode: QuirksMode::NoQuirks,
                },
            };
            let mut parser = html5ever::parse_document(sink, opts);
            let mut pos = 0;
            let mut stopped = false;
            while pos < html.len() {
                // Search bytes: `pos + CHUNK_BYTES` may fall inside a character, but a
                // '<' byte is always a char boundary. Text without a '<' (a long <pre>)
                // is cut after another chunk at a char boundary, so stops stay frequent.
                let from = (pos + CHUNK_BYTES).min(html.len());
                let limit = (from + CHUNK_BYTES).min(html.len());
                let end = match html.as_bytes()[from..limit].iter().position(|&b| b == b'<') {
                    Some(i) => from + i,
                    None => (limit..=html.len())
                        .find(|&i| html.is_char_boundary(i))
                        .unwrap_or(html.len()),
                };
                parser.process(StrTendril::from_slice(&html[pos..end]));
                pos = end;
                let sink = &parser.tokenizer.sink.sink;
                sink.count(|p| p.input_bytes = pos);
                // Called after the last chunk too, so the caller sees the final counts.
                if stop(&sink.progress.get()) && pos < html.len() {
                    stopped = true;
                    break;
                }
            }
            parser.finish();
            return stopped;
        }
        false
    }

    /// Parse the input as XML (XHTML), regardless of its content.
    ///
    /// [`parse_into_mutator`](Self::parse_into_mutator) sniffs the content to decide between HTML
    /// and XML parsing, but the sniffing cannot detect all XHTML documents (e.g. ones with an
    /// `<!DOCTYPE html>` doctype). Callers which know the document is XHTML from out-of-band
    /// information (a `Content-Type` header or an `.xht`/`.xhtml` file extension) should use
    /// this method instead.
    pub fn parse_xml_into_mutator<'a, 'd>(mutr: &'a mut DocumentMutator<'d>, xml: &str) {
        let mut sink = DocumentHtmlParser::new(mutr);
        sink.is_xml = true;
        xml5ever::driver::parse_document(sink, Default::default())
            .from_utf8()
            .read_from(&mut xml.as_bytes())
            .unwrap();
    }

    pub fn parse_inner_html_into_mutator<'a, 'd>(
        mutr: &'a mut DocumentMutator<'d>,
        element_id: NodeId,
        html: &str,
    ) {
        let scripting_enabled = mutr.doc.scripting_enabled();
        let sink = DocumentHtmlParser::new(mutr);

        let opts = ParseOpts {
            tokenizer: TokenizerOpts::default(),
            tree_builder: TreeBuilderOpts {
                exact_errors: false,
                scripting_enabled,
                iframe_srcdoc: false,
                drop_doctype: true,
                quirks_mode: QuirksMode::NoQuirks,
            },
        };
        html5ever::driver::parse_fragment_for_element(sink, opts, element_id, false, None)
            .from_utf8()
            .read_from(&mut html.as_bytes())
            .unwrap();

        // html5ever creates a new fragment root node under the document node and parses the nodes into that fragment root.
        // So here we move the children of the fragment root to element_id and then drop the fragment root.
        let document_id = mutr.doc.root_node().id;
        let fragment_root_id = mutr.last_child_id(document_id).unwrap();
        let child_ids = mutr.child_ids(fragment_root_id);
        mutr.append_children(element_id, &child_ids);
        mutr.remove_and_drop_node(fragment_root_id);
    }
}

impl<'m, 'doc> TreeSink for DocumentHtmlParser<'m, 'doc> {
    type Output = ();

    // we use the ID of the nodes in the tree as the handle
    type Handle = NodeId;

    type ElemName<'a>
        = Ref<'a, QualName>
    where
        Self: 'a;

    fn finish(self) -> Self::Output {
        #[cfg(feature = "tracing")]
        for error in self.errors.borrow().iter() {
            tracing::error!("{error}");
        }
    }

    fn parse_error(&self, msg: Cow<'static, str>) {
        self.errors.borrow_mut().push(msg);
    }

    fn get_document(&self) -> Self::Handle {
        self.document_mutator.borrow().doc.root_node().id
    }

    fn elem_name<'a>(&'a self, target: &'a Self::Handle) -> Self::ElemName<'a> {
        Ref::map(self.document_mutator.borrow(), |docm| {
            docm.element_name(*target)
                .expect("TreeSink::elem_name called on a node which is not an element!")
        })
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<html5ever::Attribute>,
        _flags: ElementFlags,
    ) -> Self::Handle {
        let attrs: Vec<Attribute> = attrs.into_iter().map(html5ever_to_blitz_attr).collect();
        let sheet = &*name.local == "link"
            && attrs.iter().any(|a| {
                &*a.name.local == "rel"
                    && a.value
                        .split_ascii_whitespace()
                        .any(|v| v.eq_ignore_ascii_case("stylesheet"))
            });
        let boxed = !NO_BOX.contains(&&*name.local);
        self.count(|p| {
            p.nodes += 1;
            p.boxes += usize::from(boxed);
            p.stylesheet_links += usize::from(sheet);
        });
        self.mutr().create_element(name, attrs)
    }

    fn create_comment(&self, text: StrTendril) -> Self::Handle {
        self.count(|p| p.nodes += 1);
        self.mutr().create_comment_node(&text)
    }

    fn create_pi(&self, _target: StrTendril, _data: StrTendril) -> Self::Handle {
        self.mutr().create_comment_node("")
    }

    fn append(&self, parent_id: &Self::Handle, child: NodeOrText<Self::Handle>) {
        match child {
            NodeOrText::AppendNode(id) => self.mutr().append_children(*parent_id, &[id]),
            // If content to append is text, first attempt to append it to the last child of parent.
            // Else create a new text node and append it to the parent
            NodeOrText::AppendText(text) => {
                let layout_text = self.count_text(*parent_id, &text);
                let last_child_id = self.mutr().last_child_id(*parent_id);
                let has_appended = if let Some(id) = last_child_id {
                    self.mutr().append_text_to_node(id, &text).is_ok()
                } else {
                    false
                };
                if has_appended {
                    if layout_text {
                        self.count_long_text(last_child_id.unwrap(), text.len());
                    }
                } else {
                    self.count(|p| p.nodes += 1);
                    let new_child_id = self.mutr().create_text_node(&text);
                    self.mutr().append_children(*parent_id, &[new_child_id]);
                }
            }
        }
    }

    // Note: The tree builder promises we won't have a text node after the insertion point.
    // https://github.com/servo/html5ever/blob/main/rcdom/lib.rs#L338
    fn append_before_sibling(&self, sibling_id: &Self::Handle, new_node: NodeOrText<Self::Handle>) {
        match new_node {
            NodeOrText::AppendNode(id) => self.mutr().insert_nodes_before(*sibling_id, &[id]),
            // If content to append is text, first attempt to append it to the node before sibling_node
            // Else create a new text node and insert it before sibling_node
            NodeOrText::AppendText(text) => {
                let parent = self.document_mutator.borrow().parent_id(*sibling_id);
                if let Some(parent) = parent {
                    self.count_text(parent, &text);
                }
                let previous_sibling_id = self.mutr().previous_sibling_id(*sibling_id);
                let has_appended = if let Some(id) = previous_sibling_id {
                    self.mutr().append_text_to_node(id, &text).is_ok()
                } else {
                    false
                };
                if !has_appended {
                    self.count(|p| p.nodes += 1);
                    let new_child_id = self.mutr().create_text_node(&text);
                    self.mutr()
                        .insert_nodes_before(*sibling_id, &[new_child_id]);
                }
            }
        };
    }

    fn append_based_on_parent_node(
        &self,
        element: &Self::Handle,
        prev_element: &Self::Handle,
        child: NodeOrText<Self::Handle>,
    ) {
        if self.mutr().node_has_parent(*element) {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        _name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
        // Ignore. We don't care about the DOCTYPE for now.
    }

    fn get_template_contents(&self, target: &Self::Handle) -> Self::Handle {
        // Parse a template element's children into its (detached, inert)
        // "template contents" fragment node rather than into the element itself
        self.mutr().template_contents(*target)
    }

    fn same_node(&self, x: &Self::Handle, y: &Self::Handle) -> bool {
        x == y
    }

    fn set_quirks_mode(&self, mode: QuirksMode) {
        self.quirks_mode.set(mode);
    }

    fn add_attrs_if_missing(&self, target: &Self::Handle, attrs: Vec<html5ever::Attribute>) {
        let attrs = attrs.into_iter().map(html5ever_to_blitz_attr).collect();
        self.mutr().add_attrs_if_missing(*target, attrs);
    }

    fn remove_from_parent(&self, target: &Self::Handle) {
        self.mutr().remove_node(*target);
    }

    fn reparent_children(&self, old_parent_id: &Self::Handle, new_parent_id: &Self::Handle) {
        self.mutr()
            .reparent_children(*old_parent_id, *new_parent_id);
    }
}

#[test]
fn parses_some_html() {
    use blitz_dom::{BaseDocument, DocumentConfig};

    let html = "<!DOCTYPE html><html><body><h1>hello world</h1></body></html>";
    let mut doc = BaseDocument::new(DocumentConfig::default());
    let mut mutr = doc.mutate();
    let sink = DocumentHtmlParser::new(&mut mutr);

    html5ever::parse_document(sink, Default::default())
        .from_utf8()
        .read_from(&mut html.as_bytes())
        .unwrap();

    drop(mutr);
    doc.print_tree()

    // Now our tree should have some nodes in it
}

#[cfg(test)]
mod until_tests {
    use crate::HtmlDocument;
    use blitz_dom::DocumentConfig;

    fn page(paragraphs: usize) -> String {
        let mut html = String::from(
            "<!DOCTYPE html><html><head><style>p { color: red }</style></head><body><table><tr><td><ul>",
        );
        for i in 0..paragraphs {
            html.push_str(&format!(
                "<li><p>paragraphe n° <b>{i}</b> — à la fin</p></li>"
            ));
        }
        html.push_str("</ul></td></tr></table><p id=last>end</p></body></html>");
        html
    }

    #[test]
    fn never_stopping_parses_the_whole_page() {
        let html = page(2000);
        let whole = HtmlDocument::from_html(&html, DocumentConfig::default());
        let (until, stopped) =
            HtmlDocument::from_html_until(&html, DocumentConfig::default(), |_| false);
        assert!(!stopped);
        assert_eq!(whole.tree().len(), until.tree().len());
        assert!(until.get_element_by_id("last").is_some());
    }

    #[test]
    fn stopping_keeps_the_head_and_a_valid_prefix() {
        let html = page(2000);
        let mut checks = 0;
        let (doc, stopped) = HtmlDocument::from_html_until(&html, DocumentConfig::default(), |p| {
            checks += 1;
            assert!(p.input_bytes > 0 && p.nodes > 0);
            p.nodes > 1000
        });
        let mut last = Default::default();
        HtmlDocument::from_html_until(&html, DocumentConfig::default(), |p| {
            last = *p;
            false
        });
        assert_eq!((last.style_rules, last.stylesheet_links), (1, 0));
        // Boxes: body, table, tbody, tr, td, ul, the 2000 li and p, and the last p; not b.
        assert_eq!(last.boxes, 6 + 4000 + 1);
        assert!(stopped);
        let nodes = doc.tree().len();
        assert!(
            nodes > 1000 && nodes < 1100,
            "{nodes} nodes after {checks} checks"
        );
        assert!(doc.get_element_by_id("last").is_none());
        // The head's stylesheet was processed, and every node is attached to the tree.
        assert_eq!(doc.author_stylesheets().count(), 1);
        for (id, node) in doc.tree().iter() {
            if id != doc.root_node().id && node.parent.is_none() {
                panic!("node {id} is detached");
            }
        }
    }

    #[test]
    fn long_text_without_tags_is_still_checked_often() {
        let html = format!(
            "<!DOCTYPE html><body><pre>{}</pre></body>",
            "é ".repeat(250_000)
        );
        let mut checks = 0;
        let (doc, stopped) = HtmlDocument::from_html_until(&html, DocumentConfig::default(), |p| {
            checks += 1;
            p.text_bytes > 100_000
        });
        assert!(stopped);
        assert!(checks > 50 && checks < 250, "{checks} checks");
        let text: usize = doc
            .tree()
            .iter()
            .filter_map(|(_, n)| n.text_data().map(|t| t.content.len()))
            .sum();
        assert!(text < 120_000, "{text} bytes of text kept");
        let mut last = Default::default();
        HtmlDocument::from_html_until(&html, DocumentConfig::default(), |p| {
            last = *p;
            false
        });
        assert_eq!(last.long_text_bytes, 750_000 - super::LONG_TEXT_BYTES);
        let css = format!(
            "<style>{}</style><p>x</p>",
            "p { color: red }
"
            .repeat(5000)
        );
        HtmlDocument::from_html_until(&css, DocumentConfig::default(), |p| {
            last = *p;
            false
        });
        assert_eq!((last.long_text_bytes, last.style_rules), (0, 5000));
        // The 85 KB of CSS spans several chunks but stays one text node, unchanged.
        let doc = HtmlDocument::from_html(&css, DocumentConfig::default());
        let texts: Vec<_> = doc
            .tree()
            .iter()
            .filter_map(|(_, n)| n.text_data().map(|t| t.content.clone()))
            .collect();
        assert_eq!(texts.len(), 2, "style split into several text nodes");
        assert!(
            texts.contains(
                &"p { color: red }
"
                .repeat(5000)
            )
        );
    }
}

#[cfg(test)]
mod scripting_tests {
    use crate::{DocumentHtmlParser, HtmlDocument};
    use blitz_dom::DocumentConfig;

    const PAGE: &str = "<!DOCTYPE html><body><noscript><p id=n>Enable <b>scripts</b></p></noscript><div id=d></div></body>";

    fn doc(scripting: bool) -> blitz_dom::BaseDocument {
        let config = DocumentConfig {
            scripting,
            ..Default::default()
        };
        HtmlDocument::from_html(PAGE, config).into_inner()
    }

    fn noscript_html(doc: &blitz_dom::BaseDocument) -> String {
        let n = doc.query_selector("noscript").unwrap().unwrap();
        doc.get_node(n).unwrap().outer_html()
    }

    #[test]
    fn noscript_is_markup_without_scripting() {
        let doc = doc(false);
        assert!(!doc.scripting_enabled());
        assert!(doc.get_element_by_id("n").is_some());
        assert_eq!(
            noscript_html(&doc),
            "<noscript><p id=\"n\">Enable <b>scripts</b></p></noscript>"
        );
    }

    #[test]
    fn noscript_is_raw_text_with_scripting_in_documents_and_fragments() {
        let mut doc = doc(true);
        assert!(doc.scripting_enabled());
        assert!(doc.get_element_by_id("n").is_none());
        assert_eq!(
            noscript_html(&doc),
            "<noscript><p id=n>Enable <b>scripts</b></p></noscript>"
        );
        let d = doc.get_element_by_id("d").unwrap();
        let mut mutr = doc.mutate();
        DocumentHtmlParser::parse_inner_html_into_mutator(
            &mut mutr,
            d,
            "<noscript><i id=i>x</i></noscript>",
        );
        drop(mutr);
        assert!(doc.get_element_by_id("i").is_none());
    }
}
