//! Per-root style scoping, constructable stylesheets and `<style>` interning.
//!
//! Each shadow root has its own Stylo `AuthorStyles`: the sheets of the `<style>`/`<link>`
//! owners in its tree (tree order), then its adopted constructed sheets. Roots whose sheet
//! lists hold the same sheets in the same order share one `CascadeData` through
//! `Stylist::author_data_cache`. To make that sharing likely, a constructed sheet is parsed
//! once and handed to every adopter, and a `<style>` in a shadow tree whose text equals a
//! live one's reuses that sheet.
//!
//! Each distinct list still builds its own `CascadeData` (a page that gives every root a
//! list of its own, such as `[shared, unique_i]`, builds one per root). The document counts
//! them (`cascade`: one entry per distinct list, the selectors it holds) for the embedder's
//! ledger, and refuses a new one past `cascade_limit` selectors: that root's sheets are left
//! out.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use blitz_traits::node_id::NodeId;
use markup5ever::local_name;
use style::invalidation::element::restyle_hints::RestyleHint;
use style::stylesheets::{CssRule, CustomMediaMap, DocumentStyleSheet, Origin, OriginSet};

use super::{ShadowError, ShadowRootData};
use crate::node::SpecialElementData;
use crate::{BaseDocument, DocumentMutator};

/// The most constructed sheets alive at once in a document.
pub const MAX_CONSTRUCTED_SHEETS: usize = 4096;

/// The longest `adoptedStyleSheets` list a scope takes.
pub const MAX_ADOPTED_SHEETS: usize = 1024;

/// A constructed stylesheet (`new CSSStyleSheet()`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SheetId {
    index: u32,
    generation: u32,
}

/// Where adopted sheets apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SheetScope {
    Document,
    ShadowRoot(NodeId),
}

struct ConstructedSheet {
    sheet: DocumentStyleSheet,
    /// Shadow roots adopting the sheet.
    adopting_roots: Vec<NodeId>,
    adopted_by_document: bool,
    /// `release_sheet` was called: freed once nothing adopts it.
    released: bool,
}

impl ConstructedSheet {
    fn is_adopted(&self) -> bool {
        self.adopted_by_document || !self.adopting_roots.is_empty()
    }
}

struct SheetEntry {
    generation: u32,
    sheet: Option<ConstructedSheet>,
}

struct InternedStyle {
    text: Box<str>,
    sheet: DocumentStyleSheet,
    owners: u32,
}

#[derive(Default)]
pub(crate) struct ShadowSheets {
    entries: Vec<SheetEntry>,
    free: Vec<u32>,
    live: usize,
    /// The document's adopted sheets.
    doc_adopted: Vec<SheetId>,
    /// The document's adopted sheets as currently appended to the stylist.
    pub(crate) doc_applied: Vec<DocumentStyleSheet>,
    /// Stylesheet owners (`<style>`/`<link>`) registered with a shadow root.
    owner_root: HashMap<NodeId, NodeId>,
    /// Interned `<style>` sheets of shadow trees, by hash of their text.
    interned: HashMap<u64, Vec<InternedStyle>>,
    owner_interned: HashMap<NodeId, (u64, DocumentStyleSheet)>,
    /// A root or sheet went away: drop unused cascade data from Stylo's cache.
    prune_cache: bool,
    /// The distinct sheet lists roots have built cascade data for, by the lists' sheet
    /// pointers. An entry exists only while a root holds its list (and so its sheets), so a
    /// pointer is never reused while it is a key.
    cascade: HashMap<Box<[usize]>, CascadeEntry>,
    /// The selectors of every entry of `cascade`.
    cascade_selectors: usize,
    /// The most selectors `cascade` may hold: a new entry past it is refused.
    cascade_limit: Option<usize>,
    /// The lists refused so far.
    cascade_refused: usize,
}

/// A dirty root, its sheets and, when its list changed, the list's key.
type StylePlan = (NodeId, Vec<DocumentStyleSheet>, Option<Box<[usize]>>);

