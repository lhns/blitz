//! User-agent stylesheets.

use std::sync::LazyLock;

use crate::DEFAULT_CSS;
use crate::url::DocumentUrl;
use style::media_queries::MediaList;
use style::servo_arc::Arc as ServoArc;
use style::stylesheets::{AllowImportRules, DocumentStyleSheet, Origin, Stylesheet};
use style::{context::QuirksMode, shared_lock::SharedRwLock};

use super::prefs::init_stylo_prefs;

/// A user-agent stylesheet, parsed with a read-only lock so that it can be shared between documents.
///
/// Documents with the same user-agent stylesheets (in the same order) also share Stylo's
/// cached user-agent cascade data. `@import` rules are ignored.
#[derive(Clone, Debug, PartialEq)]
pub struct UserAgentStylesheet(pub(crate) DocumentStyleSheet);

impl UserAgentStylesheet {
    pub fn parse(css: &str) -> Self {
        Self::parse_as(css, Origin::UserAgent)
    }

    fn parse_as(css: &str, origin: Origin) -> Self {
        // Pref-gated UA declarations must be enabled before parsing.
        init_stylo_prefs();

        let lock = SharedRwLock::read_only();
        let data = Stylesheet::from_str(
            css,
            DocumentUrl::default().url_extra_data(),
            origin,
            ServoArc::new(lock.wrap(MediaList::empty())),
            lock,
            None,
            None,
            QuirksMode::NoQuirks,
            AllowImportRules::No,
        );
        Self(DocumentStyleSheet(ServoArc::new(data)))
    }

    /// The default user-agent stylesheet ([`DEFAULT_CSS`]), parsed once.
    pub fn default_sheet() -> Self {
        static SHEET: LazyLock<UserAgentStylesheet> =
            LazyLock::new(|| UserAgentStylesheet::parse(DEFAULT_CSS));
        SHEET.clone()
    }

    /// `noscript { display: none !important; }`, for documents whose scripts run
    /// ([`crate::DocumentConfig::scripting`]). A user-origin sheet: only the UA's own
    /// `!important` rules outrank it, and Stylo's cached UA cascade data does not include it,
    /// so documents with and without it share that data (as a second UA sheet, each set had
    /// its own and the default sheet's data was built again on a switch).
    pub fn scripting_sheet() -> Self {
        static SHEET: LazyLock<UserAgentStylesheet> = LazyLock::new(|| {
            UserAgentStylesheet::parse_as("noscript { display: none !important; }", Origin::User)
        });
        SHEET.clone()
    }

    pub fn sheet(&self) -> &DocumentStyleSheet {
        &self.0
    }
}
