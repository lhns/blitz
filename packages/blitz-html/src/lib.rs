#![allow(clippy::collapsible_if)]

mod html_document;
mod html_sink;

pub use html_document::HtmlDocument;
pub use html_sink::HtmlProvider;
pub use html_sink::{DocumentHtmlParser, LONG_TEXT_BYTES, ParseProgress};
