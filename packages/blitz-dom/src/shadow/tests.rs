use blitz_traits::node_id::NodeId;
use blitz_traits::shell::{ColorScheme, Viewport};
use markup5ever::{LocalName, QualName, ns};

use super::{ShadowError, ShadowRootMode, SheetScope};
use crate::{Attribute, BaseDocument, DocumentConfig, DocumentMutator};

const RED: &str = "rgb(255, 0, 0)";
const GREEN: &str = "rgb(0, 128, 0)";
const BLUE: &str = "rgb(0, 0, 255)";
const BLACK: &str = "rgb(0, 0, 0)";

fn el(m: &mut DocumentMutator<'_>, tag: &str, attrs: &[(&str, &str)]) -> NodeId {
    let attrs = attrs
        .iter()
        .map(|(name, value)| Attribute {
            name: QualName::new(None, ns!(), LocalName::from(*name)),
            value: value.to_string(),
        })
        .collect();
    m.create_element(QualName::new(None, ns!(html), LocalName::from(tag)), attrs)
}

fn style(m: &mut DocumentMutator<'_>, css: &str) -> NodeId {
    let style = el(m, "style", &[]);
    let text = m.create_text_node(css);
    m.append_children(style, &[text]);
    style
}

fn attr(name: &str) -> QualName {
    QualName::new(None, ns!(), LocalName::from(name))
}

/// A document `<html><style>{css}</style><body style="margin: 0"></body></html>`.
fn document(css: &str) -> (BaseDocument, NodeId) {
    let mut doc = BaseDocument::new(DocumentConfig {
        viewport: Some(Viewport::new(800, 600, 1.0, ColorScheme::Light)),
        ..Default::default()
    });
    let root = doc.root_node().id;
    let body = {
        let mut m = doc.mutate();
        let html = el(&mut m, "html", &[]);
        let sheet = style(&mut m, css);
        let body = el(&mut m, "body", &[("style", "margin: 0")]);
        m.append_children(html, &[sheet, body]);
        m.append_children(root, &[html]);
        body
    };
    (doc, body)
}

fn color(doc: &BaseDocument, id: NodeId) -> String {
    doc.resolved_style_value(id, "color")
}

#[test]
fn light_dom_is_untouched_and_slots_compose() {
    let (mut doc, body) = document("");
    let (host, a, b, root, slot_default, slot_named, fallback) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        let a = el(&mut m, "p", &[]);
        let b = el(&mut m, "span", &[("slot", "side")]);
        m.append_children(host, &[a, b]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let slot_default = el(&mut m, "slot", &[]);
        let fallback = m.create_text_node("fallback");
        m.append_children(slot_default, &[fallback]);
        let slot_named = el(&mut m, "slot", &[("name", "side")]);
        m.append_children(root, &[slot_default, slot_named]);
        (host, a, b, root, slot_default, slot_named, fallback)
    };
    assert_eq!(
        doc.mutate().attach_shadow(host, ShadowRootMode::Open),
        Err(ShadowError::AlreadyHasShadowRoot)
    );
    // Light tree untouched; the composed tree goes through the shadow root.
    assert_eq!(doc.nodes[host].children.as_slice(), &[a, b]);
    assert_eq!(doc.shadow_root_of(host), Some(root));
    assert_eq!(doc.shadow_host_of(root), Some(host));
    assert_eq!(doc.shadow_root_mode(root), Some(ShadowRootMode::Open));
    assert!(doc.is_shadow_root(root));
    assert_eq!(doc.composed_children(host), &[slot_default, slot_named]);
    doc.flush_shadow_state();
    assert_eq!(doc.composed_children(slot_default), &[a]);
    assert_eq!(doc.composed_children(slot_named), &[b]);
    assert_eq!(doc.assigned_slot(a), Some(slot_default));
    assert_eq!(doc.containing_shadow_root(slot_named), Some(root));
    assert_eq!(doc.containing_shadow_root(a), None);
    // Slot children (fallback) are still its DOM children.
    assert_eq!(doc.nodes[slot_default].children.as_slice(), &[fallback]);
    // Event path: slotted node -> slot -> root -> host.
    assert_eq!(doc.composed_parent(a), Some(slot_default));
    assert_eq!(doc.composed_parent(slot_default), Some(root));
    assert_eq!(doc.composed_parent(root), Some(host));
    let chain = doc.node_chain(a);
    assert_eq!(&chain[..4], &[a, slot_default, root, host]);
    assert!(chain.contains(&body));

    // Removing the named child: its slot falls back to its own children (none here).
    doc.mutate().remove_node(b);
    doc.flush_shadow_state();
    assert!(doc.composed_children(slot_named).is_empty());
    assert_eq!(doc.nodes[host].children.as_slice(), &[a]);
    assert_eq!(doc.assigned_slot(b), None);
}

#[test]
fn slot_assignment_follows_attributes_and_records_changes() {
    let (mut doc, body) = document("");
    let (host, a, b, text, first, second, named) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        let a = el(&mut m, "p", &[("slot", "x")]);
        let b = el(&mut m, "p", &[]);
        let text = m.create_text_node("t");
        m.append_children(host, &[a, b, text]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Closed).unwrap();
        let first = el(&mut m, "slot", &[]);
        let second = el(&mut m, "slot", &[]);
        let named = el(&mut m, "slot", &[("name", "x")]);
        m.append_children(root, &[first, second, named]);
        (host, a, b, text, first, second, named)
    };
    doc.flush_shadow_state();
    // The first default slot in tree order takes the text and the unnamed element.
    assert_eq!(doc.assigned_nodes(first, false), vec![b, text]);
    assert!(doc.assigned_nodes(second, false).is_empty());
    assert_eq!(doc.assigned_nodes(named, false), vec![a]);
    let mut changes = doc.take_slot_changes();
    changes.sort();
    let mut expected = vec![first, named];
    expected.sort();
    assert_eq!(changes, expected);

    // `slot` attribute change on a host child.
    doc.mutate().set_attribute(b, attr("slot"), "x");
    doc.flush_shadow_state();
    assert_eq!(doc.assigned_nodes(named, false), vec![a, b]);
    assert_eq!(doc.assigned_nodes(first, false), vec![text]);
    assert_eq!(doc.take_slot_changes().len(), 2);

    // `name` change of a slot.
    doc.mutate().set_attribute(named, attr("name"), "y");
    doc.flush_shadow_state();
    assert!(doc.assigned_nodes(named, false).is_empty());
    assert_eq!(doc.assigned_slot(a), None);

    // Removing the default slot moves its nodes to the next one.
    doc.mutate().remove_node(first);
    doc.flush_shadow_state();
    assert_eq!(doc.assigned_nodes(second, false), vec![text]);
    assert!(doc.take_slot_changes().contains(&first));
    assert_eq!(
        doc.shadow_root_mode(doc.shadow_root_of(host).unwrap()),
        Some(ShadowRootMode::Closed)
    );
}

#[test]
fn nested_hosts_flatten_slots() {
    let (mut doc, body) = document("");
    let (outer_slot, inner_slot, item) = {
        let mut m = doc.mutate();
        let outer = el(&mut m, "div", &[]);
        let item = el(&mut m, "span", &[]);
        m.append_children(outer, &[item]);
        m.append_children(body, &[outer]);
        let outer_root = m.attach_shadow(outer, ShadowRootMode::Open).unwrap();
        // The outer tree has an inner host whose light child is the outer slot.
        let inner = el(&mut m, "div", &[]);
        let outer_slot = el(&mut m, "slot", &[]);
        m.append_children(inner, &[outer_slot]);
        m.append_children(outer_root, &[inner]);
        let inner_root = m.attach_shadow(inner, ShadowRootMode::Open).unwrap();
        let inner_slot = el(&mut m, "slot", &[]);
        m.append_children(inner_root, &[inner_slot]);
        (outer_slot, inner_slot, item)
    };
    doc.resolve(0.0);
    assert_eq!(doc.assigned_nodes(outer_slot, false), vec![item]);
    assert_eq!(doc.assigned_nodes(inner_slot, false), vec![outer_slot]);
    assert_eq!(doc.assigned_nodes(inner_slot, true), vec![item]);
    assert_eq!(doc.node_chain(item)[..3], [item, outer_slot, inner_slot]);
}

