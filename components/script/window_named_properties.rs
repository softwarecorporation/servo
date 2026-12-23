/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use js::jsval::UndefinedValue;
use js::rust::{HandleObject, MutableHandleObject};
use js::v8_glue::window_properties::{self, Key};

use crate::dom::bindings::codegen::Bindings::DocumentBinding::NamedPropertyValue;
use crate::dom::bindings::codegen::Bindings::HTMLIFrameElementBinding::HTMLIFrameElementMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::globalscope::GlobalScope;
use crate::js::conversions::ToJSValConvertible;

pub(crate) fn create(proto: HandleObject, mut object: MutableHandleObject) {
    object.set(window_properties::create(proto.get(), |cx, key| {
        let global = GlobalScope::from_current_realm(cx);
        let window = global.as_window();
        let value = match key {
            Key::Name(name) => window.NamedGetter(cx, name.into())?,
            Key::HasFrame(index) => return (index < window.Length()).then(UndefinedValue),
            Key::Frame(index) => {
                let document = window.Document();
                let frames = document.iframes();
                let frame = frames.iter().nth(index as usize)?;
                NamedPropertyValue::WindowProxy(frame.GetContentWindow()?)
            },
        };
        rooted!(&in(cx) let mut rval = UndefinedValue());
        value.safe_to_jsval(cx, rval.handle_mut());
        Some(*rval)
    }));
}
