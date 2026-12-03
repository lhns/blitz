//! `:host-context()` support by rewriting, since selectors 0.24 does not parse it and drops
//! any rule that uses it.
//!
//! Stylo can't express `:host-context(X)` itself: `:host()` takes a compound selector
//! (`:host(:is(X *))` loses its complex branch to forgiving parsing), and combinators left of
//! `:host` never match, since the host has no parent in its shadow tree's context.
//!
//! So `:host-context(X)` becomes `:host(:state(--eb-host-context-<hash of X>))`, and X goes
//! into the document's registry (shared with its in-flight stylesheet loads, which parse off
//! the document; dropped with them). Before styling, the document sets that hidden state on
//! each host where the host or a shadow-including ancestor matches X (see
//! `BaseDocument::flush_host_context`). The hidden states are not part of the embedder's
//! custom-state API. The registry is page-controlled, so it is bounded: past
//! [`MAX_ARGS`] arguments, or for an argument longer than [`MAX_ARG_LEN`], the rule is left
//! as written and Stylo drops it.

use std::hash::{Hash, Hasher};
use std::sync::Mutex;

use cssparser::{ParseError, Parser, Token};
use style::Atom;

/// Prefix of the hidden custom states that stand for `:host-context()` arguments.
pub(crate) const STATE_PREFIX: &str = "--eb-host-context-";

/// The most distinct `:host-context()` arguments a document registers.
pub const MAX_ARGS: usize = 256;
/// The longest `:host-context()` argument registered, in bytes.
pub const MAX_ARG_LEN: usize = 1024;
/// What an entry holds beside its text: its state's name and atom, and the parsed selector
/// the document keeps for it (counted at twice the text).
const ENTRY_OVERHEAD: usize = 128;

/// A document's `(hidden state, X)` for every distinct `:host-context(X)` its sheets used.
#[derive(Default)]
pub struct HostContextRegistry {
    entries: Mutex<Vec<(Atom, Box<str>)>>,
}

impl HostContextRegistry {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(Atom, Box<str>)>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The number of registered arguments.
    pub(crate) fn len(&self) -> usize {
        self.lock().len()
    }

    /// The registered entries from index `from` on.
    pub(crate) fn entries_from(&self, from: usize) -> Vec<(Atom, Box<str>)> {
        self.lock().get(from..).map_or(Vec::new(), <[_]>::to_vec)
    }

    /// Heap the registry and the document's parsed arguments hold (an estimate).
    pub(crate) fn bytes(&self) -> usize {
        self.lock()
            .iter()
            .map(|(_, inner)| ENTRY_OVERHEAD + 3 * inner.len())
            .sum()
    }