#[test]
fn slotted_content_is_laid_out_inside_the_shadow_wrapper() {
    let (mut doc, body) = document("");
    let (wrapper, p, unassigned, fallback_text_parent) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        let p = el(&mut m, "p", &[("style", "height: 20px; margin: 0")]);
        let unassigned = el(
            &mut m,
            "p",
            &[("slot", "nowhere"), ("style", "height: 50px")],
        );
        m.append_children(host, &[p, unassigned]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let top = el(&mut m, "div", &[("style", "height: 7px")]);
        let wrapper = el(
            &mut m,
            "div",
            &[("style", "padding-left: 10px; width: 100px; height: 30px")],
        );
        let slot = el(&mut m, "slot", &[]);
        m.append_children(wrapper, &[slot]);
        let other = el(&mut m, "slot", &[("name", "other")]);
        let fallback = el(&mut m, "div", &[("style", "height: 11px")]);
        m.append_children(other, &[fallback]);
        m.append_children(root, &[top, wrapper, other]);
        (wrapper, p, unassigned, fallback)
    };
    doc.resolve(0.0);
    let rect = doc.get_client_bounding_rect(p).unwrap();
    assert_eq!(
        (rect.x, rect.y, rect.width, rect.height),
        (10.0, 7.0, 100.0, 20.0)
    );
    let wrapper_rect = doc.get_client_bounding_rect(wrapper).unwrap();
    assert_eq!(wrapper_rect.y, 7.0);
    // Fallback content of a slot with nothing assigned renders.
    let fallback = doc.get_client_bounding_rect(fallback_text_parent).unwrap();
    assert_eq!((fallback.y, fallback.height), (37.0, 11.0));
    // The host's own height comes from its shadow tree, not the unassigned light child.
    let body_rect = doc.get_client_bounding_rect(body).unwrap();
    assert_eq!(body_rect.height, 48.0);
    assert!(
        doc.get_client_bounding_rect(unassigned)
            .is_none_or(|r| r.height == 0.0 || r.width == 0.0)
            || doc.nodes[unassigned].layout_parent.get().is_none()
    );

    // Hit testing reaches into the shadow tree.
    let hit = doc.hit(15.0, 10.0).unwrap();
    assert_eq!(hit.node_id, p);
    let hit = doc.hit(5.0, 3.0).unwrap();
    assert_ne!(hit.node_id, body);

    // A second mutation after the first resolve: the dirty bits reach slotted content.
    doc.mutate().set_style_property(p, "height", "40px");
    doc.resolve(0.0);
    assert_eq!(doc.get_client_bounding_rect(p).unwrap().height, 40.0);
    doc.mutate()
        .set_style_property(wrapper, "padding-left", "20px");
    doc.resolve(0.0);
    assert_eq!(doc.get_client_bounding_rect(p).unwrap().x, 20.0);
}

