/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::reflect_dom_object_with_cx;
use style::properties::{LonghandId, PropertyId, ShorthandId};
use style::selector_parser::PseudoElement;

use super::cssstyledeclaration::{CSSModificationAccess, CSSStyleDeclaration, CSSStyleOwner};
use crate::dom::bindings::codegen::Bindings::CSSStyleDeclarationBinding::CSSStyleDeclarationMethods;
use crate::dom::bindings::codegen::Bindings::CSSStylePropertiesBinding::CSSStylePropertiesMethods;
use crate::dom::bindings::error::ErrorResult;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct CSSStyleProperties {
    declaration: CSSStyleDeclaration,
}

impl CSSStyleProperties {
    #[cfg_attr(crown, expect(crown::unrooted_must_root))]
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &Window,
        owner: CSSStyleOwner,
        pseudo: Option<PseudoElement>,
        modification_access: CSSModificationAccess,
    ) -> DomRoot<Self> {
        let declaration = CSSStyleDeclaration::new_inherited(owner, pseudo, modification_access);
        reflect_dom_object_with_cx(Box::new(Self { declaration }), global, cx)
    }
}

macro_rules! css_properties(
    ( $([$getter:ident, $setter:ident, $id:expr],)* ) => (
        $(
            fn $getter(&self) -> DOMString {
                debug_assert!(
                    $id.enabled_for_all_content(),
                    "Someone forgot a #[Pref] annotation"
                );
                self.declaration.get_property_value($id)
            }
            fn $setter(&self, cx: &mut JSContext, value: DOMString) -> ErrorResult {
                debug_assert!(
                    $id.enabled_for_all_content(),
                    "Someone forgot a #[Pref] annotation"
                );
                self.declaration.set_property(cx, $id, value, DOMString::new())
            }
        )*
    );
);

impl CSSStylePropertiesMethods<crate::DomTypeHolder> for CSSStyleProperties {
    fn Length(&self, _cx: &JSContext) -> u32 {
        self.declaration.Length()
    }

    fn IndexedGetter(&self, index: u32) -> Option<DOMString> {
        self.declaration.IndexedGetter(index)
    }

    // https://drafts.csswg.org/cssom/#dom-cssstyleproperties-cssfloat
    css_properties! {
        [CssFloat, SetCssFloat, PropertyId::NonCustom(LonghandId::Float.into())],
    }

    style::css_properties_accessors!(css_properties);
}
