/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, QualName, local_name, ns};
use js::context::{JSContext, NoGC};
use js::rust::HandleObject;
use script_bindings::dom::UnrootedDom;
use style::attr::{AttrValue, LengthOrPercentageOrAuto, parse_unsigned_integer};
use style::color::AbsoluteColor;
use style::invalidation::element::restyle_hints::RestyleHint;
use style::str::HTML_SPACE_CHARACTERS;

use crate::dom::bindings::codegen::Bindings::HTMLTableElementBinding::HTMLTableElementMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{DomRoot, LayoutDom, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, CustomElementCreationMode, Element, ElementCreator};
use crate::dom::html::htmlcollection::{CollectionSource, HTMLCollection};
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::html::htmltablecaptionelement::HTMLTableCaptionElement;
use crate::dom::html::htmltablecellelement::HTMLTableCellElement;
use crate::dom::html::htmltablecolelement::HTMLTableColElement;
use crate::dom::html::htmltablerowelement::HTMLTableRowElement;
use crate::dom::html::htmltablesectionelement::HTMLTableSectionElement;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{Node, NodeTraits};

// Keep the original spelling for getAttribute, even when the integer is
// too large for u32. Only the layout and IDL values are clamped.
pub(crate) fn parse_span(value: DOMString, min: u32, max: u32) -> AttrValue {
    let raw = String::from(value);
    let input = raw.trim_start_matches(HTML_SPACE_CHARACTERS);
    let digits = input.strip_prefix(['+', '-']).unwrap_or(input);
    let mut span = 1;
    if digits.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        span = 0;
        for digit in digits.bytes().take_while(u8::is_ascii_digit) {
            span = span * 10 + u32::from(digit - b'0');
            if span >= max {
                break;
            }
        }
        if input.starts_with('-') && span != 0 {
            span = 1;
        }
    }
    AttrValue::UInt(raw.into(), span.clamp(min, max))
}

#[dom_struct]
pub(crate) struct HTMLTableElement {
    htmlelement: HTMLElement,
    border: Cell<Option<u32>>,
    cellpadding: Cell<Option<u32>>,
    cellspacing: Cell<Option<u32>>,
    tbodies: MutNullableDom<HTMLCollection>,
    rows: MutNullableDom<HTMLCollection>,
}

#[derive(JSTraceable, MallocSizeOf)]
struct TableRows;

impl CollectionSource for TableRows {
    fn iter<'a>(
        &'a self,
        no_gc: &'a NoGC,
        root: &'a Node,
    ) -> Box<dyn Iterator<Item = UnrootedDom<'a, Element>> + 'a> {
        Box::new(Self::rows(no_gc, root))
    }

    fn adjacent(&self, current: &Node, forward: bool) -> Option<DomRoot<Element>> {
        // Sibling rows stay adjacent in table order. Never skip a section:
        // its rows may intervene between two direct children of the table.
        let sibling = if forward {
            current.next_element_sibling()
        } else {
            current.previous_element_sibling()
        };
        sibling.filter(|element| element.is::<HTMLTableRowElement>())
    }
}

impl TableRows {
    fn rows<'a>(
        no_gc: &'a NoGC,
        root: &'a Node,
    ) -> impl Iterator<Item = UnrootedDom<'a, Element>> + 'a {
        // Direct rows are interleaved with body sections, between all heads and feet.
        let groups = [
            local_name!("thead"),
            local_name!("tbody"),
            local_name!("tfoot"),
        ];
        groups.into_iter().flat_map(move |group| {
            root.child_elements_unrooted(no_gc).flat_map(move |child| {
                let section = child.is::<HTMLTableSectionElement>() && child.local_name() == &group;
                let rows = section.then(|| child.upcast::<Node>().child_elements_unrooted(no_gc));
                let direct = group == local_name!("tbody") && child.is::<HTMLTableRowElement>();
                direct.then_some(child).into_iter().chain(
                    rows.into_iter()
                        .flatten()
                        .filter(|row| row.is::<HTMLTableRowElement>()),
                )
            })
        })
    }
}