/// One distinct sheet list with cascade data.
struct CascadeEntry {
    roots: u32,
    selectors: usize,
}

/// The cascade data shadow roots built, for an embedder's ledger.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CascadeStats {
    /// Distinct sheet lists (each its own `CascadeData`).
    pub entries: usize,
    /// Selectors in them, each comma-separated selector once per list.
    pub selectors: usize,
    /// Lists refused past the limit (their roots' sheets are left out).
    pub refused: usize,
}

fn cascade_key(sheets: &[DocumentStyleSheet]) -> Box<[usize]> {
    sheets.iter().map(|s| &*s.0 as *const _ as usize).collect()
}

/// The selectors of `sheet` (each of a comma-separated list), nested rules included.
fn count_selectors(
    sheet: &DocumentStyleSheet,
    guard: &style::shared_lock::SharedRwLockReadGuard,
) -> usize {
    fn walk(rules: &[CssRule], guard: &style::shared_lock::SharedRwLockReadGuard) -> usize {
        rules
            .iter()
            .map(|rule| {
                let own = match rule {
                    CssRule::Style(style) => style.read_with(guard).selectors.len(),
                    _ => 0,
                };
                own + walk(rule.children(guard), guard)
            })
            .sum()
    }
    use style::stylesheets::StylesheetInDocument;
    walk(sheet.0.contents(guard).rules(guard), guard)
}

impl ShadowSheets {
    fn get(&self, id: SheetId) -> Option<&ConstructedSheet> {
        let entry = self.entries.get(id.index as usize)?;
        (entry.generation == id.generation)
            .then_some(entry.sheet.as_ref())
            .flatten()
    }

    fn get_mut(&mut self, id: SheetId) -> Option<&mut ConstructedSheet> {
        let entry = self.entries.get_mut(id.index as usize)?;
        if entry.generation != id.generation {
            return None;
        }
        entry.sheet.as_mut()
    }

    fn free_if_unused(&mut self, id: SheetId) {
        if self.get(id).is_some_and(|s| s.released && !s.is_adopted()) {
            let entry = &mut self.entries[id.index as usize];
            entry.sheet = None;
            entry.generation = entry.generation.wrapping_add(1);
            self.free.push(id.index);
            self.live -= 1;
            self.prune_cache = true;
        }
    }

    /// The sheets of `ids` that are alive, in order.
    fn sheets_of<'a>(
        &'a self,
        ids: &'a [SheetId],
    ) -> impl Iterator<Item = DocumentStyleSheet> + 'a {
        ids.iter()
            .filter_map(|id| self.get(*id).map(|s| s.sheet.clone()))
    }

    /// The number of live constructed sheets.
    pub(crate) fn live_count(&self) -> usize {
        self.live
    }
}

/// Removes duplicates, keeping each sheet's last occurrence (where it cascades).
fn dedupe_keep_last(sheets: &mut Vec<DocumentStyleSheet>) {
    let mut out: Vec<DocumentStyleSheet> = Vec::with_capacity(sheets.len());
    for sheet in sheets.drain(..).rev() {
        if !out.contains(&sheet) {
            out.push(sheet);
        }
    }
    out.reverse();
    *sheets = out;
}

/// `ids` without duplicates, each where it last occurs.
fn dedupe_ids_keep_last(ids: &[SheetId]) -> Vec<SheetId> {
    let mut seen = std::collections::HashSet::with_capacity(ids.len());
    let mut out: Vec<SheetId> = ids
        .iter()
        .rev()
        .filter(|id| seen.insert(**id))
        .copied()
        .collect();
    out.reverse();
    out
}

fn hash_text(text: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.len().hash(&mut hasher);
    text.hash(&mut hasher);
    hasher.finish()
}

