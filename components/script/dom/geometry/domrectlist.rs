/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
use app_units::Au;
use dom_struct::dom_struct;
use euclid::Rect;
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto_and_cx};
use style_traits::CSSPixel;

use crate::dom::bindings::codegen::Bindings::DOMRectListBinding::DOMRectListMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::domrect::DOMRect;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct DOMRectList {
    reflector_: Reflector,
    rects: DomRefCell<Vec<Dom<DOMRect>>>,
}

impl DOMRectList {
    fn new_inherited(capacity: usize) -> DOMRectList {
        DOMRectList {
            reflector_: Reflector::new(),
            rects: DomRefCell::new(Vec::with_capacity(capacity)),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        rects: impl Iterator<Item = Rect<Au, CSSPixel>>,
    ) -> DomRoot<DOMRectList> {
        let list = reflect_dom_object_with_proto_and_cx(
            Box::new(DOMRectList::new_inherited(rects.size_hint().0)),
            window,
            None,
            cx,
        );
        // Let the list trace each rect before allocating the next one. Dropping
        // a batch of temporary roots in insertion order scans the root stack repeatedly.
        for rect in rects {
            let rect = DOMRect::from_layout(cx, window.upcast(), rect);
            list.rects.borrow_mut().push(rect.as_traced());
        }
        list
    }

    pub(crate) fn first(&self) -> Option<DomRoot<DOMRect>> {
        self.rects.borrow().first().map(Dom::as_rooted)
    }
}

impl DOMRectListMethods<crate::DomTypeHolder> for DOMRectList {
    /// <https://drafts.fxtf.org/geometry/#DOMRectList>
    fn Item(&self, index: u32) -> Option<DomRoot<DOMRect>> {
        self.rects.borrow().get(index as usize).map(Dom::as_rooted)
    }

    /// <https://drafts.fxtf.org/geometry/#DOMRectList>
    fn IndexedGetter(&self, index: u32) -> Option<DomRoot<DOMRect>> {
        self.Item(index)
    }

    /// <https://drafts.fxtf.org/geometry/#DOMRectList>
    fn Length(&self) -> u32 {
        self.rects.borrow().len() as u32
    }
}
