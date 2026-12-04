//! Shadow DOM: shadow roots, slot assignment, per-root style scoping and constructable
//! stylesheets (feature `shadow-dom`).
//!
//! `Node::children` is never rewritten: it stays the light tree, so the DOM APIs keep their
//! semantics. The composed (flat) tree is a view, read through [`Node::composed_children`]:
//! a host yields its shadow root's children, a `<slot>` its assigned nodes (its own children
//! when nothing is assigned). Style traversal, box construction, layout, paint and hit
//! testing walk that view. Every tree walk picks one of three trees:
//! - composed: rendering and the event path;
//! - light: DOM APIs within one tree (a shadow root's subtree is its own scope);
//! - light plus shadow: document bookkeeping (in-document flag, stylesheet loads, freeing).
//!
//! A shadow root is an element-kind node named `shadow-root` with
//! [`NodeFlags::IS_SHADOW_ROOT`]: its `parent` is its host, but it is not among the host's
//! `children`, it is never an element for Stylo, and its dirty and damage bits are
//! transparent (marks go to the host).
//!
//! Shadow state lives out of line in [`ShadowData`] (one pointer per node).

mod host_context;
mod styles;
#[cfg(test)]
mod tests;

use std::collections::HashSet;

use blitz_traits::node_id::NodeId;
use markup5ever::{LocalName, QualName, local_name, ns};
use selectors::SelectorList;
use style::Atom;
use style::author_styles::AuthorStyles;
use style::invalidation::element::restyle_hints::RestyleHint;
use style::selector_parser::SelectorImpl;
use style::stylesheets::DocumentStyleSheet;
use style_dom::ElementState;
use thin_vec::ThinVec;

use crate::layout::damage::ALL_DAMAGE;
use crate::node::{NodeData, NodeFlags};
use crate::{BaseDocument, DocumentMutator, ElementData, Node};

pub use host_context::HostContextRegistry;
pub(crate) use host_context::rewrite_host_context;
pub(crate) use styles::ShadowSheets;
pub use styles::{CascadeStats, MAX_ADOPTED_SHEETS, SheetId, SheetScope};

/// The most slots `take_slot_changes` holds between two calls; later changes are not
/// recorded (an embedder without a `slotchange` listener never takes them).
pub(crate) const MAX_SLOT_CHANGES: usize = 1024;

/// The `mode` of a shadow root. Recorded and readable; enforcing `closed` is the embedder's job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShadowRootMode {
    Open,
    Closed,
}

/// Errors of the shadow DOM API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShadowError {
    /// The node is not an element (or is itself a shadow root).
    NotAnElement,
    /// The element already hosts a shadow root.
    AlreadyHasShadowRoot,
    /// The node is not a shadow root.
    NotAShadowRoot,
    /// The sheet id is unknown or was released.
    UnknownSheet,
    /// Too many constructed sheets are alive.
    TooManySheets,
}

impl std::fmt::Display for ShadowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::NotAnElement => "not an element",
            Self::AlreadyHasShadowRoot => "element already hosts a shadow root",
            Self::NotAShadowRoot => "not a shadow root",
            Self::UnknownSheet => "unknown or released stylesheet",
            Self::TooManySheets => "too many constructed stylesheets",
        };
        f.write_str(text)
    }
}

impl std::error::Error for ShadowError {}

/// Per-node shadow state, boxed on [`Node::shadow`] only for nodes that need it.
#[derive(Default)]
pub struct ShadowData {
    /// On a host: its shadow root.
    pub(crate) shadow_root: Option<NodeId>,
    /// On a slot: the light nodes assigned to it, in tree order.
    pub(crate) assigned_nodes: ThinVec<NodeId>,
    /// On a light child of a host: the slot it is assigned to.
    pub(crate) assigned_slot: Option<NodeId>,
    /// The element's custom states (`:state()`).
    pub(crate) custom_states: ThinVec<Atom>,
    /// On a host: the hidden states of the `:host-context()` arguments it matches.
    pub(crate) host_context_states: ThinVec<Atom>,
    /// On a shadow root: its mode and scoped styles.
    pub(crate) root: Option<Box<ShadowRootData>>,
    /// On a slot with assigned nodes, during a style pass: those nodes for Stylo's
    /// `slotted_nodes` (which hands out references). Built right before the style
    /// traversal, which inserts no nodes (so none move), and cleared right after.
    pub(crate) slotted_cache: Vec<crate::stylo::BlitzNode<'static>>,
}