    /// The hidden state standing for `:host-context(inner)`, registering it; None past the
    /// bounds.
    fn state_for(&self, inner: &str) -> Option<String> {
        if inner.len() > MAX_ARG_LEN {
            return None;
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        inner.hash(&mut hasher);
        let name = format!("{STATE_PREFIX}{:016x}", hasher.finish());
        let mut entries = self.lock();
        if !entries.iter().any(|(state, _)| **state == name) {
            if entries.len() >= MAX_ARGS {
                return None;
            }
            entries.push((Atom::from(name.as_str()), inner.into()));
        }
        Some(name)
    }
}

/// Rewrites every `:host-context(X)` in `css`, registering X with `registry`. Returns None
/// when there is nothing to rewrite.
pub(crate) fn rewrite_host_context(css: &str, registry: &HostContextRegistry) -> Option<String> {
    if !contains_ignore_ascii_case(css, "host-context") {
        return None;
    }
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut parser = Parser::new(css);
    collect(&mut parser, css, registry, &mut edits);
    if edits.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(css.len() + edits.len() * 16);
    let mut last = 0;
    for (start, end, replacement) in edits {
        out.push_str(&css[last..start]);
        out.push_str(&replacement);
        last = end;
    }
    out.push_str(&css[last..]);
    Some(out)
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

/// Records (start, end, replacement) byte ranges for `:host-context(...)` at any nesting.
fn collect(
    input: &mut Parser<'_>,
    css: &str,
    registry: &HostContextRegistry,
    edits: &mut Vec<(usize, usize, String)>,
) {
    let mut colon_start: Option<usize> = None;
    loop {
        let start = input.position().byte_index();
        let token = match input.next_including_whitespace_and_comments() {
            Ok(token) => token.clone(),
            Err(_) => break,
        };
        match token {
            Token::Colon => {
                colon_start = Some(start);
                continue;
            }
            Token::Function(ref name) if name.eq_ignore_ascii_case("host-context") => {
                let inner_start = input.position().byte_index();
                let _ = input.parse_nested_block(|block| {
                    while block.next_including_whitespace_and_comments().is_ok() {}
                    Ok::<_, ParseError<()>>(())
                });
                let end = input.position().byte_index();
                // The block ends with its `)` unless the input ended first.
                let inner_end = if css[..end].ends_with(')') {
                    end - 1
                } else {
                    end
                };
                if let Some(colon) = colon_start {
                    let inner = css[inner_start..inner_end].trim();
                    if let Some(state) = registry.state_for(inner) {
                        edits.push((colon, end, format!(":host(:state({state}))")));
                    }
                }
            }
            Token::Function(_)
            | Token::ParenthesisBlock
            | Token::SquareBracketBlock
            | Token::CurlyBracketBlock => {
                let _ = input.parse_nested_block(|block| {
                    collect(block, css, registry, edits);
                    Ok::<_, ParseError<()>>(())
                });
            }
            _ => {}
        }
        colon_start = None;
    }
}

#[cfg(test)]
mod tests {
    use super::{HostContextRegistry, MAX_ARG_LEN, MAX_ARGS, STATE_PREFIX, rewrite_host_context};

    fn state_of(registry: &HostContextRegistry, x: &str) -> String {
        registry
            .entries_from(0)
            .into_iter()
            .find(|(_, inner)| &**inner == x)
            .map(|(state, _)| state.to_string())
            .unwrap()
    }

    #[test]
    fn rewrites_host_context_at_any_nesting() {
        let r = &HostContextRegistry::default();
        assert_eq!(rewrite_host_context("p { color: red }", r), None);
        let out = rewrite_host_context(":host-context(.dark) p { color: red }", r).unwrap();
        let dark = state_of(r, ".dark");
        assert!(dark.starts_with(STATE_PREFIX));
        assert_eq!(out, format!(":host(:state({dark})) p {{ color: red }}"));
        let out = rewrite_host_context("@media screen { :HOST-CONTEXT( body.x ) { top: 0 } }", r)
            .unwrap();
        let body_x = state_of(r, "body.x");
        assert_eq!(
            out,
            format!("@media screen {{ :host(:state({body_x})) {{ top: 0 }} }}")
        );
        // The same argument maps to the same state.
        rewrite_host_context(":host-context(.dark) a { color: red }", r).unwrap();
        assert_eq!(
            r.entries_from(0)
                .iter()
                .filter(|(_, x)| &**x == ".dark")
                .count(),
            1
        );
        // Strings and comments are left alone.
        assert_eq!(
            rewrite_host_context(
                "/* :host-context(a) */ p::after { content: ':host-context(a)' }",
                r
            ),
            None
        );
    }

    /// Each document has its own registry, bounded in entries and argument length, and what
    /// is past the bounds stays unrewritten (Stylo drops it).
    #[test]
    fn registries_are_per_document_and_bounded() {
        let (a, b) = (
            HostContextRegistry::default(),
            HostContextRegistry::default(),
        );
        rewrite_host_context(":host-context(.x) p { top: 0 }", &a).unwrap();
        assert_eq!((a.len(), b.len()), (1, 0));
        let long = format!(":host-context(.{}) p {{ top: 0 }}", "q".repeat(MAX_ARG_LEN));
        assert_eq!(rewrite_host_context(&long, &a), None);
        for i in 0..MAX_ARGS + 20 {
            rewrite_host_context(&format!(":host-context(.k{i}) p {{ top: 0 }}"), &a);
        }
        assert_eq!(a.len(), MAX_ARGS);
        // A known argument still rewrites when full.
        assert!(rewrite_host_context(":host-context(.x) a { top: 0 }", &a).is_some());
        assert_eq!(
            rewrite_host_context(":host-context(.new) a { top: 0 }", &a),
            None
        );
        assert!(a.bytes() > MAX_ARGS * 128);
        assert_eq!(b.bytes(), 0);
    }
}
