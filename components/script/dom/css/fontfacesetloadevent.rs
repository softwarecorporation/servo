/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::{HandleObject, MutableHandleValue};
use script_bindings::reflector::reflect_dom_object_with_proto_and_cx;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::EventBinding::{EventInit, EventMethods};
use crate::dom::bindings::codegen::Bindings::FontFaceSetLoadEventBinding::{
    FontFaceSetLoadEventInit, FontFaceSetLoadEventMethods,
};
use crate::dom::bindings::frozenarray::CachedFrozenArray;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::event::Event;
use crate::dom::fontface::FontFace;
use crate::dom::globalscope::GlobalScope;
use crate::dom::window::Window;

/// <https://drafts.csswg.org/css-font-loading/#fontfacesetloadevent>
#[dom_struct]
pub(crate) struct FontFaceSetLoadEvent {
    event: Event,
    fontfaces: Vec<Dom<FontFace>>,
    #[ignore_malloc_size_of = "mozjs"]
    frozen_fontfaces: CachedFrozenArray,
}

impl FontFaceSetLoadEvent {
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        type_: Atom,
        fontfaces: &[DomRoot<FontFace>],
    ) -> DomRoot<Self> {
        Self::new_with_proto(cx, global, None, type_, &EventInit::empty(), fontfaces)
    }

    fn new_with_proto(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        type_: Atom,
        init: &EventInit,
        fontfaces: &[DomRoot<FontFace>],
    ) -> DomRoot<Self> {
        let ev = reflect_dom_object_with_proto_and_cx(
            Box::new(Self {
                event: Event::new_inherited(),
                fontfaces: fontfaces
                    .iter()
                    .map(|face| Dom::from_ref(&**face))
                    .collect(),
                frozen_fontfaces: CachedFrozenArray::new(),
            }),
            global,
            proto,
            cx,
        );
        ev.event.init_event(type_, init.bubbles, init.cancelable);
        ev.event.set_composed(init.composed);
        ev
    }
}

impl FontFaceSetLoadEventMethods<crate::DomTypeHolder> for FontFaceSetLoadEvent {
    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfacesetloadevent-fontfacesetloadevent>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &FontFaceSetLoadEventInit,
    ) -> DomRoot<Self> {
        Self::new_with_proto(
            cx,
            window.as_global_scope(),
            proto,
            type_.into(),
            &init.parent,
            &init.fontfaces,
        )
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfacesetloadevent-fontfaces>
    fn Fontfaces(&self, cx: &mut JSContext, retval: MutableHandleValue) {
        self.frozen_fontfaces.get_or_init(
            cx,
            || {
                self.fontfaces
                    .iter()
                    .map(|face| DomRoot::from_ref(&**face))
                    .collect()
            },
            retval,
        );
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}