impl HTMLTableElement {
    // Reverse TableRows order, skipping empty sections and non-row children.
    fn last_row(&self) -> Option<DomRoot<Node>> {
        for group in [
            local_name!("tfoot"),
            local_name!("tbody"),
            local_name!("thead"),
        ] {
            for child in self.upcast::<Node>().rev_children() {
                if group == local_name!("tbody") && child.is::<HTMLTableRowElement>() {
                    return Some(child);
                }
                if child.is::<HTMLTableSectionElement>()
                    && child.downcast::<Element>().unwrap().local_name() == &group
                    && let Some(row) = child.rev_children().find(|n| n.is::<HTMLTableRowElement>())
                {
                    return Some(row);
                }
            }
        }
        None
    }

    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> HTMLTableElement {
        HTMLTableElement {
            htmlelement: HTMLElement::new_inherited(local_name, prefix, document),
            border: Cell::new(None),
            cellpadding: Cell::new(None),
            cellspacing: Cell::new(None),
            tbodies: Default::default(),
            rows: Default::default(),
        }
    }

    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<HTMLTableElement> {
        let n = Node::reflect_node_with_proto(
            cx,
            Box::new(HTMLTableElement::new_inherited(
                local_name, prefix, document,
            )),
            document,
            proto,
        );

        n.upcast::<Node>().set_weird_parser_insertion_mode();
        n
    }

    // https://html.spec.whatwg.org/multipage/#dom-table-thead
    /// <https://html.spec.whatwg.org/multipage/#dom-table-tfoot>
    fn get_first_section_of_type(
        &self,
        atom: &LocalName,
    ) -> Option<DomRoot<HTMLTableSectionElement>> {
        self.upcast::<Node>()
            .child_elements()
            .find(|n| n.is::<HTMLTableSectionElement>() && n.local_name() == atom)
            .and_then(|n| n.downcast().map(DomRoot::from_ref))
    }