/// A shadow root's own data.
pub(crate) struct ShadowRootData {
    pub(crate) mode: ShadowRootMode,
    /// Stylo's view of this root's sheets and their cascade data.
    pub(crate) styles: AuthorStyles<DocumentStyleSheet>,
    /// Sheets of `<style>`/`<link>` owners in this tree (cascade in tree order).
    pub(crate) tree_sheets: Vec<(NodeId, DocumentStyleSheet)>,
    /// Adopted constructed sheets (cascade after the tree's sheets).
    pub(crate) adopted: Vec<SheetId>,
    /// Slots that had assigned nodes after the last assignment, to clear the ones that left.
    pub(crate) assigned_slots: Vec<NodeId>,
    /// The sheet list its cascade data was last built for (see `styles::CascadeEntry`).
    pub(crate) cascade_key: Option<Box<[usize]>>,
}

/// Document-level shadow state.
#[derive(Default)]
pub(crate) struct ShadowDocState {
    /// Live shadow roots.
    pub(crate) roots: Vec<NodeId>,
    /// Something `:host-context()` matching may depend on changed since the last flush.
    pub(crate) host_context_dirty: bool,
    /// The `:host-context()` arguments this document's sheets used (shared with its
    /// stylesheet loads, which rewrite off the document).
    pub(crate) host_context: std::sync::Arc<HostContextRegistry>,
    /// The registered `:host-context()` arguments, parsed (None if they don't parse).
    pub(crate) host_context_selectors: Vec<(Atom, Option<SelectorList<SelectorImpl>>)>,
    /// Hosts whose slot assignment must be recomputed before styling, in the order they were
    /// marked (an ordered set: the list and its members).
    pub(crate) dirty_hosts: Vec<NodeId>,
    pub(crate) dirty_host_set: HashSet<NodeId>,
    /// Shadow roots whose sheet list changed.
    pub(crate) dirty_roots: Vec<NodeId>,
    /// Slots whose assigned nodes changed since the last `take_slot_changes`, in order, at
    /// most [`MAX_SLOT_CHANGES`] (an ordered set: the list and its members). Freed slots leave.
    pub(crate) slot_changes: Vec<NodeId>,
    pub(crate) slot_change_set: HashSet<NodeId>,
    /// Constructed sheets, adoption and `<style>` interning.
    pub(crate) sheets: ShadowSheets,
}

impl Node {
    #[inline]
    pub(crate) fn shadow_root_id(&self) -> Option<NodeId> {
        self.shadow.as_ref().and_then(|s| s.shadow_root)
    }

    #[inline]
    pub(crate) fn assigned_slot_id(&self) -> Option<NodeId> {
        self.shadow.as_ref().and_then(|s| s.assigned_slot)
    }

    #[inline]
    pub(crate) fn root_data(&self) -> Option<&ShadowRootData> {
        self.shadow.as_ref().and_then(|s| s.root.as_deref())
    }

    #[inline]
    pub(crate) fn root_data_mut(&mut self) -> Option<&mut ShadowRootData> {
        self.shadow.as_mut().and_then(|s| s.root.as_deref_mut())
    }

    #[inline]
    pub(crate) fn shadow_mut(&mut self) -> &mut ShadowData {
        if self.shadow.is_none() {
            self.tree().note_shadow_state();
        }
        self.shadow.get_or_insert_with(Default::default)
    }

    /// Whether this is an HTML `<slot>` element.
    pub fn is_slot(&self) -> bool {
        matches!(&self.data, NodeData::Element(el)
            if el.name.local == local_name!("slot") && el.name.ns == ns!(html))
    }

    /// The nearest shadow root among the ancestors (None in the document tree).
    #[inline]
    pub(crate) fn containing_shadow_root_id(&self) -> Option<NodeId> {
        if !self.has_shadow_roots_in_tree() {
            return None;
        }
        self.containing_shadow_root_id_slow()
    }

    #[inline(never)]
    fn containing_shadow_root_id_slow(&self) -> Option<NodeId> {
        let mut current = self.parent;
        while let Some(id) = current {
            let node = self.with(id);
            if node.flags.is_shadow_root() {
                return Some(id);
            }
            current = node.parent;
        }
        None
    }

    /// The hidden `:host-context()` states of this host (matched by Stylo only).
    pub(crate) fn host_context_states(&self) -> &[Atom] {
        self.shadow
            .as_ref()
            .map_or(&[][..], |s| s.host_context_states.as_slice())
    }

    /// The custom states of this element (set by the embedder).
    pub fn custom_states(&self) -> &[Atom] {
        self.shadow
            .as_ref()
            .map_or(&[][..], |s| s.custom_states.as_slice())
    }
}