/// Constructable stylesheets.
impl DocumentMutator<'_> {
    /// Creates an empty constructed stylesheet.
    pub fn create_sheet(&mut self) -> Result<SheetId, ShadowError> {
        let sheets = &self.doc.shadow.sheets;
        if sheets.live >= MAX_CONSTRUCTED_SHEETS {
            return Err(ShadowError::TooManySheets);
        }
        let sheet = self.doc.make_stylesheet("", Origin::Author);
        let constructed = ConstructedSheet {
            sheet,
            adopting_roots: Vec::new(),
            adopted_by_document: false,
            released: false,
        };
        let sheets = &mut self.doc.shadow.sheets;
        sheets.live += 1;
        let id = match sheets.free.pop() {
            Some(index) => {
                let entry = &mut sheets.entries[index as usize];
                entry.sheet = Some(constructed);
                SheetId {
                    index,
                    generation: entry.generation,
                }
            }
            None => {
                sheets.entries.push(SheetEntry {
                    generation: 0,
                    sheet: Some(constructed),
                });
                SheetId {
                    index: sheets.entries.len() as u32 - 1,
                    generation: 0,
                }
            }
        };
        Ok(id)
    }

    /// Replaces the rules of `id` (`replaceSync`): parses `css` once and hands the new sheet
    /// to every scope adopting it.
    pub fn replace_sheet(&mut self, id: SheetId, css: &str) -> Result<(), ShadowError> {
        if self.doc.shadow.sheets.get(id).is_none_or(|s| s.released) {
            return Err(ShadowError::UnknownSheet);
        }
        let sheet = self.doc.make_stylesheet(css, Origin::Author);
        crate::net::fetch_font_face(
            self.doc.tx.clone(),
            self.doc.id(),
            None,
            &sheet.0,
            &self.doc.net_provider,
            &self.doc.shell_provider,
            &self.doc.guard.read(),
            self.doc.abort_signal.as_ref(),
        );
        let constructed = self.doc.shadow.sheets.get_mut(id).unwrap();
        constructed.sheet = sheet;
        let roots = constructed.adopting_roots.clone();
        let by_document = constructed.adopted_by_document;
        self.doc.shadow.sheets.prune_cache = true;
        for root in roots {
            self.doc.mark_root_styles_dirty(root);
        }
        if by_document {
            self.doc.sync_document_adopted_sheets();
        }
        let in_document = by_document
            || !self
                .doc
                .shadow
                .sheets
                .get(id)
                .unwrap()
                .adopting_roots
                .is_empty();
        self.note_mutation(in_document);
        Ok(())
    }

    /// Sets the adopted sheets of the document or of a shadow root (`adoptedStyleSheets`).
    /// They cascade after the scope's own `<style>`/`<link>` sheets.
    pub fn set_adopted_sheets(
        &mut self,
        scope: SheetScope,
        ids: &[SheetId],
    ) -> Result<(), ShadowError> {
        if ids.len() > MAX_ADOPTED_SHEETS {
            return Err(ShadowError::TooManySheets);
        }
        // Each sheet once, where it last occurs (where it cascades): the adopter lists below
        // then cost one pass, not one per duplicate.
        let ids = &dedupe_ids_keep_last(ids);
        let sheets = &self.doc.shadow.sheets;
        if ids
            .iter()
            .any(|id| sheets.get(*id).is_none_or(|s| s.released))
        {
            return Err(ShadowError::UnknownSheet);
        }
        let old = match scope {
            SheetScope::Document => {
                std::mem::replace(&mut self.doc.shadow.sheets.doc_adopted, ids.to_vec())
            }
            SheetScope::ShadowRoot(root) => {
                let Some(data) = self.doc.nodes.get_mut(root).and_then(|n| n.root_data_mut())
                else {
                    return Err(ShadowError::NotAShadowRoot);
                };
                std::mem::replace(&mut data.adopted, ids.to_vec())
            }
        };
        let sheets = &mut self.doc.shadow.sheets;
        let set_adopter = |sheet: &mut ConstructedSheet, on: bool| match scope {
            SheetScope::Document => sheet.adopted_by_document = on,
            SheetScope::ShadowRoot(root) => {
                sheet.adopting_roots.retain(|r| *r != root);
                if on {
                    sheet.adopting_roots.push(root);
                }
            }
        };
        for id in &old {
            if let Some(sheet) = sheets.get_mut(*id) {
                set_adopter(sheet, false);
            }
        }
        for id in ids {
            set_adopter(sheets.get_mut(*id).unwrap(), true);
        }
        for id in &old {
            sheets.free_if_unused(*id);
        }
        let in_document = match scope {
            SheetScope::Document => {
                self.doc.sync_document_adopted_sheets();
                true
            }
            SheetScope::ShadowRoot(root) => {
                self.doc.mark_root_styles_dirty(root);
                self.doc.nodes[root].flags.is_in_document()
            }
        };
        self.note_mutation(in_document);
        Ok(())
    }

    /// Releases the embedder's handle on `id`; the sheet is freed once no scope adopts it.
    pub fn release_sheet(&mut self, id: SheetId) {
        let sheets = &mut self.doc.shadow.sheets;
        if let Some(sheet) = sheets.get_mut(id) {
            sheet.released = true;
            sheets.free_if_unused(id);
        }
    }
}

