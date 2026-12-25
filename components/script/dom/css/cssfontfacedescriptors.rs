/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::reflect_dom_object_with_cx;

use super::cssfontfacerule::CSSFontFaceRule;
use super::cssstyledeclaration::{CSSModificationAccess, CSSStyleDeclaration, CSSStyleOwner};
use crate::dom::bindings::codegen::Bindings::CSSFontFaceDescriptorsBinding::CSSFontFaceDescriptorsMethods;
use crate::dom::bindings::codegen::Bindings::CSSStyleDeclarationBinding::CSSStyleDeclarationMethods;
use crate::dom::bindings::error::ErrorResult;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;

#[dom_struct]
pub(crate) struct CSSFontFaceDescriptors {
    declaration: CSSStyleDeclaration,
}

impl CSSFontFaceDescriptors {
    pub(super) fn new(cx: &mut JSContext, rule: &CSSFontFaceRule) -> DomRoot<Self> {
        let declaration = CSSStyleDeclaration::new_inherited(
            CSSStyleOwner::FontFace(Dom::from_ref(rule)),
            None,
            CSSModificationAccess::ReadWrite,
        );
        reflect_dom_object_with_cx(
            Box::new(Self { declaration }),
            rule.global().as_window(),
            cx,
        )
    }
}

macro_rules! descriptor_accessors {
    ($($getter:ident, $setter:ident, $name:literal;)*) => {$(
        fn $getter(&self) -> DOMString {
            self.declaration.GetPropertyValue(DOMString::from($name))
        }

        fn $setter(&self, cx: &mut JSContext, value: DOMString) -> ErrorResult {
            self.declaration.SetProperty(cx, DOMString::from($name), value, DOMString::new())
        }
    )*};
}

impl CSSFontFaceDescriptorsMethods<crate::DomTypeHolder> for CSSFontFaceDescriptors {
    fn Length(&self, _cx: &JSContext) -> u32 {
        self.declaration.Length()
    }

    fn IndexedGetter(&self, index: u32) -> Option<DOMString> {
        self.declaration.IndexedGetter(index)
    }

    descriptor_accessors! {
        Src, SetSrc, "src";
        FontFamily, SetFontFamily, "font-family";
        Font_family, SetFont_family, "font-family";
        FontStyle, SetFontStyle, "font-style";
        Font_style, SetFont_style, "font-style";
        FontWeight, SetFontWeight, "font-weight";
        Font_weight, SetFont_weight, "font-weight";
        FontStretch, SetFontStretch, "font-stretch";
        Font_stretch, SetFont_stretch, "font-stretch";
        FontFeatureSettings, SetFontFeatureSettings, "font-feature-settings";
        Font_feature_settings, SetFont_feature_settings, "font-feature-settings";
        FontVariationSettings, SetFontVariationSettings, "font-variation-settings";
        Font_variation_settings, SetFont_variation_settings, "font-variation-settings";
        FontLanguageOverride, SetFontLanguageOverride, "font-language-override";
        Font_language_override, SetFont_language_override, "font-language-override";
        FontDisplay, SetFontDisplay, "font-display";
        Font_display, SetFont_display, "font-display";
        UnicodeRange, SetUnicodeRange, "unicode-range";
        Unicode_range, SetUnicode_range, "unicode-range";
        AscentOverride, SetAscentOverride, "ascent-override";
        Ascent_override, SetAscent_override, "ascent-override";
        DescentOverride, SetDescentOverride, "descent-override";
        Descent_override, SetDescent_override, "descent-override";
        LineGapOverride, SetLineGapOverride, "line-gap-override";
        Line_gap_override, SetLine_gap_override, "line-gap-override";
        SizeAdjust, SetSizeAdjust, "size-adjust";
        Size_adjust, SetSize_adjust, "size-adjust";
    }
}