#[test]
fn styles_are_scoped_to_their_tree() {
    let (mut doc, body) = document(
        "p { color: rgb(255, 0, 0) } .host > p { color: rgb(0, 0, 255) } span { color: rgb(0, 128, 0) }",
    );
    let (host, light_p, shadow_p, shadow_span, slotted_span) = {
        let mut m = doc.mutate();
        let host = el(
            &mut m,
            "div",
            &[("class", "host"), ("style", "color: rgb(1, 2, 3)")],
        );
        let light_p = el(&mut m, "p", &[]);
        let slotted_span = el(&mut m, "span", &[]);
        m.append_children(host, &[light_p, slotted_span]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let sheet = style(
            &mut m,
            "span { color: rgb(0, 0, 255) } slot { color: rgb(9, 9, 9) }",
        );
        let shadow_p = el(&mut m, "p", &[]);
        let shadow_span = el(&mut m, "span", &[]);
        let slot = el(&mut m, "slot", &[]);
        m.append_children(root, &[sheet, shadow_p, shadow_span, slot]);
        (host, light_p, shadow_p, shadow_span, slotted_span)
    };
    doc.resolve(0.0);
    // Document rules match light content (also when slotted), not shadow content.
    assert_eq!(color(&doc, light_p), BLUE);
    assert_eq!(color(&doc, slotted_span), GREEN);
    // A shadow child inherits from the host; `.host > p` does not reach into the tree.
    assert_eq!(color(&doc, shadow_p), "rgb(1, 2, 3)");
    // Shadow rules match shadow content only.
    assert_eq!(color(&doc, shadow_span), BLUE);
    assert_eq!(color(&doc, host), "rgb(1, 2, 3)");
    let _ = RED;
    // Without a rule, slotted content inherits from its slot.
    doc.mutate().set_attribute(slotted_span, attr("class"), "x");
    let (mut doc2, body2) = document("");
    let text_holder = {
        let mut m = doc2.mutate();
        let host = el(&mut m, "div", &[]);
        let holder = el(&mut m, "b", &[]);
        m.append_children(host, &[holder]);
        m.append_children(body2, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let slot = el(&mut m, "slot", &[("style", "color: rgb(0, 128, 0)")]);
        m.append_children(root, &[slot]);
        holder
    };
    doc2.resolve(0.0);
    assert_eq!(color(&doc2, text_holder), GREEN);
}

#[test]
fn host_slotted_part_and_host_context_rules() {
    let (mut doc, body) = document(
        "x-a::part(label) { color: rgb(0, 0, 255) } x-b::part(inner) { color: rgb(0, 128, 0) }",
    );
    let (dark, host, label, slotted, plain_host, outer_b, inner_label) = {
        let mut m = doc.mutate();
        let dark = el(&mut m, "section", &[("class", "dark")]);
        let host = el(&mut m, "x-a", &[]);
        let slotted = el(&mut m, "p", &[]);
        m.append_children(host, &[slotted]);
        let plain_host = el(&mut m, "x-a", &[("class", "x")]);
        m.append_children(dark, &[host]);
        m.append_children(body, &[dark, plain_host]);
        let css = ":host { color: rgb(255, 0, 0) } :host(.x) { color: rgb(0, 128, 0) } \
                   :host-context(.dark) div { color: rgb(0, 0, 255) } \
                   ::slotted(p) { color: rgb(0, 128, 0) } div { color: rgb(5, 5, 5) }";
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let sheet = style(&mut m, css);
        let label = el(&mut m, "div", &[("part", "label")]);
        let slot = el(&mut m, "slot", &[]);
        m.append_children(root, &[sheet, label, slot]);
        let root2 = m.attach_shadow(plain_host, ShadowRootMode::Open).unwrap();
        let sheet2 = style(&mut m, css);
        let div2 = el(&mut m, "div", &[]);
        m.append_children(root2, &[sheet2, div2]);

        // x-b exports the `label` part of its inner x-c as `inner`.
        let outer_b = el(&mut m, "x-b", &[]);
        m.append_children(body, &[outer_b]);
        let b_root = m.attach_shadow(outer_b, ShadowRootMode::Open).unwrap();
        let inner_c = el(&mut m, "x-c", &[("exportparts", "label: inner")]);
        m.append_children(b_root, &[inner_c]);
        let c_root = m.attach_shadow(inner_c, ShadowRootMode::Open).unwrap();
        let inner_label = el(&mut m, "span", &[("part", "label")]);
        m.append_children(c_root, &[inner_label]);
        (dark, host, label, slotted, plain_host, outer_b, inner_label)
    };
    doc.resolve(0.0);
    assert_eq!(color(&doc, host), RED);
    assert_eq!(color(&doc, plain_host), GREEN);
    assert_eq!(color(&doc, slotted), GREEN);
    // `::part(label)` from the document beats the shadow tree's `div` rule.
    assert_eq!(color(&doc, label), BLUE);
    assert_eq!(color(&doc, inner_label), GREEN);
    let _ = outer_b;

    // `:host-context(.dark)` matches on the host itself ...
    let plain_root = doc.shadow_root_of(plain_host).unwrap();
    let plain_div = doc.nodes[plain_root].children[1];
    assert_eq!(color(&doc, plain_div), "rgb(5, 5, 5)");
    doc.mutate()
        .set_attribute(plain_host, attr("class"), "x dark");
    doc.resolve(0.0);
    assert_eq!(color(&doc, plain_div), BLUE);
    doc.mutate().set_attribute(plain_host, attr("class"), "x");
    doc.resolve(0.0);
    assert_eq!(color(&doc, plain_div), "rgb(5, 5, 5)");
    // ... and through a `.dark` ancestor in the document.
    let host_root = doc.shadow_root_of(host).unwrap();
    let extra = {
        let mut m = doc.mutate();
        let extra = el(&mut m, "div", &[]);
        m.append_children(host_root, &[extra]);
        extra
    };
    doc.resolve(0.0);
    assert_eq!(color(&doc, extra), BLUE);
    // The hidden state is not an embedder-visible custom state.
    assert!(doc.nodes[host].custom_states().is_empty());
    doc.mutate().set_attribute(dark, attr("class"), "");
    doc.resolve(0.0);
    assert_eq!(color(&doc, extra), "rgb(5, 5, 5)");
    doc.mutate().set_attribute(dark, attr("class"), "dark");
    doc.resolve(0.0);
    assert_eq!(color(&doc, extra), BLUE);

    // Removing `exportparts` stops the outer rule.
    let inner_c = doc.nodes[doc.shadow_root_of(outer_b).unwrap()].children[0];
    doc.mutate().clear_attribute(inner_c, attr("exportparts"));
    doc.resolve(0.0);
    assert_eq!(color(&doc, inner_label), BLACK);
}

#[test]
fn defined_and_custom_states() {
    let (mut doc, body) = document(
        "x-a:not(:defined) { color: rgb(255, 0, 0) } x-a:defined { color: rgb(0, 128, 0) } \
         x-a:state(on) span { color: rgb(0, 0, 255) } p:defined { color: rgb(0, 128, 0) }",
    );
    let (a, sibling, span, p, host) = {
        let mut m = doc.mutate();
        let a = el(&mut m, "x-a", &[]);
        let sibling = el(&mut m, "x-a", &[]);
        let span = el(&mut m, "span", &[]);
        m.append_children(a, &[span]);
        let p = el(&mut m, "p", &[]);
        let host = el(&mut m, "x-h", &[]);
        m.append_children(body, &[a, sibling, p, host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let sheet = style(&mut m, ":host(:state(big)) { color: rgb(0, 0, 255) }");
        m.append_children(root, &[sheet]);
        (a, sibling, span, p, host)
    };
    doc.resolve(0.0);
    assert_eq!(color(&doc, a), RED);
    assert_eq!(color(&doc, p), GREEN);
    assert!(!doc.is_defined(a) && doc.is_defined(p));

    // Same-named siblings that differ must not share styles.
    doc.mutate().set_defined(a, true);
    doc.resolve(0.0);
    assert_eq!(color(&doc, a), GREEN);
    assert_eq!(color(&doc, sibling), RED);

    doc.mutate().set_custom_state(a, "on", true);
    doc.resolve(0.0);
    assert!(doc.has_custom_state(a, "on"));
    assert_eq!(color(&doc, span), BLUE);
    doc.mutate().set_custom_state(a, "on", false);
    doc.resolve(0.0);
    assert_eq!(color(&doc, span), GREEN);

    assert_eq!(color(&doc, host), BLACK);
    doc.mutate().set_custom_state(host, "big", true);
    doc.resolve(0.0);
    assert_eq!(color(&doc, host), BLUE);
    doc.mutate().clear_custom_states(host);
    doc.resolve(0.0);
    assert_eq!(color(&doc, host), BLACK);
}

#[test]
fn constructed_sheets_share_cascade_data() {
    let (mut doc, body) = document("");
    let (r1, r2, d1, d2, sheet) = {
        let mut m = doc.mutate();
        let h1 = el(&mut m, "x-a", &[]);
        let h2 = el(&mut m, "x-a", &[]);
        m.append_children(body, &[h1, h2]);
        let r1 = m.attach_shadow(h1, ShadowRootMode::Open).unwrap();
        let r2 = m.attach_shadow(h2, ShadowRootMode::Open).unwrap();
        let d1 = el(&mut m, "div", &[]);
        let d2 = el(&mut m, "div", &[]);
        m.append_children(r1, &[d1]);
        m.append_children(r2, &[d2]);
        let sheet = m.create_sheet().unwrap();
        m.replace_sheet(sheet, "div { color: rgb(0, 0, 255) }")
            .unwrap();
        m.set_adopted_sheets(SheetScope::ShadowRoot(r1), &[sheet])
            .unwrap();
        m.set_adopted_sheets(SheetScope::ShadowRoot(r2), &[sheet])
            .unwrap();
        (r1, r2, d1, d2, sheet)
    };
    doc.resolve(0.0);
    assert_eq!(color(&doc, d1), BLUE);
    assert_eq!(color(&doc, d2), BLUE);
    let data1 = doc.shadow_root_cascade_data(r1).unwrap();
    assert_eq!(data1, doc.shadow_root_cascade_data(r2).unwrap());

    // Replacing updates every adopter, which still share.
    doc.mutate()
        .replace_sheet(sheet, "div { color: rgb(0, 128, 0) }")
        .unwrap();
    doc.resolve(0.0);
    assert_eq!(color(&doc, d1), GREEN);
    assert_eq!(color(&doc, d2), GREEN);
    assert_eq!(
        doc.shadow_root_cascade_data(r1),
        doc.shadow_root_cascade_data(r2)
    );

    // The document adopts too, after its own sheets.
    doc.mutate()
        .set_adopted_sheets(SheetScope::Document, &[sheet])
        .unwrap();
    let light = {
        let mut m = doc.mutate();
        let light = el(&mut m, "div", &[]);
        m.append_children(body, &[light]);
        light
    };
    doc.resolve(0.0);
    assert_eq!(color(&doc, light), GREEN);

    // Release: freed only once nothing adopts it.
    doc.mutate().release_sheet(sheet);
    assert_eq!(doc.constructed_sheet_count(), 1);
    assert_eq!(
        doc.mutate()
            .set_adopted_sheets(SheetScope::ShadowRoot(r1), &[sheet]),
        Err(ShadowError::UnknownSheet)
    );
    {
        let mut m = doc.mutate();
        m.set_adopted_sheets(SheetScope::ShadowRoot(r1), &[])
            .unwrap();
        m.set_adopted_sheets(SheetScope::ShadowRoot(r2), &[])
            .unwrap();
        m.set_adopted_sheets(SheetScope::Document, &[]).unwrap();
    }
    assert_eq!(doc.constructed_sheet_count(), 0);
    doc.resolve(0.0);
    assert_eq!(color(&doc, d1), BLACK);
    assert_eq!(color(&doc, light), BLACK);
    assert_eq!(
        doc.mutate().replace_sheet(sheet, ""),
        Err(ShadowError::UnknownSheet)
    );
}

#[test]
fn constructed_sheets_are_bounded() {
    let (mut doc, _) = document("");
    let mut m = doc.mutate();
    for _ in 0..super::styles::MAX_CONSTRUCTED_SHEETS {
        m.create_sheet().unwrap();
    }
    assert_eq!(m.create_sheet(), Err(ShadowError::TooManySheets));
}

#[test]
fn identical_style_elements_share_one_sheet() {
    let (mut doc, body) = document("");
    let css = "div { color: rgb(0, 0, 255) }";
    let (r1, r2, r3, s1, s2) = {
        let mut m = doc.mutate();
        let hosts: Vec<NodeId> = (0..3).map(|_| el(&mut m, "x-a", &[])).collect();
        m.append_children(body, &hosts);
        let roots: Vec<NodeId> = hosts
            .iter()
            .map(|h| m.attach_shadow(*h, ShadowRootMode::Open).unwrap())
            .collect();
        // One `<style>` gets its text before it is inserted, as Lit does.
        let s1 = style(&mut m, css);
        let s2 = style(&mut m, css);
        let s3 = style(&mut m, "div { color: rgb(0, 128, 0) }");
        m.append_children(roots[0], &[s1]);
        m.append_children(roots[1], &[s2]);
        m.append_children(roots[2], &[s3]);
        (roots[0], roots[1], roots[2], s1, s2)
    };
    doc.resolve(0.0);
    let sheet_of = |doc: &BaseDocument, id: NodeId| match &doc.nodes[id]
        .element_data()
        .unwrap()
        .special_data
    {
        crate::node::SpecialElementData::Stylesheet(sheet) => sheet.clone(),
        _ => panic!("no sheet"),
    };
    assert!(sheet_of(&doc, s1) == sheet_of(&doc, s2));
    assert_eq!(
        doc.shadow_root_cascade_data(r1),
        doc.shadow_root_cascade_data(r2)
    );
    assert_ne!(
        doc.shadow_root_cascade_data(r1),
        doc.shadow_root_cascade_data(r3)
    );
    // Shadow sheets never reach the document's author sheets.
    assert_eq!(doc.author_stylesheets().count(), 1);

    // A `<style>` moved from the document into a shadow tree is rescoped.
    let (moved, div) = {
        let mut m = doc.mutate();
        let moved = style(&mut m, "b { color: rgb(0, 128, 0) }");
        m.append_children(body, &[moved]);
        let div = el(&mut m, "b", &[]);
        m.append_children(r1, &[div]);
        (moved, div)
    };
    doc.resolve(0.0);
    assert_eq!(doc.author_stylesheets().count(), 2);
    assert_eq!(color(&doc, div), BLACK);
    doc.mutate().append_children(r1, &[moved]);
    doc.resolve(0.0);
    assert_eq!(doc.author_stylesheets().count(), 1);
    assert_eq!(color(&doc, div), GREEN);
}

#[test]
fn ids_in_shadow_trees_stay_out_of_the_document_map() {
    let (mut doc, body) = document("");
    let (root, inner) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let inner = el(&mut m, "div", &[("id", "inner")]);
        m.append_children(root, &[inner]);
        (root, inner)
    };
    assert_eq!(doc.get_element_by_id("inner"), None);
    assert_eq!(doc.get_element_by_id_in(root, "inner"), Some(inner));
    doc.mutate().set_attribute(inner, attr("id"), "renamed");
    assert_eq!(doc.get_element_by_id("renamed"), None);
    assert_eq!(doc.get_element_by_id_in(root, "renamed"), Some(inner));
}

#[test]
fn dropping_a_host_frees_its_shadow_tree() {
    let (mut doc, body) = document("");
    let (host, root, inner, inner_text, sheet) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let sheet_style = style(&mut m, "div { color: red }");
        let inner = el(&mut m, "div", &[]);
        let inner_text = m.create_text_node("x");
        m.append_children(inner, &[inner_text]);
        m.append_children(root, &[sheet_style, inner]);
        let sheet = m.create_sheet().unwrap();
        m.set_adopted_sheets(SheetScope::ShadowRoot(root), &[sheet])
            .unwrap();
        m.release_sheet(sheet);
        (host, root, inner, inner_text, sheet)
    };
    doc.resolve(0.0);
    let before = doc.nodes.len();
    doc.mutate().remove_and_drop_node(host);
    for id in [host, root, inner, inner_text] {
        assert!(doc.get_node(id).is_none());
    }
    assert_eq!(doc.nodes.len(), before - 6);
    assert_eq!(doc.nodes.shadow_root_count(), 0);
    assert_eq!(doc.constructed_sheet_count(), 0);
    let _ = sheet;
    doc.resolve(0.0);
}

#[test]
fn removing_and_reinserting_a_host_keeps_its_shadow_styles() {
    let (mut doc, body) = document("");
    let (host, inner) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let sheet = style(&mut m, "span { color: rgb(0, 0, 255) }");
        let inner = el(&mut m, "span", &[]);
        m.append_children(root, &[sheet, inner]);
        (host, inner)
    };
    doc.resolve(0.0);
    assert_eq!(color(&doc, inner), BLUE);
    doc.mutate().remove_node(host);
    assert!(!doc.nodes[inner].flags.is_in_document());
    doc.mutate().append_children(body, &[host]);
    assert!(doc.nodes[inner].flags.is_in_document());
    doc.resolve(0.0);
    assert_eq!(color(&doc, inner), BLUE);
}

#[test]
fn hovering_shadow_content_hovers_the_host() {
    let (mut doc, body) = document("");
    let (host, inner) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let sheet = style(
            &mut m,
            ":host(:hover) { color: rgb(0, 0, 255) } div { height: 10px }",
        );
        let inner = el(&mut m, "div", &[]);
        m.append_children(root, &[sheet, inner]);
        (host, inner)
    };
    doc.resolve(0.0);
    assert_eq!(color(&doc, host), BLACK);
    doc.set_hover_to(5.0, 5.0);
    assert_eq!(doc.get_hover_node_id(), Some(inner));
    doc.resolve(0.0);
    assert_eq!(color(&doc, host), BLUE);
}

