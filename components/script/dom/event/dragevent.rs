/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::reflect_dom_object_with_proto_and_cx;

use crate::dom::bindings::codegen::Bindings::DragEventBinding::{DragEventInit, DragEventMethods};
use crate::dom::bindings::codegen::Bindings::MouseEventBinding::MouseEventMethods;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::datatransfer::DataTransfer;
use crate::dom::mouseevent::MouseEvent;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct DragEvent {
    mouseevent: MouseEvent,
    data_transfer: Option<Dom<DataTransfer>>,
}

impl DragEvent {
    pub(crate) fn new_uninitialized(cx: &mut JSContext, window: &Window) -> DomRoot<Self> {
        Self::new_with_proto(cx, window, None, None)
    }

    fn new_with_proto(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        data_transfer: Option<&DataTransfer>,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto_and_cx(
            Box::new(Self {
                mouseevent: MouseEvent::new_inherited(),
                data_transfer: data_transfer.map(Dom::from_ref),
            }),
            window,
            proto,
            cx,
        )
    }
}

impl DragEventMethods<crate::DomTypeHolder> for DragEvent {
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        event_type: DOMString,
        init: &DragEventInit,
    ) -> DomRoot<Self> {
        let event = Self::new_with_proto(cx, window, proto, init.dataTransfer.as_deref());
        event
            .mouseevent
            .init_from_dict(window, event_type, &init.parent);
        event
    }

    fn GetDataTransfer(&self) -> Option<DomRoot<DataTransfer>> {
        self.data_transfer.as_ref().map(|data| data.as_rooted())
    }

    fn IsTrusted(&self) -> bool {
        self.mouseevent.IsTrusted()
    }
}
