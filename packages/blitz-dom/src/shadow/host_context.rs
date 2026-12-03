//! `:host-context()` support by rewriting, since selectors 0.24 does not parse it and drops
//! any rule that uses it.
//!
//! `:host-context(X)` becomes `:host(X)`: it matches when the host itself matches `X`, but
//! not when only an ancestor does. Stylo can't express the ancestor case: `:host()` takes a
//! compound selector (`:host(:is(X *))` loses its complex branch to forgiving parsing), and
//! combinators left of `:host` never match, since the host has no parent in its shadow
//! tree's context (`X :host`). Both were tried and matched nothing.

use cssparser::{ParseError, Parser, Token};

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
    format!(":host({inner})")
}

#[cfg(test)]
mod tests {
    use super::rewrite_host_context;

    #[test]
    fn rewrites_host_context_at_any_nesting() {
        assert_eq!(rewrite_host_context("p { color: red }"), None);
        assert_eq!(
            rewrite_host_context(":host-context(.dark) p { color: red }").unwrap(),
            ":host(.dark) p { color: red }"
        );
        assert_eq!(
            rewrite_host_context("@media screen { :HOST-CONTEXT( body.x ) { top: 0 } }").unwrap(),
            "@media screen { :host(body.x) { top: 0 } }"
        );
        // Strings and comments are left alone.
        assert_eq!(
            rewrite_host_context("/* :host-context(a) */ p::after { content: ':host-context(a)' }"),
            None
        );
    }
}