#[test]
fn invalidation_reaches_slotted_content_and_skips_unassigned() {
    let (mut doc, body) = document(".on p { color: rgb(0, 0, 255) }");
    let (host, assigned, unassigned) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        let assigned = el(&mut m, "p", &[]);
        let unassigned = el(&mut m, "p", &[("slot", "none")]);
        m.append_children(host, &[assigned, unassigned]);
        m.append_children(body, &[host]);
        (host, assigned, unassigned)
    };
    // Styled as light content first, then the host gets a shadow tree.
    doc.resolve(0.0);
    {
        let mut m = doc.mutate();
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let wrapper = el(&mut m, "div", &[]);
        let slot = el(&mut m, "slot", &[]);
        m.append_children(wrapper, &[slot]);
        m.append_children(root, &[wrapper]);
    }
    doc.resolve(0.0);
    assert_eq!(color(&doc, assigned), BLACK);
    // An unassigned node is not in the flat tree: its styles are dropped.
    assert!(doc.nodes[unassigned].primary_styles().is_none());
    doc.mutate().set_attribute(body, attr("class"), "on");
    doc.resolve(0.0);
    assert_eq!(color(&doc, assigned), BLUE);
    doc.mutate().set_attribute(body, attr("class"), "");
    doc.resolve(0.0);
    assert_eq!(color(&doc, assigned), BLACK);
    // Assigning it later styles it.
    doc.mutate().clear_attribute(unassigned, attr("slot"));
    doc.resolve(0.0);
    assert_eq!(color(&doc, unassigned), BLACK);
}