/// Whether `name` is a valid custom element name (enough for `:defined`: it has a hyphen
/// and starts with a lowercase ASCII letter).
pub(crate) fn is_custom_element_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase()) && name.contains('-')
}

/// The `:defined` state of a new element: every element that is not a custom element.
/// Static atoms (the names html5ever knows) are never custom element names: the hyphenated
/// ones are the spec's reserved names (`font-face`, `annotation-xml`, ...). Checking that
/// first spares the parser a string scan per element.
#[inline]
pub(crate) fn initial_defined_state(name: &QualName) -> ElementState {
    if name.ns == ns!(html) && !name.local.is_static() && is_custom_element_name(&name.local) {
        ElementState::empty()
    } else {
        ElementState::DEFINED
    }
}

/// Reads.
impl BaseDocument {
    /// The shadow root attached to `host`.
    pub fn shadow_root_of(&self, host: NodeId) -> Option<NodeId> {
        self.get_node(host)?.shadow_root_id()
    }

    /// The host of the shadow root `root`.
    pub fn shadow_host_of(&self, root: NodeId) -> Option<NodeId> {
        let node = self.get_node(root)?;
        node.flags.is_shadow_root().then_some(node.parent?)
    }

    /// The mode `root` was attached with.
    pub fn shadow_root_mode(&self, root: NodeId) -> Option<ShadowRootMode> {
        Some(self.get_node(root)?.root_data()?.mode)
    }

    /// Whether `id` is a shadow root.
    pub fn is_shadow_root(&self, id: NodeId) -> bool {
        self.get_node(id).is_some_and(|n| n.flags.is_shadow_root())
    }

    /// The shadow root whose tree contains `id` (None in the document tree).
    pub fn containing_shadow_root(&self, id: NodeId) -> Option<NodeId> {
        self.get_node(id)?.containing_shadow_root_id()
    }

    /// Children of `id` in the composed tree (see [`Node::composed_children`]).
    pub fn composed_children(&self, id: NodeId) -> &[NodeId] {
        self.nodes[id].composed_children()
    }

    /// The parent of `id` on the event path: a shadow root's child goes to the root, a root
    /// to its host, a light child of a host to its assigned slot (None when unassigned),
    /// any other node to its parent.
    pub fn composed_parent(&self, id: NodeId) -> Option<NodeId> {
        let node = self.get_node(id)?;
        let parent_id = node.parent?;
        let parent = &self.nodes[parent_id];
        if !node.flags.is_shadow_root() && parent.shadow_root_id().is_some() {
            return node.assigned_slot_id();
        }
        Some(parent_id)
    }

    /// The slot `node` is assigned to.
    pub fn assigned_slot(&self, node: NodeId) -> Option<NodeId> {
        self.get_node(node)?.assigned_slot_id()
    }

    /// The nodes assigned to `slot`; with `flatten`, nested slots are replaced by their own
    /// assigned nodes (or their fallback children), as `assignedNodes({ flatten: true })`.
    pub fn assigned_nodes(&self, slot: NodeId, flatten: bool) -> Vec<NodeId> {
        let mut out = Vec::new();
        let Some(node) = self.get_node(slot) else {
            return out;
        };
        let assigned = node
            .shadow
            .as_ref()
            .map_or(&[][..], |s| &s.assigned_nodes[..]);
        if !flatten {
            out.extend_from_slice(assigned);
            return out;
        }
        self.flatten_slot_into(slot, &mut out);
        out
    }

    fn flatten_slot_into(&self, slot: NodeId, out: &mut Vec<NodeId>) {
        let node = &self.nodes[slot];
        let assigned = node
            .shadow
            .as_ref()
            .map_or(&[][..], |s| &s.assigned_nodes[..]);
        let list: &[NodeId] = if assigned.is_empty() && node.containing_shadow_root_id().is_some() {
            &node.children
        } else {
            assigned
        };
        for &id in list {
            let child = &self.nodes[id];
            if child.is_slot() && child.containing_shadow_root_id().is_some() {
                self.flatten_slot_into(id, out);
            } else if matches!(child.data, NodeData::Element(_) | NodeData::Text(_)) {
                out.push(id);
            }
        }
    }

    /// Heap the document's `:host-context()` registry holds (an estimate, for the embedder's
    /// ledger; bounded by `host_context::MAX_ARGS` and `MAX_ARG_LEN`).
    pub fn host_context_bytes(&self) -> usize {
        self.shadow.host_context.bytes()
    }

    /// Slots whose assigned nodes changed since the last call (for `slotchange`).
    pub fn take_slot_changes(&mut self) -> Vec<NodeId> {
        self.shadow.slot_change_set.clear();
        std::mem::take(&mut self.shadow.slot_changes)
    }

