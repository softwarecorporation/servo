/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::local_name;
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::Reflector;

use super::cssstylesheet::CSSStyleSheet;
use crate::dom::bindings::codegen::Bindings::StyleSheetBinding::StyleSheetMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::element::Element;
use crate::dom::medialist::MediaList;
use crate::dom::node::Node;

#[dom_struct]
pub(crate) struct StyleSheet {
    reflector_: Reflector,
    type_: DOMString,
    href: Option<DOMString>,
    title: DomRefCell<Option<DOMString>>,
}

impl StyleSheet {
    pub(crate) fn new_inherited(
        type_: DOMString,
        href: Option<DOMString>,
        title: Option<DOMString>,
    ) -> StyleSheet {
        StyleSheet {
            reflector_: Reflector::new(),
            type_,
            href,
            title: DomRefCell::new(title),
        }
    }

    pub(crate) fn owner_title(owner: &Element) -> Option<DOMString> {
        if owner.upcast::<Node>().is_in_a_shadow_tree() {
            return None;
        }
        let title = owner.get_string_attribute(&local_name!("title"));
        (!title.is_empty()).then_some(title)
    }

    // Keep the last title when the sheet loses its owner. A rename does not
    // rerun stylesheet selection or change the sheet's disabled flag.
    pub(crate) fn update_title(&self, owner: &Element) {
        *self.title.borrow_mut() = Self::owner_title(owner);
    }
}

impl StyleSheetMethods<crate::DomTypeHolder> for StyleSheet {
    /// <https://drafts.csswg.org/cssom/#dom-stylesheet-type>
    fn Type(&self) -> DOMString {
        self.type_.clone()
    }

    /// <https://drafts.csswg.org/cssom/#dom-stylesheet-href>
    fn GetHref(&self) -> Option<DOMString> {
        self.href.clone()
    }

    /// <https://drafts.csswg.org/cssom/#dom-stylesheet-ownernode>
    fn GetOwnerNode(&self) -> Option<DomRoot<Element>> {
        self.downcast::<CSSStyleSheet>()
            .and_then(|s| s.owner_node())
    }

    /// <https://drafts.csswg.org/cssom/#dom-stylesheet-parentstylesheet>
    fn GetParentStyleSheet(&self) -> Option<DomRoot<StyleSheet>> {
        self.downcast::<CSSStyleSheet>()?
            .parent_stylesheet()
            .map(DomRoot::upcast)
    }

    /// <https://drafts.csswg.org/cssom/#dom-stylesheet-media>
    fn Media(&self, cx: &mut JSContext) -> DomRoot<MediaList> {
        self.downcast::<CSSStyleSheet>().unwrap().medialist(cx)
    }

    /// <https://drafts.csswg.org/cssom/#dom-stylesheet-title>
    fn GetTitle(&self) -> Option<DOMString> {
        self.title.borrow().clone()
    }

    /// <https://drafts.csswg.org/cssom/#dom-stylesheet-disabled>
    fn Disabled(&self) -> bool {
        self.downcast::<CSSStyleSheet>().unwrap().disabled()
    }

    /// <https://drafts.csswg.org/cssom/#dom-stylesheet-disabled>
    fn SetDisabled(&self, disabled: bool) {
        self.downcast::<CSSStyleSheet>()
            .unwrap()
            .set_disabled(disabled)
    }
}