#[test]
fn slotted_text_changes_relayout_their_slot() {
    let (mut doc, body) = document("");
    let (wrapper, text) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        let text = m.create_text_node("x");
        m.append_children(host, &[text]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let wrapper = el(&mut m, "span", &[("style", "display: inline-block")]);
        let slot = el(&mut m, "slot", &[]);
        m.append_children(wrapper, &[slot]);
        m.append_children(root, &[wrapper]);
        (wrapper, text)
    };
    doc.resolve(0.0);
    let narrow = doc.get_client_bounding_rect(wrapper).unwrap().width;
    assert!(narrow > 0.0);
    doc.mutate().set_node_text(text, "xxxxxxxxxxxxxxxx");
    doc.resolve(0.0);
    let wide = doc.get_client_bounding_rect(wrapper).unwrap().width;
    assert!(wide > narrow * 4.0, "{narrow} -> {wide}");
}

#[test]
fn attribute_changes_inside_shadow_trees_restyle() {
    let (mut doc, body) = document("x-a::part(p) { color: rgb(0, 128, 0) }");
    let (inner, other) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "x-a", &[]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let sheet = style(
            &mut m,
            ".on { color: rgb(0, 0, 255) } .on + span { color: rgb(255, 0, 0) }",
        );
        let inner = el(&mut m, "div", &[]);
        let other = el(&mut m, "span", &[]);
        m.append_children(root, &[sheet, inner, other]);
        (inner, other)
    };
    doc.resolve(0.0);
    assert_eq!(color(&doc, inner), BLACK);
    doc.mutate().set_attribute(inner, attr("class"), "on");
    doc.resolve(0.0);
    assert_eq!(color(&doc, inner), BLUE);
    assert_eq!(color(&doc, other), RED);
    doc.mutate().clear_attribute(inner, attr("class"));
    doc.resolve(0.0);
    assert_eq!(color(&doc, inner), BLACK);
    assert_eq!(color(&doc, other), BLACK);
    // `part` set and removed later.
    doc.mutate().set_attribute(other, attr("part"), "p");
    doc.resolve(0.0);
    assert_eq!(color(&doc, other), GREEN);
    doc.mutate().clear_attribute(other, attr("part"));
    doc.resolve(0.0);
    assert_eq!(color(&doc, other), BLACK);
}

#[test]
fn document_adopted_sheets_cascade_after_its_own_sheets() {
    let (mut doc, body) = document("");
    let div = {
        let mut m = doc.mutate();
        let div = el(&mut m, "div", &[]);
        m.append_children(body, &[div]);
        let sheet = m.create_sheet().unwrap();
        m.replace_sheet(sheet, "div { color: rgb(0, 128, 0) }")
            .unwrap();
        m.set_adopted_sheets(SheetScope::Document, &[sheet])
            .unwrap();
        div
    };
    doc.resolve(0.0);
    assert_eq!(color(&doc, div), GREEN);
    // A `<style>` added after adoption still cascades before the adopted sheet.
    {
        let mut m = doc.mutate();
        let later = style(&mut m, "div { color: rgb(0, 0, 255) }");
        m.append_children(body, &[later]);
    }
    doc.resolve(0.0);
    assert_eq!(color(&doc, div), GREEN);
}

#[test]
fn slotted_rules_follow_changes_left_of_slotted() {
    let (mut doc, body) = document("");
    let (host, wrap, p) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "x-a", &[]);
        let p = el(&mut m, "p", &[]);
        m.append_children(host, &[p]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let sheet = style(
            &mut m,
            ":host(.x) ::slotted(p) { color: rgb(0, 0, 255) } \
             .wrap.on ::slotted(p) { color: rgb(0, 128, 0) }",
        );
        let wrap = el(&mut m, "div", &[("class", "wrap")]);
        let slot = el(&mut m, "slot", &[]);
        m.append_children(wrap, &[slot]);
        m.append_children(root, &[sheet, wrap]);
        (host, wrap, p)
    };
    doc.resolve(0.0);
    assert_eq!(color(&doc, p), BLACK);
    doc.mutate().set_attribute(host, attr("class"), "x");
    doc.resolve(0.0);
    assert_eq!(color(&doc, p), BLUE);
    doc.mutate().set_attribute(wrap, attr("class"), "wrap on");
    doc.resolve(0.0);
    assert_eq!(color(&doc, p), GREEN);
    doc.mutate().set_attribute(wrap, attr("class"), "wrap");
    doc.resolve(0.0);
    assert_eq!(color(&doc, p), BLUE);
    doc.mutate().set_attribute(host, attr("class"), "");
    doc.resolve(0.0);
    assert_eq!(color(&doc, p), BLACK);
}

#[test]
fn dropping_slots_or_slotted_nodes_leaves_no_freed_ids() {
    let (mut doc, body) = document("");
    let (host, root, a, b) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        let a = el(&mut m, "button", &[]);
        let b = el(&mut m, "button", &[]);
        m.append_children(host, &[a, b]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let slot = el(&mut m, "slot", &[]);
        m.append_children(root, &[slot]);
        (host, root, a, b)
    };
    doc.resolve(0.0);
    // Drop the slot (as `innerHTML` on the root does), then touch the formerly
    // slotted node before any resolve.
    doc.mutate().remove_and_drop_all_children(root);
    assert_eq!(doc.assigned_slot(a), None);
    doc.mutate().set_attribute(a, attr("class"), "y");
    assert_eq!(doc.node_chain(a), vec![a]);
    doc.resolve(0.0);

    // A dropped slotted node leaves its slot's list at once.
    let slot = {
        let mut m = doc.mutate();
        let slot = el(&mut m, "slot", &[]);
        m.append_children(root, &[slot]);
        slot
    };
    doc.resolve(0.0);
    assert_eq!(doc.assigned_nodes(slot, false), vec![a, b]);
    doc.mutate().remove_and_drop_node(a);
    assert_eq!(doc.assigned_nodes(slot, false), vec![b]);
    doc.set_focus_to(b);
    doc.focus_next_node();
    doc.resolve(0.0);
    let _ = host;
}

#[test]
fn host_context_matches_across_shadow_boundaries() {
    let (mut doc, body) = document("");
    let css = ":host-context(.theme-dark) span { color: rgb(0, 0, 255) }";
    let (outer, inner_host, span) = {
        let mut m = doc.mutate();
        let outer = el(&mut m, "x-outer", &[]);
        m.append_children(body, &[outer]);
        let outer_root = m.attach_shadow(outer, ShadowRootMode::Open).unwrap();
        // The inner host sits in the outer host's shadow tree.
        let wrapper = el(&mut m, "div", &[]);
        let inner_host = el(&mut m, "x-inner", &[]);
        m.append_children(wrapper, &[inner_host]);
        m.append_children(outer_root, &[wrapper]);
        let inner_root = m.attach_shadow(inner_host, ShadowRootMode::Open).unwrap();
        let sheet = style(&mut m, css);
        let span = el(&mut m, "span", &[]);
        m.append_children(inner_root, &[sheet, span]);
        (outer, inner_host, span)
    };
    doc.resolve(0.0);
    assert_eq!(color(&doc, span), BLACK);
    // An ancestor across the outer shadow boundary.
    doc.mutate()
        .set_attribute(outer, attr("class"), "theme-dark");
    doc.resolve(0.0);
    assert_eq!(color(&doc, span), BLUE);
    doc.mutate().set_attribute(outer, attr("class"), "");
    doc.resolve(0.0);
    assert_eq!(color(&doc, span), BLACK);
    // An ancestor in the document, above the outer host.
    doc.mutate()
        .set_attribute(body, attr("class"), "theme-dark");
    doc.resolve(0.0);
    assert_eq!(color(&doc, span), BLUE);
    doc.mutate().clear_attribute(body, attr("class"));
    doc.resolve(0.0);
    assert_eq!(color(&doc, span), BLACK);
    // The host itself.
    doc.mutate()
        .set_attribute(inner_host, attr("class"), "theme-dark");
    doc.resolve(0.0);
    assert_eq!(color(&doc, span), BLUE);
    // The embedder can neither see nor set the hidden state.
    let hidden = doc.nodes[inner_host].host_context_states()[0].to_string();
    assert!(!doc.has_custom_state(inner_host, &hidden));
    doc.mutate().set_custom_state(outer, &hidden, true);
    assert!(doc.nodes[outer].custom_states().is_empty());
}