impl BaseDocument {
    /// The number of live constructed sheets.
    pub fn constructed_sheet_count(&self) -> usize {
        self.shadow.sheets.live_count()
    }

    /// The top-level rules of constructed sheet `id`, each serialized from the parsed sheet
    /// (`cssRules[i].cssText`), so an embedder need not keep the text it gave
    /// [`DocumentMutator::replace_sheet`]. Rules the parser dropped are not there. `None` for
    /// an unknown or released sheet.
    pub fn sheet_rule_texts(&self, id: SheetId) -> Option<Vec<String>> {
        use style::shared_lock::ToCssWithGuard;
        use style::stylesheets::StylesheetInDocument;
        let sheet = self.shadow.sheets.get(id).filter(|s| !s.released)?;
        let guard = self.guard.read();
        let rules = sheet.sheet.0.contents(&guard).rules(&guard);
        Some(
            rules
                .iter()
                .map(|rule| {
                    let mut text = style_traits::CssStringWriter::new();
                    let _ = rule.to_css(&guard, &mut text);
                    text.to_string()
                })
                .collect(),
        )
    }

    /// The cascade data of a shadow root (shared between roots with the same sheets).
    pub fn shadow_root_cascade_data(
        &self,
        root: NodeId,
    ) -> Option<*const style::stylist::CascadeData> {
        let data = self.get_node(root)?.root_data()?;
        Some(&*data.styles.data as *const _)
    }

    /// The number of shadow roots adopting `id` (one entry per root).
    #[cfg(test)]
    pub(crate) fn adopting_root_count(&self, id: SheetId) -> usize {
        self.shadow
            .sheets
            .get(id)
            .map_or(0, |s| s.adopting_roots.len())
    }

    /// The cascade data shadow roots hold, as of the last style flush.
    pub fn shadow_cascade_stats(&self) -> CascadeStats {
        let sheets = &self.shadow.sheets;
        CascadeStats {
            entries: sheets.cascade.len(),
            selectors: sheets.cascade_selectors,
            refused: sheets.cascade_refused,
        }
    }

    /// Bounds the selectors of all roots' distinct cascade data (None: no bound). A root whose
    /// new list would pass it gets none of its sheets.
    pub fn set_shadow_cascade_limit(&mut self, selectors: Option<usize>) {
        self.shadow.sheets.cascade_limit = selectors;
    }

