/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use html5ever::local_name;
use js::context::JSContext;
use script_bindings::inheritance::Castable;

use crate::dom::bindings::codegen::Bindings::RangeBinding::RangeMethods;
use crate::dom::bindings::root::DomRoot;
use crate::dom::element::Element;
use crate::dom::execcommand::basecommand::CommandName;
use crate::dom::html::htmlanchorelement::HTMLAnchorElement;
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::Node;
use crate::dom::range::Range;
use crate::dom::selection::Selection;

/// <https://w3c.github.io/editing/docs/execCommand/#the-unlink-command>
pub(crate) fn execute_unlink_command(cx: &mut JSContext, selection: &Selection) -> bool {
    // Step 1. Let hyperlinks be a list of every a element that has an href attribute
    // and is contained in the active range or is an ancestor of one of its boundary points.
    let active_range = selection
        .active_range()
        .expect("Must always have an active range");
    let hyperlink = |node: DomRoot<Node>| {
        DomRoot::downcast::<HTMLAnchorElement>(node)
            .filter(|anchor| anchor.upcast::<Element>().has_attribute(&local_name!("href")))
    };
    let start = active_range.start_container();
    let mut hyperlinks: Vec<_> = start
        .inclusive_ancestors(ShadowIncluding::No)
        .filter_map(hyperlink)
        .collect();
    hyperlinks.reverse();
    // The remaining links, including ancestors of the end point, start inside
    // the selection. Collect in tree order before unwrapping changes the tree.
    if !active_range.collapsed() {
        let root = active_range.CommonAncestorContainer();
        let end = active_range.end_container();
        let first = Range::after_boundary(&root, &start, active_range.start_offset());
        let stop = Range::after_boundary(&root, &end, active_range.end_offset());
        if let Some(first) = first {
            let following = first.following_nodes(&root, ShadowIncluding::No);
            hyperlinks.extend(
                std::iter::once(first)
                    .chain(following)
                    .take_while(|node| Some(node) != stop.as_ref())
                    .filter_map(hyperlink),
            );
        }
    }
    // Step 2. Clear the value of each member of hyperlinks.
    for anchor in hyperlinks.iter() {
        anchor
            .upcast::<HTMLElement>()
            .clear_the_value(cx, &CommandName::Unlink);
    }
    // Step 3. Return true.
    true
}