#[test]
fn adopting_no_sheets_restyles() {
    let (mut doc, body) = document("");
    let (root, div, sheet) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let div = el(&mut m, "div", &[]);
        m.append_children(root, &[div]);
        let sheet = m.create_sheet().unwrap();
        m.replace_sheet(sheet, "div { color: rgb(0, 0, 255) }")
            .unwrap();
        m.set_adopted_sheets(SheetScope::ShadowRoot(root), &[sheet])
            .unwrap();
        (root, div, sheet)
    };
    doc.resolve(0.0);
    assert_eq!(color(&doc, div), BLUE);
    doc.mutate()
        .set_adopted_sheets(SheetScope::ShadowRoot(root), &[])
        .unwrap();
    doc.resolve(0.0);
    assert_eq!(color(&doc, div), BLACK);
    doc.mutate()
        .set_adopted_sheets(SheetScope::ShadowRoot(root), &[sheet])
        .unwrap();
    doc.resolve(0.0);
    assert_eq!(color(&doc, div), BLUE);
}

#[test]
fn nodes_leaving_the_flat_tree_lose_their_boxes() {
    let (mut doc, body) = document("");
    let (host, slot, fallback, light) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        let light = el(&mut m, "p", &[("style", "height: 20px; margin: 0")]);
        m.append_children(host, &[light]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let slot = el(&mut m, "slot", &[("name", "s")]);
        let fallback = el(&mut m, "div", &[("style", "height: 11px")]);
        m.append_children(slot, &[fallback]);
        m.append_children(root, &[slot]);
        (host, slot, fallback, light)
    };
    doc.resolve(0.0);
    assert_eq!(doc.get_client_bounding_rect(fallback).unwrap().height, 11.0);
    // The light child takes the slot: the fallback leaves the flat tree.
    doc.mutate().set_attribute(light, attr("slot"), "s");
    doc.resolve(0.0);
    assert_eq!(doc.get_client_bounding_rect(light).unwrap().height, 20.0);
    let gone = doc.get_client_bounding_rect(fallback);
    assert!(
        gone.is_none_or(|r| r.width == 0.0 && r.height == 0.0),
        "{gone:?}"
    );
    // The light child is unassigned again.
    doc.mutate().set_attribute(light, attr("slot"), "other");
    doc.resolve(0.0);
    let gone = doc.get_client_bounding_rect(light);
    assert!(
        gone.is_none_or(|r| r.width == 0.0 && r.height == 0.0),
        "{gone:?}"
    );
    assert_eq!(doc.get_client_bounding_rect(fallback).unwrap().height, 11.0);
    let _ = (host, slot);
}

#[test]
fn document_id_lookup_never_returns_shadow_nodes() {
    let (mut doc, body) = document("");
    let (root, moved) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        let moved = el(&mut m, "div", &[("id", "unique")]);
        m.append_children(body, &[host, moved]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        (root, moved)
    };
    assert_eq!(doc.get_element_by_id("unique"), Some(moved));
    // Moved from the document into the shadow tree while staying in the document.
    doc.mutate().append_children(root, &[moved]);
    assert_eq!(doc.get_element_by_id("unique"), None);
    assert_eq!(doc.get_element_by_id_in(root, "unique"), Some(moved));
    // And back.
    doc.mutate().append_children(body, &[moved]);
    assert_eq!(doc.get_element_by_id("unique"), Some(moved));
}

#[test]
fn adopting_no_sheets_restyles_shared_roots() {
    let (mut doc, body) = document("");
    let (r1, r2, h1, d1, d2) = {
        let mut m = doc.mutate();
        let h1 = el(&mut m, "x-a", &[]);
        let h2 = el(&mut m, "x-a", &[]);
        m.append_children(body, &[h1, h2]);
        let r1 = m.attach_shadow(h1, ShadowRootMode::Open).unwrap();
        let r2 = m.attach_shadow(h2, ShadowRootMode::Open).unwrap();
        let d1 = el(&mut m, "div", &[]);
        let d2 = el(&mut m, "div", &[]);
        m.append_children(r1, &[d1]);
        m.append_children(r2, &[d2]);
        let sheet = m.create_sheet().unwrap();
        m.replace_sheet(
            sheet,
            ":host { color: rgb(0, 128, 0) } div { color: rgb(0, 0, 255) }",
        )
        .unwrap();
        m.set_adopted_sheets(SheetScope::ShadowRoot(r1), &[sheet])
            .unwrap();
        m.set_adopted_sheets(SheetScope::ShadowRoot(r2), &[sheet])
            .unwrap();
        (r1, r2, h1, d1, d2)
    };
    doc.resolve(0.0);
    assert_eq!(color(&doc, d1), BLUE);
    assert_eq!(color(&doc, h1), GREEN);
    doc.mutate()
        .set_adopted_sheets(SheetScope::ShadowRoot(r1), &[])
        .unwrap();
    doc.resolve(0.0);
    assert_eq!(color(&doc, h1), BLACK);
    assert_eq!(color(&doc, d1), BLACK);
    assert_eq!(color(&doc, d2), BLUE);
    doc.mutate()
        .set_adopted_sheets(SheetScope::ShadowRoot(r2), &[])
        .unwrap();
    doc.resolve(0.0);
    assert_eq!(color(&doc, d2), BLACK);
}

#[test]
fn dropping_a_host_with_slotted_children() {
    let (mut doc, body) = document("");
    let (host, slot) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        let light = el(&mut m, "p", &[]);
        m.append_children(host, &[light]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let wrap = el(&mut m, "div", &[]);
        let slot = el(&mut m, "slot", &[]);
        m.append_children(wrap, &[slot]);
        m.append_children(root, &[wrap]);
        (host, slot)
    };
    doc.resolve(0.0);
    // The light child leaves its slot while the slot's host is already gone.
    doc.mutate().remove_and_drop_node(host);
    assert!(doc.get_node(slot).is_none());
    doc.resolve(0.0);
}

// `svg` wins when both are on.
#[cfg(all(feature = "svg-path", not(feature = "svg")))]
#[test]
fn a_path_only_svg_in_a_shadow_root_gets_its_paths() {
    let (mut doc, body) = document("");
    let svg = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let svg_attr = |name: &str, value: &str| Attribute {
            name: QualName::new(None, ns!(), LocalName::from(name)),
            value: value.to_string(),
        };
        let svg = m.create_element(
            QualName::new(None, ns!(svg), LocalName::from("svg")),
            // Block, so its width doesn't depend on fonts for the inline line box
            // (none are loaded without `system-fonts`).
            vec![
                svg_attr("viewBox", "0 0 24 24"),
                svg_attr("width", "24"),
                svg_attr("style", "display: block"),
            ],
        );
        let path = m.create_element(
            QualName::new(None, ns!(svg), LocalName::from("path")),
            vec![svg_attr("d", "M0 0H24V24H0Z")],
        );
        m.append_children(svg, &[path]);
        m.append_children(root, &[svg]);
        svg
    };
    doc.resolve(0.0);
    let data = doc.nodes[svg].element_data().unwrap().svg_path_data();
    assert_eq!(data.map(|d| d.paths.len()), Some(1));
    assert_eq!(doc.get_client_bounding_rect(svg).unwrap().width, 24.0);
}