    /// The selectors a new cascade entry would hold if `root` adopted `ids` (0 when another
    /// root already built that list). Exact after `flush_shadow_styles`.
    pub fn shadow_cascade_cost_of_adoption(&self, root: NodeId, ids: &[SheetId]) -> usize {
        let Some(data) = self.get_node(root).and_then(|n| n.root_data()) else {
            return 0;
        };
        let wanted = self.wanted_sheets(root, data, &dedupe_ids_keep_last(ids));
        if wanted.is_empty()
            || self
                .shadow
                .sheets
                .cascade
                .contains_key(&cascade_key(&wanted))
        {
            return 0;
        }
        let guard = self.guard.read();
        wanted.iter().map(|s| count_selectors(s, &guard)).sum()
    }

    /// How many distinct cascade lists hold the constructed sheet `id`, and its selectors:
    /// replacing it rebuilds each of them.
    pub fn shadow_cascade_uses_of_sheet(&self, id: SheetId) -> (usize, usize) {
        let Some(sheet) = self.shadow.sheets.get(id) else {
            return (0, 0);
        };
        let ptr = &*sheet.sheet.0 as *const _ as usize;
        let uses = (self.shadow.sheets.cascade.keys())
            .filter(|key| key.contains(&ptr))
            .count();
        (uses, count_selectors(&sheet.sheet, &self.guard.read()))
    }

    /// The sheets `root` cascades: its tree's sheets in tree order, then `adopted`, each once.
    fn wanted_sheets(
        &self,
        root: NodeId,
        data: &ShadowRootData,
        adopted: &[SheetId],
    ) -> Vec<DocumentStyleSheet> {
        let mut tree: Vec<(Vec<usize>, DocumentStyleSheet)> = data
            .tree_sheets
            .iter()
            .map(|(owner, sheet)| (self.tree_order_key(*owner, root), sheet.clone()))
            .collect();
        tree.sort_by(|a, b| a.0.cmp(&b.0));
        let mut wanted: Vec<DocumentStyleSheet> =
            tree.into_iter().map(|(_, sheet)| sheet).collect();
        wanted.extend(self.shadow.sheets.sheets_of(adopted));
        dedupe_keep_last(&mut wanted);
        wanted
    }

    /// `root` gives up its cascade entry.
    fn release_cascade_key(&mut self, key: Option<Box<[usize]>>) {
        let Some(key) = key else { return };
        let sheets = &mut self.shadow.sheets;
        if let Some(entry) = sheets.cascade.get_mut(&key) {
            entry.roots -= 1;
            if entry.roots == 0 {
                sheets.cascade_selectors -= entry.selectors;
                sheets.cascade.remove(&key);
            }
        }
    }

    pub(crate) fn mark_root_styles_dirty(&mut self, root: NodeId) {
        if !self.shadow.dirty_roots.contains(&root) {
            self.shadow.dirty_roots.push(root);
        }
    }

    /// The device changed: rebuild the roots whose sheets' media query results changed.
    pub(crate) fn restyle_shadow_roots_for_device_change(&mut self) {
        if !self.has_shadow_roots() {
            return;
        }
        let guard = self.guard.read();
        let device = self.stylist.device();
        let quirks_mode = self.stylist.quirks_mode();
        let roots: Vec<NodeId> = self
            .shadow
            .roots
            .iter()
            .copied()
            .filter(|root| {
                self.nodes[*root].root_data().is_some_and(|data| {
                    data.styles.stylesheets.iter().any(|sheet| {
                        !data.styles.data.media_feature_affected_matches(
                            sheet,
                            &guard,
                            device,
                            quirks_mode,
                        )
                    })
                })
            })
            .collect();
        drop(guard);
        for root in roots {
            if let Some(data) = self.nodes[root].root_data_mut() {
                data.styles.stylesheets.force_dirty();
            }
            self.mark_root_styles_dirty(root);
        }
    }

