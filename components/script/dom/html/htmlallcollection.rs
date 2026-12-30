/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashSet;

use dom_struct::dom_struct;
use html5ever::{local_name, ns};
use js::context::{JSContext, NoGC};
use script_bindings::reflector::{Reflector, reflect_dom_object_with_cx};
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::HTMLAllCollectionBinding::HTMLAllCollectionMethods;
use crate::dom::bindings::codegen::Bindings::HTMLCollectionBinding::HTMLCollectionMethods;
use crate::dom::bindings::codegen::UnionTypes::HTMLCollectionOrElement;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::element::Element;
use crate::dom::html::htmlcollection::{CollectionFilter, HTMLCollection};
use crate::dom::node::Node;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct HTMLAllCollection {
    reflector_: Reflector,
    elements: Dom<HTMLCollection>,
}

impl HTMLAllCollection {
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        elements: &HTMLCollection,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_cx(
            Box::new(Self {
                reflector_: Reflector::new(),
                elements: Dom::from_ref(elements),
            }),
            window,
            cx,
        )
    }
}

/// <https://html.spec.whatwg.org/multipage/#all-named-elements>
fn all_name(element: &Element) -> Option<Atom> {
    let name = element.get_name()?;
    if element.namespace() != &ns!(html) {
        return None;
    }
    match *element.local_name() {
        local_name!("a")
        | local_name!("button")
        | local_name!("embed")
        | local_name!("form")
        | local_name!("frame")
        | local_name!("frameset")
        | local_name!("iframe")
        | local_name!("img")
        | local_name!("input")
        | local_name!("map")
        | local_name!("meta")
        | local_name!("object")
        | local_name!("select")
        | local_name!("textarea") => Some(name),
        _ => None,
    }
}

#[derive(JSTraceable)]
struct NamedFilter {
    #[no_trace]
    name: Atom,
}

impl CollectionFilter for NamedFilter {
    fn filter(&self, element: &Element, _: &Node) -> bool {
        element.get_id().as_ref() == Some(&self.name)
            || all_name(element).as_ref() == Some(&self.name)
    }
}

impl HTMLAllCollectionMethods<crate::DomTypeHolder> for HTMLAllCollection {
    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-length>
    fn Length(&self, cx: &JSContext) -> u32 {
        self.elements.Length(cx)
    }

    /// <https://html.spec.whatwg.org/multipage/#the-htmlallcollection-interface>
    fn IndexedGetter(&self, cx: &JSContext, index: u32) -> Option<DomRoot<Element>> {
        self.elements.Item(cx, index)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-item>
    fn Item(
        &self,
        cx: &mut JSContext,
        name_or_index: Option<DOMString>,
    ) -> Option<HTMLCollectionOrElement> {
        let key = name_or_index?;
        // Only canonical decimal keys in [0, 2^32 - 2] are array indices.
        if (key.len() == 1 || !key.starts_with('0'))
            && !key.starts_with('+')
            && let Ok(index) = key.parse::<u32>()
            && index != u32::MAX
        {
            return self
                .IndexedGetter(cx, index)
                .map(HTMLCollectionOrElement::Element);
        }
        self.NamedItem(cx, key)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-nameditem>
    fn NamedItem(&self, cx: &mut JSContext, name: DOMString) -> Option<HTMLCollectionOrElement> {
        if name.is_empty() {
            return None;
        }
        let filter = NamedFilter {
            name: Atom::from(name),
        };
        let root = self.elements.root_node();
        {
            let mut matches = self
                .elements
                .elements_iter(cx.no_gc())
                .filter(|element| filter.filter(element, &root));
            let first = matches.next()?;
            if matches.next().is_none() {
                return Some(HTMLCollectionOrElement::Element(first.as_rooted()));
            }
        }
        Some(HTMLCollectionOrElement::HTMLCollection(
            HTMLCollection::new(cx, self.global().as_window(), &root, Box::new(filter)),
        ))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-nameditem>
    fn NamedGetter(&self, cx: &mut JSContext, name: DOMString) -> Option<HTMLCollectionOrElement> {
        self.NamedItem(cx, name)
    }

    /// <https://html.spec.whatwg.org/multipage/#the-htmlallcollection-interface>
    fn SupportedPropertyNames(&self, no_gc: &NoGC) -> Vec<DOMString> {
        let mut seen = HashSet::new();
        let mut names = Vec::new();
        for element in self.elements.elements_iter(no_gc) {
            for name in [element.get_id(), all_name(&element)].into_iter().flatten() {
                if !name.is_empty() && seen.insert(name.clone()) {
                    names.push(DOMString::from(&*name));
                }
            }
        }
        names
    }
}
