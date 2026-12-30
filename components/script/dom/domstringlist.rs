/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_cx};

use crate::dom::bindings::codegen::Bindings::DOMStringListBinding::DOMStringListMethods;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::globalscope::GlobalScope;

#[dom_struct]
pub(crate) struct DOMStringList {
    reflector_: Reflector,
    #[conditional_malloc_size_of]
    strings: Rc<Vec<DOMString>>,
}

impl DOMStringList {
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        strings: Rc<Vec<DOMString>>,
    ) -> DomRoot<DOMStringList> {
        let list = Self {
            reflector_: Reflector::new(),
            strings,
        };
        reflect_dom_object_with_cx(Box::new(list), global, cx)
    }

    pub(crate) fn snapshot(&self) -> Rc<Vec<DOMString>> {
        self.strings.clone()
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#sorted-name-list>
    pub(crate) fn compare_names(left: &DOMString, right: &DOMString) -> std::cmp::Ordering {
        left.str().encode_utf16().cmp(right.str().encode_utf16())
    }

    pub(crate) fn new_sorted<'a>(
        cx: &mut JSContext,
        global: &GlobalScope,
        strings: impl IntoIterator<Item = &'a DOMString>,
    ) -> DomRoot<DOMStringList> {
        let mut sorted: Vec<_> = strings.into_iter().cloned().collect();
        sorted.sort_unstable_by(Self::compare_names);
        Self::new(cx, global, Rc::new(sorted))
    }
}

// https://html.spec.whatwg.org/multipage/#domstringlist
impl DOMStringListMethods<crate::DomTypeHolder> for DOMStringList {
    /// <https://html.spec.whatwg.org/multipage/#dom-domstringlist-length>
    fn Length(&self) -> u32 {
        self.strings.len() as u32
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-domstringlist-item>
    fn Item(&self, index: u32) -> Option<DOMString> {
        self.strings.get(index as usize).cloned()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-domstringlist-contains>
    fn Contains(&self, string: DOMString) -> bool {
        self.strings.contains(&string)
    }

    // check-tidy: no specs after this line
    fn IndexedGetter(&self, index: u32) -> Option<DOMString> {
        self.Item(index)
    }
}