    /// Re-applies the document's adopted sheets after its own author sheets.
    pub(crate) fn sync_document_adopted_sheets(&mut self) {
        let mut wanted: Vec<DocumentStyleSheet> = self
            .shadow
            .sheets
            .sheets_of(&self.shadow.sheets.doc_adopted)
            .collect();
        dedupe_keep_last(&mut wanted);
        if wanted == self.shadow.sheets.doc_applied {
            return;
        }
        let old = std::mem::take(&mut self.shadow.sheets.doc_applied);
        {
            let guard = self.guard.read();
            for sheet in old {
                self.stylist.remove_stylesheet(sheet, &guard);
            }
            for sheet in &wanted {
                self.stylist.append_stylesheet(sheet.clone(), &guard);
            }
        }
        self.stylist
            .force_stylesheet_origins_dirty(OriginSet::ORIGIN_AUTHOR);
        self.stylesheet_generation += 1;
        self.shadow.sheets.doc_applied = wanted;
    }

    /// Registers `sheet` of `owner` with the shadow root whose tree holds the owner, leaving
    /// any previous scope. Returns false when the owner is in the document tree (the caller
    /// registers it with the document).
    pub(crate) fn shadow_register_stylesheet(
        &mut self,
        owner: NodeId,
        sheet: &DocumentStyleSheet,
    ) -> bool {
        if !self.has_shadow_roots() && self.shadow.sheets.owner_root.is_empty() {
            return false;
        }
        let new_root = self.nodes[owner].containing_shadow_root_id();
        if let Some(old_root) = self.shadow.sheets.owner_root.get(&owner).copied() {
            if new_root != Some(old_root) {
                self.shadow.sheets.owner_root.remove(&owner);
                self.remove_owner_from_root(owner, old_root);
            }
        }
        let Some(root) = new_root else {
            return false;
        };

        // A `<style>` given its text before insertion was registered with the document.
        if let Some(old) = self.nodes_to_stylesheet.remove(&owner) {
            self.stylist.remove_stylesheet(old, &self.guard.read());
            self.stylist
                .force_stylesheet_origins_dirty(OriginSet::ORIGIN_AUTHOR);
            self.stylesheet_generation += 1;
        }

        crate::net::fetch_font_face(
            self.tx.clone(),
            self.id(),
            Some(owner),
            &sheet.0,
            &self.net_provider,
            &self.shell_provider,
            &self.guard.read(),
            self.abort_signal.as_ref(),
        );
        if let Some(element) = self.nodes[owner].element_data_mut() {
            element.special_data = SpecialElementData::Stylesheet(sheet.clone());
        }
        let data = self.nodes[root].root_data_mut().unwrap();
        match data.tree_sheets.iter_mut().find(|(o, _)| *o == owner) {
            Some(entry) => entry.1 = sheet.clone(),
            None => data.tree_sheets.push((owner, sheet.clone())),
        }
        self.shadow.sheets.owner_root.insert(owner, root);
        self.mark_root_styles_dirty(root);
        true
    }

    /// Unregisters the sheet of `owner` from its shadow root. Returns false when the owner's
    /// sheet is not scoped to a shadow root.
    pub(crate) fn shadow_unregister_stylesheet(&mut self, owner: NodeId) -> bool {
        self.release_interned_style(owner);
        let Some(root) = self.shadow.sheets.owner_root.remove(&owner) else {
            return false;
        };
        self.remove_owner_from_root(owner, root);
        true
    }

    fn remove_owner_from_root(&mut self, owner: NodeId, root: NodeId) {
        if let Some(data) = self.nodes.get_mut(root).and_then(|n| n.root_data_mut()) {
            data.tree_sheets.retain(|(o, _)| *o != owner);
            self.mark_root_styles_dirty(root);
        }
    }

    /// `owner` is being freed.
    pub(crate) fn forget_stylesheet_owner(&mut self, owner: NodeId) {
        if !self.shadow.sheets.owner_root.is_empty()
            || !self.shadow.sheets.owner_interned.is_empty()
        {
            self.shadow_unregister_stylesheet(owner);
        }
    }