    /// The first element with id `id` in the tree of `scope` (a shadow root), in tree order.
    /// Ids inside shadow trees are not in the document's id map.
    pub fn get_element_by_id_in(&self, scope: NodeId, id: &str) -> Option<NodeId> {
        let mut stack: Vec<NodeId> = self.nodes[scope].children.iter().rev().copied().collect();
        while let Some(node_id) = stack.pop() {
            let node = &self.nodes[node_id];
            if node.attr(local_name!("id")) == Some(id) {
                return Some(node_id);
            }
            stack.extend(node.children.iter().rev().copied());
        }
        None
    }

    /// Whether the element matches `:defined`.
    pub fn is_defined(&self, node: NodeId) -> bool {
        self.get_node(node)
            .and_then(|n| n.element_data())
            .is_some_and(|el| el.element_state.contains(ElementState::DEFINED))
    }

    /// Whether the element has the custom state `name`.
    pub fn has_custom_state(&self, node: NodeId, name: &str) -> bool {
        self.get_node(node)
            .is_some_and(|n| n.custom_states().iter().any(|s| &**s == name))
    }
}

/// Tree mutations.
impl DocumentMutator<'_> {
    /// Attaches a shadow root to `host` and returns it. The host's children become its light
    /// tree, rendered only where slots take them.
    pub fn attach_shadow(
        &mut self,
        host: NodeId,
        mode: ShadowRootMode,
    ) -> Result<NodeId, ShadowError> {
        let host_node = &self.doc.nodes[host];
        if !matches!(host_node.data, NodeData::Element(_)) || host_node.flags.is_shadow_root() {
            return Err(ShadowError::NotAnElement);
        }
        if host_node.shadow_root_id().is_some() {
            return Err(ShadowError::AlreadyHasShadowRoot);
        }
        let in_document = host_node.flags.is_in_document();

        let name = QualName::new(None, ns!(html), LocalName::from("shadow-root"));
        let root = self
            .doc
            .create_node(NodeData::Element(Box::new(ElementData::new(
                name,
                Vec::new(),
            ))));
        {
            let node = &mut self.doc.nodes[root];
            node.parent = Some(host);
            node.flags.insert(NodeFlags::IS_SHADOW_ROOT);
            if in_document {
                node.flags.insert(NodeFlags::IS_IN_DOCUMENT);
            }
            node.shadow_mut().root = Some(Box::new(ShadowRootData {
                mode,
                styles: AuthorStyles::new(),
                tree_sheets: Vec::new(),
                adopted: Vec::new(),
                assigned_slots: Vec::new(),
                cascade_key: None,
            }));
        }
        self.doc.nodes.add_shadow_root();
        self.doc.shadow.roots.push(root);
        self.doc.mark_host_context_dirty();
        self.doc.nodes[host].shadow_mut().shadow_root = Some(root);

        // The host now renders its shadow tree: rebuild its boxes and restyle its light
        // children, whose flat-tree parent changed.
        self.doc.mark_host_dirty(host);
        let host_node = &mut self.doc.nodes[host];
        host_node.insert_damage(ALL_DAMAGE);
        host_node.set_restyle_hint(RestyleHint::restyle_subtree());
        host_node.mark_ancestors_dirty();
        self.note_mutation(in_document);
        Ok(root)
    }

    /// Marks a custom element defined or not (`:defined`).
    pub fn set_defined(&mut self, node: NodeId, defined: bool) {
        let Some(el) = self.doc.nodes[node].element_data() else {
            return;
        };
        if el.element_state.contains(ElementState::DEFINED) == defined {
            return;
        }
        let in_document = self.doc.nodes[node].flags.is_in_document();
        if in_document {
            self.doc.snapshot_node_state_only(node);
        }
        let node_ref = &mut self.doc.nodes[node];
        if let Some(el) = node_ref.element_data_mut() {
            el.element_state.set(ElementState::DEFINED, defined);
        }
        node_ref.set_restyle_hint(RestyleHint::restyle_subtree());
        self.note_mutation(in_document);
    }

    /// Adds or removes the custom state `name` (`:state(name)`).
    pub fn set_custom_state(&mut self, node: NodeId, name: &str, on: bool) {
        // Names with the reserved prefix belong to `:host-context()`.
        if !self.doc.nodes[node].is_element() || name.starts_with(host_context::STATE_PREFIX) {
            return;
        }
        let has = self.doc.has_custom_state(node, name);
        if has == on {
            return;
        }
        let node_ref = &mut self.doc.nodes[node];
        let states = &mut node_ref.shadow_mut().custom_states;
        if on {
            states.push(Atom::from(name));
        } else {
            states.retain(|s| &**s != name);
        }
        self.restyle_for_state_change(node);
    }

    /// Removes every custom state of `node`.
    pub fn clear_custom_states(&mut self, node: NodeId) {
        let Some(shadow) = self.doc.nodes[node].shadow.as_mut() else {
            return;
        };
        if shadow.custom_states.is_empty() {
            return;
        }
        shadow.custom_states.clear();
        self.restyle_for_state_change(node);
    }

    /// Servo snapshots don't record custom states, so a change restyles the element's
    /// composed subtree (which also covers `:host(:state(x))` rules on a host).
    fn restyle_for_state_change(&mut self, node: NodeId) {
        let in_document = self.doc.nodes[node].flags.is_in_document();
        self.doc.nodes[node].set_restyle_hint(RestyleHint::restyle_subtree());
        self.note_mutation(in_document);
    }

    pub(crate) fn note_mutation(&mut self, in_document: bool) {
        // `:defined`/`:state()` may appear in `:host-context()` arguments.
        self.doc.mark_host_context_dirty();
        if in_document {
            self.set_mutations_occurred();
        }
    }
}