    // https://html.spec.whatwg.org/multipage/#dom-table-thead
    /// <https://html.spec.whatwg.org/multipage/#dom-table-tfoot>
    fn set_first_section_of_type<P>(
        &self,
        cx: &mut JSContext,
        atom: &LocalName,
        section: Option<&HTMLTableSectionElement>,
        reference_predicate: P,
    ) -> ErrorResult
    where
        P: FnMut(&DomRoot<Element>) -> bool,
    {
        if let Some(e) = section &&
            e.upcast::<Element>().local_name() != atom
        {
            return Err(Error::HierarchyRequest(None));
        }

        self.delete_first_section_of_type(cx, atom);

        let node = self.upcast::<Node>();

        if let Some(section) = section {
            let reference_element = node.child_elements().find(reference_predicate);
            let reference_node = reference_element.as_ref().map(|e| e.upcast());

            node.InsertBefore(cx, section.upcast(), reference_node)?;
        }

        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-createthead>
    /// <https://html.spec.whatwg.org/multipage/#dom-table-createtfoot>
    fn create_section_of_type(
        &self,
        cx: &mut JSContext,
        atom: &LocalName,
    ) -> DomRoot<HTMLTableSectionElement> {
        if let Some(section) = self.get_first_section_of_type(atom) {
            return section;
        }

        let section = self.new_section(cx, atom.clone());
        match *atom {
            local_name!("thead") => self.SetTHead(cx, Some(&section)),
            local_name!("tfoot") => self.SetTFoot(cx, Some(&section)),
            _ => unreachable!("unexpected section type"),
        }
        .expect("unexpected section type");

        section
    }

    fn new_section(&self, cx: &mut JSContext, name: LocalName) -> DomRoot<HTMLTableSectionElement> {
        let section = Element::create(
            cx,
            QualName::new(None, ns!(html), name),
            None,
            &self.owner_document(),
            ElementCreator::ScriptCreated,
            CustomElementCreationMode::Asynchronous,
            None,
        );
        DomRoot::downcast::<HTMLTableSectionElement>(section).unwrap()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-deletethead>
    /// <https://html.spec.whatwg.org/multipage/#dom-table-deletetfoot>
    fn delete_first_section_of_type(&self, cx: &mut JSContext, atom: &LocalName) {
        if let Some(thead) = self.get_first_section_of_type(atom) {
            thead.upcast::<Node>().remove_self(cx);
        }
    }
}

impl HTMLTableElementMethods<crate::DomTypeHolder> for HTMLTableElement {
    /// <https://html.spec.whatwg.org/multipage/#dom-table-rows>
    fn Rows(&self, cx: &mut JSContext) -> DomRoot<HTMLCollection> {
        self.rows.or_init(|| {
            HTMLCollection::new_with_source(
                cx,
                &self.owner_window(),
                self.upcast(),
                Box::new(TableRows),
            )
        })
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-caption>
    fn GetCaption(&self) -> Option<DomRoot<HTMLTableCaptionElement>> {
        self.upcast::<Node>().children().find_map(DomRoot::downcast)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-caption>
    fn SetCaption(
        &self,
        cx: &mut JSContext,
        new_caption: Option<&HTMLTableCaptionElement>,
    ) -> Fallible<()> {
        if let Some(ref caption) = self.GetCaption() {
            caption.upcast::<Node>().remove_self(cx);
        }

        if let Some(caption) = new_caption {
            let node = self.upcast::<Node>();
            node.InsertBefore(cx, caption.upcast(), node.GetFirstChild().as_deref())?;
        }

        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-createcaption>
    fn CreateCaption(&self, cx: &mut JSContext) -> DomRoot<HTMLTableCaptionElement> {
        match self.GetCaption() {
            Some(caption) => caption,
            None => {
                let caption = Element::create(
                    cx,
                    QualName::new(None, ns!(html), local_name!("caption")),
                    None,
                    &self.owner_document(),
                    ElementCreator::ScriptCreated,
                    CustomElementCreationMode::Asynchronous,
                    None,
                );
                let caption = DomRoot::downcast::<HTMLTableCaptionElement>(caption).unwrap();

                self.SetCaption(cx, Some(&caption))
                    .expect("Generated caption is invalid");
                caption
            },
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-deletecaption>
    fn DeleteCaption(&self, cx: &mut JSContext) {
        if let Some(caption) = self.GetCaption() {
            caption.upcast::<Node>().remove_self(cx);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-thead>
    fn GetTHead(&self) -> Option<DomRoot<HTMLTableSectionElement>> {
        self.get_first_section_of_type(&local_name!("thead"))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-thead>
    fn SetTHead(&self, cx: &mut JSContext, thead: Option<&HTMLTableSectionElement>) -> ErrorResult {
        self.set_first_section_of_type(cx, &local_name!("thead"), thead, |n| {
            !n.is::<HTMLTableCaptionElement>() && !n.is::<HTMLTableColElement>()
        })
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-createthead>
    fn CreateTHead(&self, cx: &mut JSContext) -> DomRoot<HTMLTableSectionElement> {
        self.create_section_of_type(cx, &local_name!("thead"))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-deletethead>
    fn DeleteTHead(&self, cx: &mut JSContext) {
        self.delete_first_section_of_type(cx, &local_name!("thead"))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-tfoot>
    fn GetTFoot(&self) -> Option<DomRoot<HTMLTableSectionElement>> {
        self.get_first_section_of_type(&local_name!("tfoot"))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-tfoot>
    fn SetTFoot(&self, cx: &mut JSContext, tfoot: Option<&HTMLTableSectionElement>) -> ErrorResult {
        self.set_first_section_of_type(cx, &local_name!("tfoot"), tfoot, |n| {
            if n.is::<HTMLTableCaptionElement>() || n.is::<HTMLTableColElement>() {
                return false;
            }

            if n.is::<HTMLTableSectionElement>() {
                let name = n.local_name();
                if name == &local_name!("thead") || name == &local_name!("tbody") {
                    return false;
                }
            }

            true
        })
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-createtfoot>
    fn CreateTFoot(&self, cx: &mut JSContext) -> DomRoot<HTMLTableSectionElement> {
        self.create_section_of_type(cx, &local_name!("tfoot"))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-deletetfoot>
    fn DeleteTFoot(&self, cx: &mut JSContext) {
        self.delete_first_section_of_type(cx, &local_name!("tfoot"))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-tbodies>
    fn TBodies(&self, cx: &mut JSContext) -> DomRoot<HTMLCollection> {
        self.tbodies.or_init(|| {
            HTMLCollection::new_with_filter_fn(
                cx,
                &self.owner_window(),
                self.upcast(),
                |element, root| {
                    element.is::<HTMLTableSectionElement>() &&
                        element.local_name() == &local_name!("tbody") &&
                        element.upcast::<Node>().GetParentNode().as_deref() == Some(root)
                },
            )
        })
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-createtbody>
    fn CreateTBody(&self, cx: &mut JSContext) -> DomRoot<HTMLTableSectionElement> {
        let tbody = self.new_section(cx, local_name!("tbody"));
        let node = self.upcast::<Node>();
        let last_tbody = node
            .rev_children()
            .filter_map(DomRoot::downcast::<Element>)
            .find(|n| n.is::<HTMLTableSectionElement>() && n.local_name() == &local_name!("tbody"));
        let reference_element = last_tbody.and_then(|t| t.upcast::<Node>().GetNextSibling());

        node.InsertBefore(cx, tbody.upcast(), reference_element.as_deref())
            .expect("Insertion failed");
        tbody
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-insertrow>
    fn InsertRow(&self, cx: &mut JSContext, index: i32) -> Fallible<DomRoot<HTMLTableRowElement>> {
        let node = self.upcast::<Node>();
        let (anchor, append) = match index {
            ..=-2 => return Err(Error::IndexSize(None)),
            -1 => (self.last_row(), true),
            _ => {
                // The previous row supplies the append parent at exactly length.
                let mut rows = TableRows::rows(cx.no_gc(), node).map(UnrootedDom::upcast::<Node>);
                let previous = if index == 0 {
                    None
                } else {
                    Some(rows.nth(index as usize - 1).ok_or(Error::IndexSize(None))?)
                };
                match rows.next() {
                    Some(row) => (Some(row.as_rooted()), false),
                    None => (previous.map(|row| row.as_rooted()), true),
                }
            },
        };

        let new_row = Element::create(
            cx,
            QualName::new(None, ns!(html), local_name!("tr")),
            None,
            &self.owner_document(),
            ElementCreator::ScriptCreated,
            CustomElementCreationMode::Asynchronous,
            None,
        );
        let new_row = DomRoot::downcast::<HTMLTableRowElement>(new_row).unwrap();

        if let Some(row) = anchor {
            let parent = row.GetParentNode().unwrap();
            parent.InsertBefore(cx, new_row.upcast(), (!append).then_some(&*row))?;
        } else {
            // append new row to last or new tbody in table
            if let Some(last_tbody) = node
                .rev_children()
                .filter_map(DomRoot::downcast::<Element>)
                .find(|n| {
                    n.is::<HTMLTableSectionElement>() && n.local_name() == &local_name!("tbody")
                })
            {
                last_tbody
                    .upcast::<Node>()
                    .AppendChild(cx, new_row.upcast::<Node>())
                    .expect("InsertRow failed to append first row.");
            } else {
                let tbody = self.new_section(cx, local_name!("tbody"));
                tbody
                    .upcast::<Node>()
                    .AppendChild(cx, new_row.upcast::<Node>())
                    .expect("InsertRow failed to append first row.");
                node.AppendChild(cx, tbody.upcast())
                    .expect("InsertRow failed to append new tbody.");
            }
        }

        Ok(new_row)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-table-deleterow>
    fn DeleteRow(&self, cx: &mut JSContext, index: i32) -> Fallible<()> {
        match index {
            ..=-2 => return Err(Error::IndexSize(None)),
            -1 => {
                if let Some(row) = self.last_row() {
                    row.remove_self(cx);
                }
            },
            _ => {
                let row = TableRows::rows(cx.no_gc(), self.upcast())
                    .nth(index as usize)
                    .ok_or(Error::IndexSize(None))?
                    .as_rooted();
                row.upcast::<Node>().remove_self(cx);
            },
        }
        Ok(())
    }

    // https://html.spec.whatwg.org/multipage/#dom-table-bgcolor
    make_getter!(BgColor, "bgcolor");

    // https://html.spec.whatwg.org/multipage/#dom-table-bgcolor
    make_legacy_color_setter!(SetBgColor, "bgcolor");

    // <https://html.spec.whatwg.org/multipage/#dom-table-width>
    make_getter!(Width, "width");

    // <https://html.spec.whatwg.org/multipage/#dom-table-width>
    make_nonzero_dimension_setter!(SetWidth, "width");

    // <https://html.spec.whatwg.org/multipage/#dom-table-align>
    make_setter!(cx, SetAlign, "align");
    make_getter!(Align, "align");

    // https://html.spec.whatwg.org/multipage/#dom-table-border
    make_getter!(Border, "border");

    // https://html.spec.whatwg.org/multipage/#dom-table-border
    fn SetBorder(&self, cx: &mut JSContext, value: DOMString) {
        self.upcast::<Element>().set_attribute(
            cx,
            &local_name!("border"),
            AttrValue::from_u32(value.into(), 1),
        );
    }

    // https://html.spec.whatwg.org/multipage/#dom-table-frame
    make_getter!(Frame, "frame");
    make_setter!(SetFrame, "frame");

    // https://html.spec.whatwg.org/multipage/#dom-table-rules
    make_getter!(Rules, "rules");
    make_setter!(SetRules, "rules");

    // https://html.spec.whatwg.org/multipage/#dom-table-summary
    make_getter!(Summary, "summary");
    make_setter!(SetSummary, "summary");

    // <https://html.spec.whatwg.org/multipage/#dom-table-cellpadding>
    make_setter!(cx, SetCellPadding, "cellpadding");
    make_getter!(CellPadding, "cellpadding");

    // <https://html.spec.whatwg.org/multipage/#dom-table-cellspacing>
    make_setter!(cx, SetCellSpacing, "cellspacing");
    make_getter!(CellSpacing, "cellspacing");
}

impl LayoutDom<'_, HTMLTableElement> {
    pub(crate) fn get_background_color(self) -> Option<AbsoluteColor> {
        self.upcast::<Element>()
            .get_attr_for_layout(&ns!(), &local_name!("bgcolor"))
            .and_then(AttrValue::as_color)
            .cloned()
    }

    pub(crate) fn get_border(self) -> Option<u32> {
        (self.unsafe_get()).border.get()
    }

    pub(crate) fn get_cellpadding(self) -> Option<u32> {
        (self.unsafe_get()).cellpadding.get()
    }

    pub(crate) fn get_cellspacing(self) -> Option<u32> {
        (self.unsafe_get()).cellspacing.get()
    }

    pub(crate) fn get_width(self) -> LengthOrPercentageOrAuto {
        self.upcast::<Element>()
            .get_attr_for_layout(&ns!(), &local_name!("width"))
            .map(AttrValue::as_dimension)
            .cloned()
            .unwrap_or(LengthOrPercentageOrAuto::Auto)
    }

    pub(crate) fn get_height(self) -> LengthOrPercentageOrAuto {
        self.upcast::<Element>()
            .get_attr_for_layout(&ns!(), &local_name!("height"))
            .map(AttrValue::as_dimension)
            .cloned()
            .unwrap_or(LengthOrPercentageOrAuto::Auto)
    }
}

impl VirtualMethods for HTMLTableElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<HTMLElement>() as &dyn VirtualMethods)
    }

    fn attribute_mutated(
        &self,
        cx: &mut js::context::JSContext,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        self.super_type()
            .unwrap()
            .attribute_mutated(cx, attr, mutation);
        match *attr.local_name() {
            local_name!("border") => {
                // According to HTML5 § 14.3.9, invalid values map to 1px.
                let border = mutation
                    .new_value(attr)
                    .map(|value| parse_unsigned_integer(value.chars()).unwrap_or(1));
                let was_nonzero = self.border.replace(border).unwrap_or(0) != 0;
                let is_nonzero = border.unwrap_or(0) != 0;
                // Stylo does not snapshot :-servo-nonzero-border. Rematch only the
                // cells owned by this table when that pseudo-class changes.
                if was_nonzero != is_nonzero && self.upcast::<Element>().is_styled() {
                    let document = self.owner_document();
                    let no_gc = cx.no_gc();
                    for row in TableRows::rows(no_gc, self.upcast()) {
                        for cell in row.upcast::<Node>().child_elements_unrooted(no_gc) {
                            if cell.is::<HTMLTableCellElement>() && cell.is_styled() {
                                document
                                    .ensure_pending_restyle(&cell)
                                    .hint
                                    .insert(RestyleHint::RESTYLE_SELF);
                            }
                        }
                    }
                }
            },
            local_name!("cellpadding") => {
                self.cellpadding.set(
                    mutation
                        .new_value(attr)
                        .and_then(|value| parse_unsigned_integer(value.chars()).ok()),
                );
            },
            local_name!("cellspacing") => {
                self.cellspacing.set(
                    mutation
                        .new_value(attr)
                        .and_then(|value| parse_unsigned_integer(value.chars()).ok()),
                );
            },
            _ => {},
        }
    }

    fn attribute_affects_presentational_hints(&self, attr: AttrRef<'_>) -> bool {
        match attr.local_name() {
            &local_name!("bgcolor") |
            &local_name!("border") |
            &local_name!("cellspacing") |
            &local_name!("height") |
            &local_name!("width") => true,
            _ => self
                .super_type()
                .unwrap()
                .attribute_affects_presentational_hints(attr),
        }
    }

    fn parse_plain_attribute(&self, local_name: &LocalName, value: DOMString) -> AttrValue {
        match *local_name {
            local_name!("border") => AttrValue::from_u32(value.into(), 1),
            local_name!("width") => AttrValue::from_nonzero_dimension(value.into()),
            local_name!("height") => AttrValue::from_dimension(value.into()),
            local_name!("bgcolor") => AttrValue::from_legacy_color(value.into()),
            _ => self
                .super_type()
                .unwrap()
                .parse_plain_attribute(local_name, value),
        }
    }
}