    /// The shadow root `root` (with `data`) was freed.
    pub(crate) fn forget_shadow_root(&mut self, root: NodeId, data: ShadowRootData) {
        let sheets = &mut self.shadow.sheets;
        for id in &data.adopted {
            if let Some(sheet) = sheets.get_mut(*id) {
                sheet.adopting_roots.retain(|r| *r != root);
            }
        }
        for id in &data.adopted {
            sheets.free_if_unused(*id);
        }
        sheets.owner_root.retain(|_, r| *r != root);
        sheets.prune_cache = true;
        self.release_cascade_key(data.cascade_key);
        self.shadow.dirty_roots.retain(|r| *r != root);
        self.shadow.roots.retain(|r| *r != root);
        self.nodes.remove_shadow_root();
    }

    /// Moved subtrees whose stylesheet owners changed scope (document vs shadow root, or
    /// another root) re-register their sheets.
    pub(crate) fn rescope_stylesheets(&mut self, subtree: NodeId) {
        if !self.has_shadow_roots() && self.shadow.sheets.owner_root.is_empty() {
            return;
        }
        let mut owners = Vec::new();
        let mut stack = vec![subtree];
        while let Some(id) = stack.pop() {
            let node = &self.nodes[id];
            if let Some(SpecialElementData::Stylesheet(sheet)) =
                node.element_data().map(|el| &el.special_data)
            {
                owners.push((id, sheet.clone()));
            }
            stack.extend(node.children.iter().copied());
            stack.extend(node.shadow_root_id());
        }
        for (owner, sheet) in owners {
            let new_root = self.nodes[owner].containing_shadow_root_id();
            let old_root = self.shadow.sheets.owner_root.get(&owner).copied();
            if new_root != old_root {
                // A `<style>` is re-read: interned in a shadow tree, its own sheet outside.
                if self.nodes[owner]
                    .data
                    .is_element_with_tag_name(&local_name!("style"))
                {
                    self.process_style_element(owner);
                } else {
                    self.add_stylesheet_for_node(sheet, owner);
                }
            }
        }
    }

    /// The sheet for a `<style>` in a shadow tree: an existing live sheet with the same text
    /// when there is one (text is compared on a hash hit), else a fresh parse.
    pub(crate) fn interned_style_sheet(&mut self, owner: NodeId, css: &str) -> DocumentStyleSheet {
        self.release_interned_style(owner);
        let hash = hash_text(css);
        let sheets = &mut self.shadow.sheets;
        if let Some(entry) = sheets
            .interned
            .get_mut(&hash)
            .and_then(|list| list.iter_mut().find(|e| &*e.text == css))
        {
            entry.owners += 1;
            let sheet = entry.sheet.clone();
            sheets.owner_interned.insert(owner, (hash, sheet.clone()));
            return sheet;
        }
        let sheet = self.make_stylesheet(css, Origin::Author);
        let sheets = &mut self.shadow.sheets;
        sheets
            .interned
            .entry(hash)
            .or_default()
            .push(InternedStyle {
                text: css.into(),
                sheet: sheet.clone(),
                owners: 1,
            });
        sheets.owner_interned.insert(owner, (hash, sheet.clone()));
        sheet
    }

    pub(crate) fn release_interned_style(&mut self, owner: NodeId) {
        let sheets = &mut self.shadow.sheets;
        let Some((hash, sheet)) = sheets.owner_interned.remove(&owner) else {
            return;
        };
        if let Some(list) = sheets.interned.get_mut(&hash) {
            if let Some(pos) = list.iter().position(|e| e.sheet == sheet) {
                list[pos].owners -= 1;
                if list[pos].owners == 0 {
                    list.swap_remove(pos);
                    sheets.prune_cache = true;
                }
            }
            if list.is_empty() {
                sheets.interned.remove(&hash);
            }
        }
    }

    /// Whether a `<style>` owner should use an interned sheet: it is in a shadow tree and has
    /// no `media` attribute.
    pub(crate) fn style_uses_interning(&self, owner: NodeId) -> bool {
        let node = &self.nodes[owner];
        node.attr(local_name!("media")).is_none() && node.containing_shadow_root_id().is_some()
    }