/// Bookkeeping hooks called by the mutator and the document.
impl BaseDocument {
    /// Whether the document has any shadow root. Walks that also visit shadow trees can
    /// skip their per-node checks when it has none.
    #[inline]
    pub fn has_shadow_roots(&self) -> bool {
        self.nodes.shadow_root_count() > 0
    }

    /// Whether any node of the document ever had shadow state (`Node::shadow`): a root, a
    /// slot assignment or a custom state. Never cleared, so a walk that counts that state
    /// may skip it on every node while this is false.
    #[inline]
    pub fn has_shadow_state(&self) -> bool {
        self.has_shadow_roots() || self.nodes.shadow_state_seen()
    }

    fn mark_host_dirty(&mut self, host: NodeId) {
        if self.shadow.dirty_host_set.insert(host) {
            self.shadow.dirty_hosts.push(host);
        }
    }

    /// The child list of `parent` changed by inserting or removing the subtree `subtree`.
    #[inline]
    pub(crate) fn shadow_note_child_list_change(&mut self, parent: NodeId, subtree: NodeId) {
        if self.has_shadow_roots() {
            self.shadow_note_child_list_change_slow(parent, subtree);
        }
    }

    #[inline(never)]
    fn shadow_note_child_list_change_slow(&mut self, parent: NodeId, subtree: NodeId) {
        self.mark_host_context_dirty();
        let parent_node = &self.nodes[parent];
        let is_host = parent_node.shadow_root_id().is_some();
        let root = if parent_node.flags.is_shadow_root() {
            Some(parent)
        } else {
            parent_node.containing_shadow_root_id()
        };
        if is_host {
            // A light child of a host came or went.
            self.mark_host_dirty(parent);
        }
        if let Some(root) = root {
            if self.subtree_has_slot(subtree) {
                let host = self.nodes[root].parent.unwrap();
                self.mark_host_dirty(host);
            }
        }
    }

    /// `remove_and_drop_all_children` emptied `parent`.
    #[inline]
    pub(crate) fn shadow_note_children_cleared(&mut self, parent: NodeId, had_slot: bool) {
        if self.has_shadow_roots() {
            self.shadow_note_children_cleared_slow(parent, had_slot);
        }
    }

    #[inline(never)]
    fn shadow_note_children_cleared_slow(&mut self, parent: NodeId, had_slot: bool) {
        self.mark_host_context_dirty();
        let parent_node = &self.nodes[parent];
        let is_host = parent_node.shadow_root_id().is_some();
        let root = if parent_node.flags.is_shadow_root() {
            Some(parent)
        } else {
            parent_node.containing_shadow_root_id()
        };
        if is_host {
            self.mark_host_dirty(parent);
        }
        if had_slot {
            if let Some(root) = root {
                let host = self.nodes[root].parent.unwrap();
                self.mark_host_dirty(host);
            }
        }
    }

    pub(crate) fn subtree_has_slot(&self, subtree: NodeId) -> bool {
        let mut stack = vec![subtree];
        while let Some(id) = stack.pop() {
            let node = &self.nodes[id];
            if node.is_slot() {
                return true;
            }
            stack.extend(node.children.iter().copied());
        }
        false
    }

