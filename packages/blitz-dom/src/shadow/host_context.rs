//! `:host-context()` support by rewriting, since selectors 0.24 does not parse it and drops
//! any rule that uses it.
//!
//! Stylo can't express `:host-context(X)` itself: `:host()` takes a compound selector
//! (`:host(:is(X *))` loses its complex branch to forgiving parsing), and combinators left of
//! `:host` never match, since the host has no parent in its shadow tree's context.
//!
//! So `:host-context(X)` becomes `:host(:state(--eb-host-context-<hash of X>))`, and X goes
//! into a process-wide registry. Before styling, the document sets that hidden state on each
//! host where the host or a shadow-including ancestor matches X (see
//! `BaseDocument::flush_host_context`). The hidden states are not part of the embedder's
//! custom-state API.

use std::hash::{Hash, Hasher};
use std::sync::{Mutex, OnceLock};

use cssparser::{ParseError, Parser, Token};
use style::Atom;

/// Prefix of the hidden custom states that stand for `:host-context()` arguments.
pub(crate) const STATE_PREFIX: &str = "--eb-host-context-";

/// `(hidden state, X)` for every distinct `:host-context(X)` seen; never shrinks.
type Registry = Vec<(Atom, Box<str>)>;
static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

fn registry() -> std::sync::MutexGuard<'static, Registry> {
    REGISTRY
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// The number of registered `:host-context()` arguments.
pub(crate) fn registry_len() -> usize {
    REGISTRY.get().map_or(0, |_| registry().len())
}

/// The registered entries from index `from` on.
pub(crate) fn registry_from(from: usize) -> Vec<(Atom, Box<str>)> {
    registry().get(from..).map_or(Vec::new(), <[_]>::to_vec)
}

/// The hidden state standing for `:host-context(inner)`, registering it.
fn state_for(inner: &str) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    inner.hash(&mut hasher);
    let name = format!("{STATE_PREFIX}{:016x}", hasher.finish());
    let mut registry = registry();
    if !registry.iter().any(|(state, _)| **state == name) {
        registry.push((Atom::from(name.as_str()), inner.into()));
    }
    name
}

/// Rewrites every `:host-context(X)` in `css`. Returns None when there is none.
pub(crate) fn rewrite_host_context(css: &str) -> Option<String> {
    if !contains_ignore_ascii_case(css, "host-context") {
        return None;
    }
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut parser = Parser::new(css);
    collect(&mut parser, css, &mut edits);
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
fn collect(input: &mut Parser<'_>, css: &str, edits: &mut Vec<(usize, usize, String)>) {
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
                    edits.push((colon, end, replacement(inner)));
                }
            }
            Token::Function(_)
            | Token::ParenthesisBlock
            | Token::SquareBracketBlock
            | Token::CurlyBracketBlock => {
                let _ = input.parse_nested_block(|block| {
                    collect(block, css, edits);
                    Ok::<_, ParseError<()>>(())
                });
            }
            _ => {}
        }
        colon_start = None;
    }
}

fn replacement(inner: &str) -> String {
    format!(":host(:state({}))", state_for(inner))
}

#[cfg(test)]
mod tests {
    use super::{STATE_PREFIX, registry_from, rewrite_host_context};

    fn state_of(x: &str) -> String {
        registry_from(0)
            .into_iter()
            .find(|(_, inner)| &**inner == x)
            .map(|(state, _)| state.to_string())
            .unwrap()
    }

    #[test]
    fn rewrites_host_context_at_any_nesting() {
        assert_eq!(rewrite_host_context("p { color: red }"), None);
        let out = rewrite_host_context(":host-context(.dark) p { color: red }").unwrap();
        let dark = state_of(".dark");
        assert!(dark.starts_with(STATE_PREFIX));
        assert_eq!(out, format!(":host(:state({dark})) p {{ color: red }}"));
        let out =
            rewrite_host_context("@media screen { :HOST-CONTEXT( body.x ) { top: 0 } }").unwrap();
        let body_x = state_of("body.x");
        assert_eq!(
            out,
            format!("@media screen {{ :host(:state({body_x})) {{ top: 0 }} }}")
        );
        // The same argument maps to the same state.
        rewrite_host_context(":host-context(.dark) a { color: red }").unwrap();
        assert_eq!(
            registry_from(0)
                .iter()
                .filter(|(_, x)| &**x == ".dark")
                .count(),
            1
        );
        // Strings and comments are left alone.
        assert_eq!(
            rewrite_host_context("/* :host-context(a) */ p::after { content: ':host-context(a)' }"),
            None
        );
    }
}
