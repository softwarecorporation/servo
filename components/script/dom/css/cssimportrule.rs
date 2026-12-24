/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;

use cssparser::{Parser, ParserInput};
use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::reflect_dom_object_with_cx;
use servo_arc::Arc;
use style::shared_lock::{Locked, SharedRwLockReadGuard, ToCssWithGuard};
use style::stylesheets::import_rule::{ImportLayer, ImportSheet};
use style::stylesheets::{CssRuleType, ImportRule};
use style_traits::ToCss;

use super::cssrule::{CSSRule, SpecificCSSRule};
use super::cssstylesheet::CSSStyleSheet;
use crate::dom::bindings::codegen::Bindings::CSSImportRuleBinding::CSSImportRuleMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::medialist::MediaList;
use crate::dom::window::Window;
use crate::script_runtime::CanGc;
use crate::stylesheet_loader::IMPORT_PLACEHOLDER;

#[dom_struct]
pub(crate) struct CSSImportRule {
    css_rule: CSSRule,
    child_sheet: MutNullableDom<CSSStyleSheet>,
    media_list: MutNullableDom<MediaList>,
    #[ignore_malloc_size_of = "Stylo"]
    #[no_trace]
    import_rule: RefCell<Arc<Locked<ImportRule>>>,
}

impl CSSImportRule {
    fn new_inherited(
        parent_stylesheet: &CSSStyleSheet,
        import_rule: Arc<Locked<ImportRule>>,
    ) -> Self {
        CSSImportRule {
            css_rule: CSSRule::new_inherited(parent_stylesheet),
            child_sheet: MutNullableDom::new(None),
            media_list: MutNullableDom::new(None),
            import_rule: RefCell::new(import_rule),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        parent_stylesheet: &CSSStyleSheet,
        import_rule: Arc<Locked<ImportRule>>,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_cx(
            Box::new(Self::new_inherited(parent_stylesheet, import_rule)),
            window,
            cx,
        )
    }

    pub(crate) fn update_rule(
        &self,
        import_rule: Arc<Locked<ImportRule>>,
        guard: &SharedRwLockReadGuard,
    ) {
        if let ImportSheet::Sheet(sheet) = &import_rule.read_with(guard).stylesheet {
            if let Some(child) = self.child_sheet.get() {
                child.update_style_stylesheet(sheet, guard);
            }
            if let Some(media) = self.media_list.get() {
                media.update_media_list(sheet.media.clone());
            }
        }
        *self.import_rule.borrow_mut() = import_rule;
    }
}

impl SpecificCSSRule for CSSImportRule {
    fn ty(&self) -> CssRuleType {
        CssRuleType::Import
    }

    fn get_css(&self) -> DOMString {
        let guard = self.css_rule.shared_lock().read();
        self.import_rule
            .borrow()
            .read_with(&guard)
            .to_css_string(&guard)
            .into()
    }
}

impl CSSImportRuleMethods<crate::DomTypeHolder> for CSSImportRule {
    /// <https://drafts.csswg.org/cssom/#dom-cssimportrule-href>
    fn Href(&self) -> USVString {
        // CssUrl::as_str resolves relative URLs. Only serialization exposes
        // the specified value; decode CSS escapes rather than stripping quotes.
        let url = {
            let guard = self.css_rule.shared_lock().read();
            self.import_rule
                .borrow()
                .read_with(&guard)
                .url
                .to_css_string()
        };
        let mut input = ParserInput::new(&url);
        USVString(
            Parser::new(&mut input)
                .expect_url()
                .expect("serialized CSS URL")
                .to_string(),
        )
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssimportrule-media>
    fn Media(&self, cx: &mut JSContext) -> DomRoot<MediaList> {
        self.media_list.or_init(|| {
            let media = {
                let guard = self.css_rule.shared_lock().read();
                let rule = self.import_rule.borrow();
                let sheet = rule
                    .read_with(&guard)
                    .stylesheet
                    .as_sheet()
                    .expect("Servo retains a media-bearing sheet for every import");
                sheet.media.clone()
            };
            MediaList::new(
                cx,
                self.global().as_window(),
                self.css_rule.parent_stylesheet(),
                media,
            )
        })
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssimportrule-supportstext>
    fn GetSupportsText(&self) -> Option<DOMString> {
        let guard = self.css_rule.shared_lock().read();
        self.import_rule
            .borrow()
            .read_with(&guard)
            .supports
            .as_ref()
            .map(|supports| supports.condition.to_css_string().into())
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssimportrule-stylesheet>
    fn GetStyleSheet(&self, can_gc: CanGc) -> Option<DomRoot<CSSStyleSheet>> {
        if let Some(child) = self.child_sheet.get() {
            return Some(child);
        }

        let global = self.global();
        let window = global.as_window();
        let (sheet, href, clean) = {
            let guard = self.css_rule.shared_lock().read();
            let rule = self.import_rule.borrow();
            let rule = rule.read_with(&guard);
            let ImportSheet::Sheet(sheet) = &rule.stylesheet else {
                return None;
            };
            let response = &sheet.contents.read_with(&guard).url_data.0;
            if Arc::ptr_eq(response, &IMPORT_PLACEHOLDER.0) {
                return None;
            }
            let clean = window.Document().is_clean_import(response);
            // Never expose the redirect target of an opaque response.
            let href = if clean {
                Some(DOMString::from(response.as_str()))
            } else {
                rule.url.url().map(|url| DOMString::from(url.as_str()))
            };
            (sheet.clone(), href, clean)
        };
        let child = CSSStyleSheet::new_imported(window, &self.css_rule, href, sheet, clean, can_gc);
        self.child_sheet.set(Some(&child));
        Some(child)
    }

    /// <https://drafts.csswg.org/cssom-1/#dom-cssimportrule-layername>
    fn GetLayerName(&self) -> Option<DOMString> {
        let guard = self.css_rule.shared_lock().read();
        match &self.import_rule.borrow().read_with(&guard).layer {
            ImportLayer::None => None,
            ImportLayer::Anonymous => Some(DOMString::new()),
            ImportLayer::Named(name) => Some(name.to_css_string().into()),
        }
    }
}