    /// An attribute of `node` changed: `slot` on a host's child or `name` on a slot changes
    /// the assignment.
    #[inline]
    pub(crate) fn shadow_note_attribute_change(&mut self, node: NodeId, attr: &LocalName) {
        if self.has_shadow_roots() {
            self.shadow_note_attribute_change_slow(node, attr);
        }
    }

    #[inline(never)]
    fn shadow_note_attribute_change_slow(&mut self, node: NodeId, attr: &LocalName) {
        self.mark_host_context_dirty();
        if *attr == local_name!("slot") {
            if let Some(parent) = self.nodes[node].parent {
                if self.nodes[parent].shadow_root_id().is_some() {
                    self.mark_host_dirty(parent);
                }
            }
        } else if *attr == local_name!("name") && self.nodes[node].is_slot() {
            if let Some(root) = self.nodes[node].containing_shadow_root_id() {
                let host = self.nodes[root].parent.unwrap();
                self.mark_host_dirty(host);
            }
        }
    }

    /// Brings slot assignment and shadow roots' styles up to date (done before styling;
    /// call it to read `assigned_nodes`/`assigned_slot` right after mutations).
    pub fn flush_shadow_state(&mut self) {
        self.flush_slot_assignment();
        self.flush_shadow_styles();
        self.flush_host_context();
    }

    /// Sets each host's hidden `:host-context()` states: a state is on when the host or a
    /// shadow-including ancestor matches its argument. Runs only when some sheet used
    /// `:host-context()` and the tree, an attribute or a state changed since the last run.
    fn flush_host_context(&mut self) {
        let registered = self.shadow.host_context.len();
        if registered == 0 || self.shadow.roots.is_empty() {
            return;
        }
        let known = self.shadow.host_context_selectors.len();
        if registered > known {
            for (state, inner) in self.shadow.host_context.entries_from(known) {
                let selector = self.try_parse_selector_list(&inner).ok();
                self.shadow.host_context_selectors.push((state, selector));
            }
            self.shadow.host_context_dirty = true;
        }
        if !std::mem::take(&mut self.shadow.host_context_dirty) {
            return;
        }
        let mut changed = Vec::new();
        for &root in &self.shadow.roots {
            let Some(host) = self.nodes.get(root).and_then(|n| n.parent) else {
                continue;
            };
            let states: ThinVec<Atom> = self
                .shadow
                .host_context_selectors
                .iter()
                .filter(|(_, selector)| {
                    selector
                        .as_ref()
                        .is_some_and(|s| self.host_or_ancestor_matches(host, s))
                })
                .map(|(state, _)| state.clone())
                .collect();
            let current = self.nodes[host]
                .shadow
                .as_ref()
                .map_or(&[][..], |s| &s.host_context_states[..]);
            if current != &states[..] {
                changed.push((host, states));
            }
        }
        for (host, states) in changed {
            let node = &mut self.nodes[host];
            node.shadow_mut().host_context_states = states;
            node.set_restyle_hint(RestyleHint::restyle_subtree());
        }
    }

    /// Whether `host` or one of its shadow-including ancestors matches `selector`.
    fn host_or_ancestor_matches(
        &self,
        host: NodeId,
        selector: &SelectorList<SelectorImpl>,
    ) -> bool {
        let mut current = Some(host);
        while let Some(id) = current {
            let node = &self.nodes[id];
            if node.is_element()
                && !node.flags.is_shadow_root()
                && node.matches_selector_raw(selector)
            {
                return true;
            }
            current = node.parent;
        }
        false
    }

    #[inline]
    pub(crate) fn mark_host_context_dirty(&mut self) {
        self.shadow.host_context_dirty = true;
    }

