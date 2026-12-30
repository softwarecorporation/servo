/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;

use cssparser::{Parser, ParserInput};
use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::reflect_dom_object_with_cx;
use servo_arc::Arc;
use style::font_face::{DescriptorId, Descriptors, parse_font_face_block};
use style::shared_lock::{Locked, ToCssWithGuard};
use style::stylesheets::{CssRuleType, FontFaceRule, StylesheetInDocument};
use style_traits::ParsingMode;

use super::cssfontfacedescriptors::CSSFontFaceDescriptors;
use super::cssrule::{CSSRule, SpecificCSSRule};
use super::cssstylesheet::CSSStyleSheet;
use crate::css::parser_context_for_document;
use crate::dom::bindings::codegen::Bindings::CSSFontFaceRuleBinding::CSSFontFaceRuleMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct CSSFontFaceRule {
    css_rule: CSSRule,
    style: MutNullableDom<CSSFontFaceDescriptors>,
    #[ignore_malloc_size_of = "Stylo"]
    #[no_trace]
    font_face_rule: RefCell<Arc<Locked<FontFaceRule>>>,
}

impl CSSFontFaceRule {
    fn new_inherited(
        parent_stylesheet: &CSSStyleSheet,
        fontfacerule: Arc<Locked<FontFaceRule>>,
    ) -> CSSFontFaceRule {
        CSSFontFaceRule {
            css_rule: CSSRule::new_inherited(parent_stylesheet),
            style: Default::default(),
            font_face_rule: RefCell::new(fontfacerule),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        parent_stylesheet: &CSSStyleSheet,
        fontfacerule: Arc<Locked<FontFaceRule>>,
    ) -> DomRoot<CSSFontFaceRule> {
        reflect_dom_object_with_cx(
            Box::new(CSSFontFaceRule::new_inherited(
                parent_stylesheet,
                fontfacerule,
            )),
            window,
            cx,
        )
    }

    pub(crate) fn update_rule(&self, fontfacerule: Arc<Locked<FontFaceRule>>) {
        *self.font_face_rule.borrow_mut() = fontfacerule;
    }

    pub(super) fn with_descriptors<R>(&self, read: impl FnOnce(&Descriptors) -> R) -> R {
        let guard = self.css_rule.shared_lock().read();
        read(&self.font_face_rule.borrow().read_with(&guard).descriptors)
    }

    pub(super) fn descriptor_value(&self, name: &str) -> DOMString {
        let Ok(id) = DescriptorId::from_ident(name) else {
            return DOMString::new();
        };
        self.with_descriptors(|descriptors| {
            let mut value = String::new();
            descriptors.get(id, &mut value).unwrap();
            value.into()
        })
    }

    // None replaces the entire declaration block; Some updates just one descriptor.
    pub(super) fn set_descriptors(&self, cx: &mut JSContext, name: Option<&str>, value: &str) {
        let Ok(id) = name.map(DescriptorId::from_ident).transpose() else {
            return;
        };
        let sheet = self.css_rule.parent_stylesheet();
        let url_data = sheet
            .style_stylesheet()
            .contents(&self.css_rule.shared_lock().read())
            .url_data
            .clone();
        let document = self.global().as_window().Document();
        let context = parser_context_for_document(
            &document,
            CssRuleType::FontFace,
            ParsingMode::DEFAULT,
            &url_data,
        );
        let mut input = ParserInput::new(value);
        let mut parser = Parser::new(&mut input);
        let mut next = self.with_descriptors(Clone::clone);
        if let Some(id) = id {
            let changed = if value.is_empty() {
                next.remove(id)
            } else {
                next.set(id, &context, &mut parser).unwrap_or(false)
            };
            if !changed {
                return;
            }
        } else {
            let location = parser.current_source_location();
            let parsed = parse_font_face_block(&context, &mut parser, location).descriptors;
            if parsed == next {
                return;
            }
            next = parsed;
        }

        // will_modify can replace the shared rule. Resolve it only after copy-on-write.
        sheet.will_modify(cx);
        {
            let mut guard = self.css_rule.shared_lock().write();
            self.font_face_rule
                .borrow()
                .write_with(&mut guard)
                .descriptors = next;
        }
        sheet.notify_invalidations();
    }
}

impl CSSFontFaceRuleMethods<crate::DomTypeHolder> for CSSFontFaceRule {
    fn Style(&self, cx: &mut JSContext) -> DomRoot<CSSFontFaceDescriptors> {
        self.style.or_init(|| CSSFontFaceDescriptors::new(cx, self))
    }
}

impl SpecificCSSRule for CSSFontFaceRule {
    fn ty(&self) -> CssRuleType {
        CssRuleType::FontFace
    }

    fn get_css(&self) -> DOMString {
        let guard = self.css_rule.shared_lock().read();
        self.font_face_rule
            .borrow()
            .read_with(&guard)
            .to_css_string(&guard)
            .into()
    }
}