    /// Position of `owner` in the tree of `root`, comparable lexicographically.
    fn tree_order_key(&self, owner: NodeId, root: NodeId) -> Vec<usize> {
        let mut key = Vec::new();
        let mut current = owner;
        while current != root {
            let Some(parent) = self.nodes[current].parent else {
                key.push(usize::MAX);
                break;
            };
            key.push(
                self.nodes[parent]
                    .index_of_child(current)
                    .unwrap_or(usize::MAX),
            );
            current = parent;
        }
        key.reverse();
        key
    }

    /// Rebuilds the cascade data of every root whose sheets changed (before styling), and
    /// restyles those hosts' subtrees. Part of `flush_shadow_state`; alone, it brings
    /// `shadow_cascade_stats` up to date without the `:host-context()` matching.
    pub fn flush_shadow_styles(&mut self) {
        let roots = std::mem::take(&mut self.shadow.dirty_roots);
        let mut prune = std::mem::take(&mut self.shadow.sheets.prune_cache);
        // Each dirty root's list. Roots whose list changed give their old entry back first,
        // so a list rebuilt with as many selectors (a replaced sheet) is not refused.
        let mut plans: Vec<StylePlan> = Vec::new();
        for root in roots {
            let Some(data) = self.get_node(root).and_then(|n| n.root_data()) else {
                continue;
            };
            let wanted = self.wanted_sheets(root, data, &data.adopted);
            let key = (!wanted.is_empty()).then(|| cascade_key(&wanted));
            let changed = key != data.cascade_key;
            if changed {
                let old = self.nodes[root].root_data_mut().unwrap().cascade_key.take();
                self.release_cascade_key(old);
            }
            plans.push((root, wanted, changed.then_some(key).flatten()));
        }
        for (root, mut wanted, key) in plans {
            if let Some(k) = key {
                // A list no root built yet is a new cascade entry: bounded.
                if !self.shadow.sheets.cascade.contains_key(&k) {
                    let selectors: usize = {
                        let guard = self.guard.read();
                        wanted.iter().map(|s| count_selectors(s, &guard)).sum()
                    };
                    let sheets = &mut self.shadow.sheets;
                    if sheets
                        .cascade_limit
                        .is_some_and(|limit| sheets.cascade_selectors + selectors > limit)
                    {
                        sheets.cascade_refused += 1;
                        wanted.clear();
                    } else {
                        sheets.cascade_selectors += selectors;
                        sheets.cascade.insert(
                            k.clone(),
                            CascadeEntry {
                                roots: 0,
                                selectors,
                            },
                        );
                    }
                }
                if let Some(entry) = self.shadow.sheets.cascade.get_mut(&k) {
                    if !wanted.is_empty() {
                        entry.roots += 1;
                        self.nodes[root].root_data_mut().unwrap().cascade_key = Some(k);
                    }
                }
            }

            let Self {
                nodes,
                stylist,
                guard,
                ..
            } = self;
            let guard = guard.read();
            let data = nodes[root].root_data_mut().unwrap();
            let sheets = &mut data.styles.stylesheets;
            if !sheets.iter().eq(wanted.iter()) {
                let current: Vec<DocumentStyleSheet> = sheets.iter().cloned().collect();
                for sheet in current {
                    sheets.remove_stylesheet(None, &CustomMediaMap::default(), sheet, &guard);
                }
                for sheet in wanted {
                    sheets.append_stylesheet(sheet, &guard);
                }
            }
            if data.styles.stylesheets.dirty() {
                let _ = data.styles.flush(stylist, &guard);
                prune = true;
                self.shadow.host_context_dirty = true;
                let host = nodes[root].parent.unwrap();
                nodes[host].set_restyle_hint(RestyleHint::restyle_subtree());
            }
        }
        if prune {
            self.stylist.remove_unique_author_data_cache_entries();
        }
    }
}
