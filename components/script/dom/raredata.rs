/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::rc::Rc;

use euclid::Rect;
use html5ever::{LocalName, QualName};
use style::selector_parser::PseudoElement;
use style_traits::CSSPixel;

use crate::dom::UniqueId;
use crate::dom::bindings::root::{Dom, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::weakref::DOMTracker;
use crate::dom::customelementregistry::{
    CustomElementDefinition, CustomElementReaction, CustomElementRegistry, CustomElementState,
};
use crate::dom::domtokenlist::DOMTokenList;
use crate::dom::elementinternals::ElementInternals;
use crate::dom::html::htmlslotelement::SlottableData;
use crate::dom::intersectionobserver::IntersectionObserverRegistration;
use crate::dom::mutationobserver::RegisteredObserver;
use crate::dom::nodeiterator::NodeIterator;
use crate::dom::nodelist::NodeList;
use crate::dom::range::WeakRangeVec;
use crate::dom::shadowroot::ShadowRoot;
use crate::dom::types::{Element, HTMLCollection};
use crate::dom::window::LayoutValue;

// XXX(ferjm) Ideally merge NodeRareData and ElementRareData so they share
//           storage.

#[derive(Default, JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct NodeRareData {
    /// Only Attr nodes containing unpaired UTF-16 units need a second representation.
    pub(crate) attr_units: Option<Box<DOMString>>,
    pub(crate) child_element_count: Cell<Option<u32>>,
    /// The shadow root the node belongs to.
    /// This is None if the node is not in a shadow tree or
    /// if it is a ShadowRoot.
    pub(crate) containing_shadow_root: Option<Dom<ShadowRoot>>,
    /// Registered observers for this node.
    pub(crate) mutation_observers: Vec<RegisteredObserver>,
    /// Lazily-generated Unique Id for this node.
    pub(crate) unique_id: Option<UniqueId>,

    pub(crate) slottable_data: SlottableData,

    /// A vector of weak references to Range instances of which the start
    /// or end containers are this node. No range should ever be found
    /// twice in this vector, even if both the start and end containers
    /// are this node.
    pub(crate) ranges: WeakRangeVec,

    pub(crate) node_iterators: Option<Box<DOMTracker<NodeIterator>>>,
    pub(crate) tag_and_class_version: Cell<u64>,

    /// The live list of children return by .childNodes.
    pub(crate) child_list: MutNullableDom<NodeList>,
    /// The live element collection returned by ParentNode.children.
    pub(crate) children_collection: MutNullableDom<HTMLCollection>,

    /// Whether this node represents a certain implemented pseudo-element.
    /// An implemented pseudo-element is a real element within a UA shadow tree
    /// that will match a certain pseudo-element selector.
    /// An example of this is the element matching the `::placeholder` selector.
    #[no_trace]
    pub(crate) implemented_pseudo_element: Option<PseudoElement>,
}

#[derive(Default, JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct ElementAnimations {
    pub(crate) logical_overlap: Cell<bool>,
    #[no_trace]
    pub(crate) samples: Vec<crate::dom::animations::sample::SampledEffect>,
    /// Relevant effects can outlive playback or have no sampled properties.
    pub(crate) animations: Vec<Dom<crate::dom::types::Animation>>,
    /// Layout-only overlay; keep Stylo's underlying pseudo styles free of script samples.
    #[no_trace]
    #[ignore_malloc_size_of = "Shared computed styles"]
    pub(crate) animated_pseudos: atomic_refcell::AtomicRefCell<style::data::EagerPseudoStyles>,
}

#[derive(PartialEq, JSTraceable, MallocSizeOf)]
pub(crate) enum TagQuery {
    Qualified(DOMString),
    Namespaced(#[no_trace] QualName),
}

#[derive(Default, JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct ElementRareData {
    /// A retained scroll tree may still have an offset for this element.
    pub(crate) was_scrolled: bool,
    pub(crate) animation_data: Option<Box<ElementAnimations>>,
    pub(crate) tag_collections: Vec<(TagQuery, Dom<HTMLCollection>)>,
    /// <https://dom.spec.whatwg.org/#dom-element-shadowroot>
    /// The ShadowRoot this element is host of.
    pub(crate) shadow_root: Option<Dom<ShadowRoot>>,
    /// <https://html.spec.whatwg.org/multipage/#custom-element-reaction-queue>
    pub(crate) custom_element_reaction_queue: Vec<CustomElementReaction>,
    /// <https://dom.spec.whatwg.org/#concept-element-custom-element-definition>
    #[conditional_malloc_size_of]
    pub(crate) custom_element_definition: Option<Rc<CustomElementDefinition>>,
    /// <https://dom.spec.whatwg.org/#concept-element-custom-element-state>
    pub(crate) custom_element_state: CustomElementState,
    /// <https://dom.spec.whatwg.org/#concept-element-is-value>
    #[no_trace]
    pub(crate) is_value: Option<LocalName>,
    /// <https://dom.spec.whatwg.org/#dom-element-customelementregistry>
    /// No override follows the document's global registry. Some(None) means null.
    pub(crate) custom_element_registry: Option<Option<Dom<CustomElementRegistry>>>,
    /// The client rect reported by layout.
    #[no_trace]
    pub(crate) client_rect: Option<LayoutValue<Rect<i32, CSSPixel>>>,
    /// <https://html.spec.whatwg.org/multipage#elementinternals>
    pub(crate) element_internals: Option<Dom<ElementInternals>>,

    /// <https://w3c.github.io/IntersectionObserver/#element-private-slots>
    /// > Element objects have an internal [[RegisteredIntersectionObservers]] slot,
    /// > which is initialized to an empty list. This list holds IntersectionObserverRegistration records, which have:
    pub(crate) registered_intersection_observers: Vec<IntersectionObserverRegistration>,
    pub(crate) cryptographic_nonce: String,

    /// <https://drafts.csswg.org/css-shadow-parts/#element-forwarded-part-name-list>
    pub(crate) forwarded_part_names: Vec<(String, String)>,

    /// <https://drafts.csswg.org/css-shadow-parts/#dom-element-part>
    pub(crate) part: MutNullableDom<DOMTokenList>,

    /// Whether this element had duplicate attributes during tokenization.
    /// Used for CSP nonce validation (step 3 of "is element nonceable").
    pub(crate) had_duplicate_attributes: bool,

    /// <https://html.spec.whatwg.org/multipage/#previously-focused-element>
    pub(crate) previously_focused_element: MutNullableDom<Element>,
}
