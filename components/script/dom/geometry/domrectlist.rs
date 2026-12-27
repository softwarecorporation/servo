/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
use app_units::Au;
use dom_struct::dom_struct;
use euclid::Rect;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto_and_cx};
use style_traits::CSSPixel;

use crate::dom::bindings::codegen::Bindings::DOMRectListBinding::DOMRectListMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::domrect::DOMRect;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct DOMRectList {
    reflector_: Reflector,
    window: Dom<Window>,
    #[no_trace]
    rects: Vec<Rect<Au, CSSPixel>>,
    wrappers: Vec<MutNullableDom<DOMRect>>,
}

impl DOMRectList {
    fn new_inherited(window: &Window, rects: Vec<Rect<Au, CSSPixel>>) -> DOMRectList {
        DOMRectList {
            reflector_: Reflector::new(),
            window: Dom::from_ref(window),
            wrappers: rects.iter().map(|_| MutNullableDom::new(None)).collect(),
            rects,
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        rects: impl Iterator<Item = Rect<Au, CSSPixel>>,
    ) -> DomRoot<DOMRectList> {
        // Snapshot geometry now, even for indices first read after a reflow.
        reflect_dom_object_with_proto_and_cx(
            Box::new(DOMRectList::new_inherited(window, rects.collect())),
            window,
            None,
            cx,
        )
    }
}

impl DOMRectListMethods<crate::DomTypeHolder> for DOMRectList {
    /// <https://drafts.fxtf.org/geometry/#DOMRectList>
    fn Item(&self, cx: &mut JSContext, index: u32) -> Option<DomRoot<DOMRect>> {
        let index = index as usize;
        let slot = self.wrappers.get(index)?;
        Some(slot.or_init(|| DOMRect::from_layout(cx, self.window.upcast(), self.rects[index])))
    }

    /// <https://drafts.fxtf.org/geometry/#DOMRectList>
    fn IndexedGetter(&self, cx: &mut JSContext, index: u32) -> Option<DomRoot<DOMRect>> {
        self.Item(cx, index)
    }

    /// <https://drafts.fxtf.org/geometry/#DOMRectList>
    fn Length(&self) -> u32 {
        self.rects.len() as u32
    }
}