// ---- review fixes ----

/// An id'd element moved from the document into a detached host's shadow tree leaves the id
/// map: freeing the host then leaves no stale entry for the lookup to index.
#[test]
fn ids_moved_into_a_detached_shadow_tree_leave_the_map() {
    let (mut doc, body) = document("");
    let (zz, other) = {
        let mut m = doc.mutate();
        let keep = el(&mut m, "div", &[]);
        let zz = el(&mut m, "i", &[("id", "zz")]);
        let other = el(&mut m, "b", &[("id", "other")]);
        m.append_children(body, &[keep, zz, other]);
        m.attach_shadow(keep, ShadowRootMode::Open).unwrap();
        (zz, other)
    };
    assert_eq!(doc.get_element_by_id("zz"), Some(zz));
    // Straight into a detached shadow tree, then freed with its host.
    let host = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        m.append_children(root, &[zz]);
        host
    };
    assert_eq!(doc.get_element_by_id("zz"), None);
    doc.mutate().remove_and_drop_node(host);
    assert!(doc.get_node(zz).is_none());
    assert_eq!(doc.get_element_by_id("zz"), None);
    // Through a detached shadow tree into a detached element.
    let parked = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        m.append_children(root, &[other]);
        let parked = el(&mut m, "div", &[]);
        m.append_children(parked, &[other]);
        m.remove_node(other);
        parked
    };
    assert_eq!(doc.get_element_by_id("other"), None);
    doc.mutate().remove_and_drop_node(other);
    assert_eq!(doc.get_element_by_id("other"), None);
    let _ = parked;
}

/// A slot moved from one root to another before a flush keeps the assignment of its new
/// tree, whichever host is flushed first.
#[test]
fn a_slot_moved_between_roots_keeps_its_new_assignment() {
    for b_first in [false, true] {
        let (mut doc, body) = document("");
        let (a, b, la, lb, ra, rb) = {
            let mut m = doc.mutate();
            let a = el(&mut m, "div", &[]);
            let b = el(&mut m, "div", &[]);
            let la = el(&mut m, "b", &[]);
            let lb = el(&mut m, "b", &[]);
            m.append_children(a, &[la]);
            m.append_children(b, &[lb]);
            m.append_children(body, &[a, b]);
            let ra = m.attach_shadow(a, ShadowRootMode::Open).unwrap();
            let rb = m.attach_shadow(b, ShadowRootMode::Open).unwrap();
            (a, b, la, lb, ra, rb)
        };
        let slot = {
            let mut m = doc.mutate();
            let slot = el(&mut m, "slot", &[]);
            m.append_children(ra, &[slot]);
            slot
        };
        doc.flush_shadow_state();
        assert_eq!(doc.assigned_nodes(slot, false), vec![la]);
        {
            let mut m = doc.mutate();
            if b_first {
                // `b` is dirty before the move dirties `a`.
                m.set_attribute(lb, attr("slot"), "");
            }
            m.append_children(rb, &[slot]);
        }
        doc.flush_shadow_state();
        assert_eq!(
            doc.assigned_nodes(slot, false),
            vec![lb],
            "b_first {b_first}"
        );
        assert_eq!(doc.assigned_slot(lb), Some(slot));
        assert_eq!(doc.assigned_slot(la), None);
        let _ = (a, b);
    }
}

/// Freed slots leave the change list, which holds each slot once and is bounded.
#[test]
fn slot_changes_forget_freed_slots_and_are_bounded() {
    let (mut doc, body) = document("");
    let (host, root) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        let light = el(&mut m, "p", &[]);
        m.append_children(host, &[light]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        (host, root)
    };
    // Each round: a new slot takes the light child, then is dropped.
    for _ in 0..50 {
        {
            let mut m = doc.mutate();
            let slot = el(&mut m, "slot", &[]);
            m.append_children(root, &[slot]);
        }
        doc.flush_shadow_state();
        doc.mutate().remove_and_drop_all_children(root);
        doc.flush_shadow_state();
    }
    let changes = doc.take_slot_changes();
    assert!(
        changes.iter().all(|&s| doc.get_node(s).is_some()),
        "{} changes, freed slots among them",
        changes.len()
    );
    // Many live slots that change: bounded.
    let slots: Vec<NodeId> = {
        let mut m = doc.mutate();
        let mut slots = Vec::new();
        for i in 0..(super::MAX_SLOT_CHANGES + 10) {
            let name = format!("s{i}");
            let slot = el(&mut m, "slot", &[("name", &name)]);
            let light = el(&mut m, "p", &[("slot", &name)]);
            m.append_children(root, &[slot]);
            m.append_children(host, &[light]);
            slots.push(slot);
        }
        slots
    };
    doc.flush_shadow_state();
    let changes = doc.take_slot_changes();
    assert_eq!(changes.len(), super::MAX_SLOT_CHANGES);
    let mut unique = changes.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), changes.len());
    let _ = slots;
}

/// Adopting a list with duplicates records each adopter once, and the list is bounded.
#[test]
fn adopted_lists_are_deduplicated_and_bounded() {
    let (mut doc, body) = document("");
    let (root, div) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let div = el(&mut m, "div", &[]);
        m.append_children(root, &[div]);
        (root, div)
    };
    let (red, blue) = {
        let mut m = doc.mutate();
        let red = m.create_sheet().unwrap();
        m.replace_sheet(red, "div { color: rgb(255, 0, 0) }")
            .unwrap();
        let blue = m.create_sheet().unwrap();
        m.replace_sheet(blue, "div { color: rgb(0, 0, 255) }")
            .unwrap();
        (red, blue)
    };
    let list: Vec<_> = (0..500).flat_map(|_| [red, blue]).collect();
    doc.mutate()
        .set_adopted_sheets(SheetScope::ShadowRoot(root), &list)
        .unwrap();
    assert_eq!(doc.adopting_root_count(red), 1);
    assert_eq!(doc.adopting_root_count(blue), 1);
    doc.resolve(0.0);
    assert_eq!(color(&doc, div), BLUE);
    // The last occurrence decides the order.
    doc.mutate()
        .set_adopted_sheets(SheetScope::ShadowRoot(root), &[blue, red, blue, red])
        .unwrap();
    doc.resolve(0.0);
    assert_eq!(color(&doc, div), RED);
    let long = vec![red; super::styles::MAX_ADOPTED_SHEETS + 1];
    assert_eq!(
        doc.mutate()
            .set_adopted_sheets(SheetScope::ShadowRoot(root), &long),
        Err(ShadowError::TooManySheets)
    );
}