    /// Fills (`on`) or empties the slots' `slotted_cache` around a style traversal.
    pub(crate) fn set_slotted_caches(&mut self, on: bool) {
        for i in 0..self.shadow.roots.len() {
            let root = self.shadow.roots[i];
            let Some(data) = self.nodes.get(root).and_then(|n| n.root_data()) else {
                continue;
            };
            for slot in data.assigned_slots.clone() {
                let cache = if on {
                    let Some(shadow) = self.nodes.get(slot).and_then(|n| n.shadow.as_ref()) else {
                        continue;
                    };
                    shadow
                        .assigned_nodes
                        .iter()
                        .map(|id| {
                            let node: *const Node = &self.nodes[*id];
                            // SAFETY: the cache only lives through the style traversal,
                            // during which no node is inserted or removed.
                            crate::stylo::BlitzNode(unsafe { &*node })
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                if let Some(shadow) = self.nodes.get_mut(slot).and_then(|n| n.shadow.as_mut()) {
                    shadow.slotted_cache = cache;
                }
            }
        }
    }

    /// Recomputes the slot assignment of every dirty host (before styling).
    pub(crate) fn flush_slot_assignment(&mut self) {
        if self.shadow.dirty_hosts.is_empty() {
            return;
        }
        self.shadow.dirty_host_set.clear();
        for host in std::mem::take(&mut self.shadow.dirty_hosts) {
            if self
                .get_node(host)
                .is_some_and(|n| n.shadow_root_id().is_some())
            {
                self.assign_slots(host);
            }
        }
    }

    /// Recomputes the assignment of `host`'s light children to the slots of its shadow tree.
    fn assign_slots(&mut self, host: NodeId) {
        let root = self.nodes[host].shadow_root_id().unwrap();

        // Slots of the shadow tree in tree order, first per name.
        let mut slots: Vec<(NodeId, String)> = Vec::new();
        let mut stack: Vec<NodeId> = self.nodes[root].children.iter().rev().copied().collect();
        while let Some(id) = stack.pop() {
            let node = &self.nodes[id];
            if node.is_slot() {
                let name = node.attr(local_name!("name")).unwrap_or_default();
                if !slots.iter().any(|(_, n)| n == name) {
                    slots.push((id, name.to_string()));
                }
            }
            stack.extend(node.children.iter().rev().copied());
        }

        let mut assignment: Vec<(NodeId, ThinVec<NodeId>)> =
            slots.iter().map(|(id, _)| (*id, ThinVec::new())).collect();
        let light = std::mem::take(&mut self.nodes[host].children);
        let mut unflattened = Vec::new();
        for &child in light.iter() {
            let node = &self.nodes[child];
            let wanted = match &node.data {
                NodeData::Element(_) => node.attr(local_name!("slot")).unwrap_or_default(),
                NodeData::Text(_) => "",
                _ => continue,
            };
            let slot = slots.iter().position(|(_, name)| name == wanted);
            let new_slot = slot.map(|i| {
                assignment[i].1.push(child);
                assignment[i].0
            });
            let node = &mut self.nodes[child];
            if node.assigned_slot_id() != new_slot {
                if new_slot.is_some() || node.shadow.is_some() {
                    node.shadow_mut().assigned_slot = new_slot;
                }
                // Its flat-tree parent changed: restyle and rebuild it.
                node.set_restyle_hint(RestyleHint::restyle_subtree());
                node.insert_damage(ALL_DAMAGE);
            }
            if new_slot.is_none() {
                unflattened.push(child);
            }
        }
        self.nodes[host].children = light;

        // Clear slots that had nodes but are no longer slots of this tree, unless another
        // tree's host already assigned them its own children (a slot moved between two roots
        // before a flush, whose new host was flushed first).
        let previous =
            std::mem::take(&mut self.nodes[root].root_data_mut().unwrap().assigned_slots);
        for old in previous {
            if assignment.iter().any(|(id, _)| *id == old) {
                continue;
            }
            let ours = self
                .nodes
                .get(old)
                .and_then(|n| n.shadow.as_ref())
                .is_some_and(|s| {
                    s.assigned_nodes
                        .iter()
                        .any(|&id| self.nodes.get(id).is_some_and(|n| n.parent == Some(host)))
                });
            if !ours {
                continue;
            }
            if let Some(node) = self.nodes.get_mut(old) {
                if let Some(shadow) = node.shadow.as_mut() {
                    if !shadow.assigned_nodes.is_empty() {
                        let gone = std::mem::take(&mut shadow.assigned_nodes);
                        self.unassign_stale(old, &gone);
                        self.record_slot_change(old);
                    }
                }
            }
        }

        let mut now_assigned = Vec::new();
        let mut changed = false;
        for (slot, nodes) in assignment {
            let node = &mut self.nodes[slot];
            let current = node
                .shadow
                .as_ref()
                .map_or(&[][..], |s| &s.assigned_nodes[..]);
            if current.is_empty() && !nodes.is_empty() {
                // The slot's fallback content leaves the flat tree.
                unflattened.extend(node.children.iter().copied());
            }
            if current != &nodes[..] {
                let old = std::mem::replace(&mut node.shadow_mut().assigned_nodes, nodes);
                self.unassign_stale(slot, &old);
                let node = &mut self.nodes[slot];
                node.insert_damage(ALL_DAMAGE);
                node.set_restyle_hint(RestyleHint::restyle_subtree());
                self.record_slot_change(slot);
                changed = true;
            }
            if self.nodes[slot]
                .shadow
                .as_ref()
                .is_some_and(|s| !s.assigned_nodes.is_empty())
            {
                now_assigned.push(slot);
            }
        }
        self.nodes[root].root_data_mut().unwrap().assigned_slots = now_assigned;
        if changed {
            self.nodes[host].insert_damage(ALL_DAMAGE);
        }
        for id in unflattened {
            self.drop_styles_of_subtree(id);
        }
    }

    /// Drops the styles of a subtree that left the flat tree (an unassigned light child, a
    /// slot's fallback content), as Stylo expects of nodes it no longer traverses. It is
    /// styled afresh if it comes back.
    fn drop_styles_of_subtree(&mut self, id: NodeId) {
        self.iter_subtree_with_shadow_mut(id, false, |id, doc, _| {
            let node = &mut doc.nodes[id];
            // No box either: box queries must not see the last layout.
            node.layout_parent.set(None);
            *node.layout_children.borrow_mut() = None;
            *node.paint_children.borrow_mut() = None;
            if let Some(element) = node.data.downcast_element_mut() {
                element.layout_data = None;
                element.inline_layout_data = None;
            }
            if node.has_snapshot() {
                let opaque = node.opaque();
                doc.snapshots.remove(&opaque);
                node.set_has_snapshot(false);
            }
            if let Some(data) = node.try_stylo_element_data() {
                if data.has_data() {
                    // SAFETY: no style traversal is running.
                    unsafe { data.clear() };
                }
            }
        });
    }

    /// The subtree `id` moved into (`in_shadow`) or out of a shadow tree within the document:
    /// its ids leave or join the document's id map. Nested shadow trees stay out.
    pub(crate) fn rescope_ids(&mut self, id: NodeId, in_shadow: bool) {
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            let node = &self.nodes[id];
            stack.extend(node.children.iter().copied());
            if let Some(value) = node.attr(local_name!("id")).map(ToString::to_string) {
                if in_shadow {
                    self.remove_from_id_map(&value, id);
                } else {
                    self.add_to_id_map(&value, id);
                }
            }
        }
    }

    /// Nodes that were assigned to `slot` and still point at it but no longer belong to
    /// its list (they left the host) become unassigned.
    fn unassign_stale(&mut self, slot: NodeId, old: &[NodeId]) {
        for &id in old {
            let still_listed = self.nodes[slot]
                .shadow
                .as_ref()
                .is_some_and(|s| s.assigned_nodes.contains(&id));
            if let Some(node) = self.nodes.get_mut(id) {
                if !still_listed && node.assigned_slot_id() == Some(slot) {
                    node.shadow_mut().assigned_slot = None;
                }
            }
        }
    }

    fn record_slot_change(&mut self, slot: NodeId) {
        let shadow = &mut self.shadow;
        if shadow.slot_changes.len() < MAX_SLOT_CHANGES && shadow.slot_change_set.insert(slot) {
            shadow.slot_changes.push(slot);
        }
    }

    /// `node` is being freed: drop its shadow root's subtree and forget document-level
    /// state that refers to it.
    pub(crate) fn shadow_forget_dropped_node(
        &mut self,
        node_id: NodeId,
        node: &mut Node,
        on_drop: &mut dyn FnMut(NodeId),
    ) {
        self.forget_stylesheet_owner(node_id);
        let Some(shadow) = node.shadow.take() else {
            return;
        };
        if self.shadow.slot_change_set.remove(&node_id) {
            self.shadow.slot_changes.retain(|&s| s != node_id);
        }
        if self.shadow.dirty_host_set.remove(&node_id) {
            self.shadow.dirty_hosts.retain(|&h| h != node_id);
        }
        // Leave the slot it was assigned to, and unassign the nodes of a slot.
        if let Some(slot) = shadow.assigned_slot {
            if let Some(slot_shadow) = self.nodes.get_mut(slot).and_then(|n| n.shadow.as_mut()) {
                if let Some(pos) = slot_shadow
                    .assigned_nodes
                    .iter()
                    .position(|id| *id == node_id)
                {
                    slot_shadow.assigned_nodes.remove(pos);
                    self.nodes[slot].insert_damage(ALL_DAMAGE);
                    self.record_slot_change(slot);
                }
            }
        }
        for id in shadow.assigned_nodes {
            if let Some(assigned) = self.nodes.get_mut(id) {
                if assigned.assigned_slot_id() == Some(node_id) {
                    assigned.shadow_mut().assigned_slot = None;
                }
            }
        }
        if let Some(root) = shadow.shadow_root {
            self.drop_node_ignoring_parent_with(root, on_drop);
        }
        if let Some(root_data) = shadow.root {
            self.forget_shadow_root(node_id, *root_data);
        }
    }
}
