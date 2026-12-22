/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::CustomAutoRooterGuard;
use js::rust::HandleObject;
use js::typedarray::{AllowSharedUint8Array, HeapUint8Array};
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto_and_cx};
use script_bindings::trace::RootedTraceableBox;

use crate::dom::bindings::codegen::Bindings::TextEncoderBinding::{
    TextEncoderEncodeIntoResult, TextEncoderMethods,
};
use crate::dom::bindings::error::Fallible;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::globalscope::GlobalScope;

/// <https://encoding.spec.whatwg.org/#textencoder>
#[dom_struct]
pub(crate) struct TextEncoder {
    reflector_: Reflector,
}

impl TextEncoder {
    fn new_inherited() -> TextEncoder {
        TextEncoder {
            reflector_: Reflector::new(),
        }
    }

    fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
    ) -> DomRoot<TextEncoder> {
        reflect_dom_object_with_proto_and_cx(
            Box::new(TextEncoder::new_inherited()),
            global,
            proto,
            cx,
        )
    }
}

impl TextEncoderMethods<crate::DomTypeHolder> for TextEncoder {
    /// <https://encoding.spec.whatwg.org/#dom-textencoder>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
    ) -> Fallible<DomRoot<TextEncoder>> {
        Ok(TextEncoder::new(cx, global, proto))
    }

    /// <https://encoding.spec.whatwg.org/#dom-textencoder-encoding>
    fn Encoding(&self) -> DOMString {
        DOMString::from("utf-8")
    }

    /// <https://encoding.spec.whatwg.org/#dom-textencoder-encode>
    fn Encode(&self, _cx: &mut JSContext, input: USVString) -> RootedTraceableBox<HeapUint8Array> {
        RootedTraceableBox::new(HeapUint8Array::from_bytes(input.0.into_bytes()))
    }

    /// <https://encoding.spec.whatwg.org/#dom-textencoder-encodeinto>
    fn EncodeInto(
        &self,
        source: USVString,
        destination: CustomAutoRooterGuard<AllowSharedUint8Array>,
    ) -> TextEncoderEncodeIntoResult {
        // USVString is already UTF-8. Never split a scalar at the view boundary.
        let prefix = &source.0[..source.0.floor_char_boundary(destination.len())];
        destination.write_prefix(prefix.as_bytes());
        TextEncoderEncodeIntoResult {
            read: Some(prefix.encode_utf16().count() as u64),
            written: Some(prefix.len() as u64),
        }
    }
}