/// Distinct adopted lists each build cascade data: counted per distinct list, shared lists
/// once, and a new list past the limit is refused (its root gets none of its sheets).
#[test]
fn cascade_data_is_counted_per_distinct_list_and_bounded() {
    let (mut doc, body) = document("");
    let big = {
        let mut m = doc.mutate();
        let big = m.create_sheet().unwrap();
        m.replace_sheet(
            big,
            "p, q { color: rgb(0, 0, 255) } a { color: red } @media all { b { top: 0 } }",
        )
        .unwrap();
        big
    };
    let mut roots = Vec::new();
    let mut divs = Vec::new();
    {
        let mut m = doc.mutate();
        for _ in 0..4 {
            let host = el(&mut m, "div", &[]);
            m.append_children(body, &[host]);
            let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
            let p = el(&mut m, "p", &[]);
            m.append_children(root, &[p]);
            roots.push(root);
            divs.push(p);
        }
    }
    // Shared: one entry of 4 selectors (p, q, a, b).
    assert_eq!(doc.shadow_cascade_cost_of_adoption(roots[0], &[big]), 4);
    for &r in &roots {
        doc.mutate()
            .set_adopted_sheets(SheetScope::ShadowRoot(r), &[big])
            .unwrap();
    }
    doc.flush_shadow_state();
    let stats = doc.shadow_cascade_stats();
    assert_eq!((stats.entries, stats.selectors), (1, 4));
    assert_eq!(
        doc.shadow_cascade_cost_of_adoption(roots[1], &[big, big]),
        0
    );
    // Distinct: [big, e_i] per root.
    let mut uniques = Vec::new();
    for &r in &roots[..3] {
        let mut m = doc.mutate();
        let e = m.create_sheet().unwrap();
        m.replace_sheet(e, "i { top: 0 }").unwrap();
        uniques.push(e);
        m.set_adopted_sheets(SheetScope::ShadowRoot(r), &[big, e])
            .unwrap();
    }
    doc.flush_shadow_state();
    let stats = doc.shadow_cascade_stats();
    assert_eq!((stats.entries, stats.selectors), (4, 4 + 3 * 5));
    assert_eq!(doc.shadow_cascade_uses_of_sheet(big), (4, 4));
    // Past the limit, a new list is refused (the root's old list, given back first, leaves
    // room for 4 selectors, not the new list's 5).
    doc.set_shadow_cascade_limit(Some(stats.selectors));
    let e = {
        let mut m = doc.mutate();
        let e = m.create_sheet().unwrap();
        m.replace_sheet(e, "i { top: 0 }").unwrap();
        m.set_adopted_sheets(SheetScope::ShadowRoot(roots[3]), &[big, e])
            .unwrap();
        e
    };
    doc.resolve(0.0);
    let stats = doc.shadow_cascade_stats();
    assert_eq!((stats.entries, stats.refused), (3, 1));
    assert_eq!(color(&doc, divs[3]), BLACK);
    assert_eq!(color(&doc, divs[0]), BLUE);
    // Freed roots give their entries back.
    doc.set_shadow_cascade_limit(None);
    for &r in &roots {
        let host = doc.shadow_host_of(r).unwrap();
        doc.mutate().remove_and_drop_node(host);
    }
    doc.flush_shadow_state();
    assert_eq!(doc.shadow_cascade_stats().entries, 0);
    assert_eq!(doc.shadow_cascade_stats().selectors, 0);
    let _ = (uniques, e);
}

/// `:host-context()` arguments are registered per document and charged there.
#[test]
fn host_context_arguments_belong_to_their_document() {
    let (mut a, body) = document("");
    {
        let mut m = a.mutate();
        let host = el(&mut m, "div", &[]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let s = style(&mut m, ":host-context(.only-in-a) p { color: red }");
        m.append_children(root, &[s]);
    }
    a.resolve(0.0);
    let (b, _) = document(":host-context(.x) p { color: red }");
    assert!(a.host_context_bytes() > 0);
    let args = |d: &BaseDocument| -> Vec<String> {
        d.shadow
            .host_context
            .entries_from(0)
            .into_iter()
            .map(|(_, x)| x.to_string())
            .collect()
    };
    assert_eq!(args(&a), [".only-in-a"]);
    assert_eq!(args(&b), [".x"]);
}

/// Replacing a sheet rebuilds the lists holding it with as many selectors: at the limit, the
/// old lists are given back before the new ones are counted, so nothing is refused.
#[test]
fn replacing_a_sheet_at_the_cascade_limit_keeps_its_roots_styled() {
    let (mut doc, body) = document("");
    let css = "p { color: rgb(0, 0, 255) }";
    let (big, mut ps) = {
        let mut m = doc.mutate();
        let big = m.create_sheet().unwrap();
        m.replace_sheet(big, css).unwrap();
        (big, Vec::new())
    };
    for unique in [false, false, true] {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        m.append_children(body, &[host]);
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let p = el(&mut m, "p", &[]);
        m.append_children(root, &[p]);
        let mut list = vec![big];
        if unique {
            let e = m.create_sheet().unwrap();
            m.replace_sheet(e, "i { top: 0 }").unwrap();
            list.push(e);
        }
        m.set_adopted_sheets(SheetScope::ShadowRoot(root), &list)
            .unwrap();
        ps.push(p);
    }
    doc.resolve(0.0);
    let stats = doc.shadow_cascade_stats();
    assert_eq!((stats.entries, stats.selectors), (2, 3));
    doc.set_shadow_cascade_limit(Some(stats.selectors));
    doc.mutate().replace_sheet(big, css).unwrap();
    doc.resolve(0.0);
    assert_eq!(doc.shadow_cascade_stats(), stats);
    for p in ps {
        assert_eq!(color(&doc, p), BLUE);
    }
}

/// The hooks skip their shadow checks while a document has no shadow root (pages without
/// any pay nothing for the feature). The first root must still take effect on content
/// styled before it, including `::part()` on an element that already had its `part`.
#[test]
fn first_shadow_root_after_a_style_pass() {
    let (mut doc, body) = document(
        "x-a::part(label) { color: rgb(0, 0, 255) } x-a { color: rgb(0, 128, 0) } \
         span { color: rgb(255, 0, 0) }",
    );
    let (host, label, light) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "x-a", &[]);
        let light = el(&mut m, "p", &[]);
        m.append_children(host, &[light]);
        let label = el(&mut m, "span", &[("part", "label")]);
        m.append_children(body, &[host, label]);
        (host, label, light)
    };
    doc.resolve(0.0);
    assert!(!doc.has_shadow_roots());
    // `::part()` reaches nothing in the document tree.
    assert_eq!(color(&doc, label), RED);
    assert_eq!(color(&doc, light), GREEN);

    // The styled `span` moves into the first shadow root, with a slot for the `p`.
    let slot = {
        let mut m = doc.mutate();
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let sheet = style(&mut m, "::slotted(p) { color: rgb(0, 0, 0) }");
        let slot = el(&mut m, "slot", &[]);
        m.append_children(root, &[sheet, label, slot]);
        slot
    };
    doc.resolve(0.0);
    assert!(doc.has_shadow_roots());
    assert_eq!(color(&doc, label), BLUE);
    assert_eq!(color(&doc, light), BLACK);
    assert_eq!(doc.assigned_slot(light), Some(slot));
    assert_eq!(doc.composed_parent(light), Some(slot));
}

/// `IN_SHADOW_PAGE`, which lets the hooks skip the tree's root count, is on every node once a
/// root was attached: nodes created before it and after it.
#[test]
fn the_first_root_flags_every_node() {
    use crate::node::NodeFlags;
    let (mut doc, body) = document("");
    let (host, before) = {
        let mut m = doc.mutate();
        let host = el(&mut m, "div", &[]);
        let before = el(&mut m, "p", &[]);
        m.append_children(body, &[host, before]);
        (host, before)
    };
    let flagged = |doc: &BaseDocument, id| doc.nodes[id].flags.contains(NodeFlags::IN_SHADOW_PAGE);
    assert!(!flagged(&doc, before) && !flagged(&doc, body));
    let (root, after) = {
        let mut m = doc.mutate();
        let root = m.attach_shadow(host, ShadowRootMode::Open).unwrap();
        let after = el(&mut m, "span", &[]);
        m.append_children(root, &[after]);
        (root, after)
    };
    for id in [body, host, before, root, after] {
        assert!(flagged(&doc, id), "{id:?}");
    }
    assert_eq!(doc.nodes[after].flat_parent_id(), Some(host));
}
