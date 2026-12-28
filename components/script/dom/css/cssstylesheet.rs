/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, Ref};
use std::collections::VecDeque;
use std::rc::Rc;

use crossbeam_channel::{Receiver, TryRecvError, bounded};
use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use js::rust::HandleObject;
use parking_lot::Mutex;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::StyleSheetBinding::StyleSheetMethods;
use script_bindings::inheritance::Castable;
use script_bindings::reflector::{reflect_dom_object, reflect_dom_object_with_proto_and_cx};
use script_bindings::root::Dom;
use servo_arc::Arc;
use servo_config::pref;
use servo_url::ServoUrl;
use style::context::QuirksMode;
use style::global_style_data::STYLE_THREAD_POOL;
use style::media_queries::MediaList as StyleMediaList;
use style::shared_lock::{SharedRwLock, SharedRwLockReadGuard};
use style::stylesheets::{
    AllowImportRules, CssRuleTypes, Origin, Stylesheet as StyleStyleSheet, StylesheetContents,
    StylesheetInDocument, UrlExtraData,
};

use super::cssrule::CSSRule;
use super::cssrulelist::{CSSRuleList, RulesSource};
use super::stylesheet::StyleSheet;
use super::stylesheetlist::StyleSheetListOwner;
use crate::dom::bindings::codegen::Bindings::CSSRuleBinding::CSSRuleMethods;
use crate::dom::bindings::codegen::Bindings::CSSStyleSheetBinding::{
    CSSStyleSheetInit, CSSStyleSheetMethods,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::codegen::GenericBindings::CSSRuleListBinding::CSSRuleList_Binding::CSSRuleListMethods;
use crate::dom::bindings::codegen::UnionTypes::MediaListOrString;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::medialist::MediaList;
use crate::dom::node::NodeTraits;
use crate::dom::types::Promise;
use crate::dom::window::{CSSErrorReporter, Window};
use crate::messaging::CommonScriptMsg;
use crate::script_runtime::CanGc;
use crate::task::TaskBox;
use crate::task_source::TaskSourceName;
use crate::test::TrustedPromise;

type PendingReplacement = Receiver<Box<dyn TaskBox>>;

thread_local! {
    // Replacements on different sheets can finish parsing out of order. Reserve
    // their DOM task order on Script, without making any worker wait for a parse.
    static REPLACEMENTS: Arc<Mutex<VecDeque<PendingReplacement>>> =
        Arc::new(Mutex::new(VecDeque::new()));
}

#[dom_struct]
pub(crate) struct CSSStyleSheet {
    stylesheet: StyleSheet,

    /// <https://drafts.csswg.org/cssom/#concept-css-style-sheet-owner-node>
    owner_node: MutNullableDom<Element>,

    owner_rule: Option<Dom<CSSRule>>,
    media_list: MutNullableDom<MediaList>,

    /// <https://drafts.csswg.org/cssom/#ref-for-concept-css-style-sheet-css-rules>
    rule_list: MutNullableDom<CSSRuleList>,

    /// The inner Stylo's [Stylesheet].
    #[ignore_malloc_size_of = "Stylo"]
    #[no_trace]
    style_stylesheet: DomRefCell<Arc<StyleStyleSheet>>,

    /// The inner Stylo's [SharedRwLock], stored at here to avoid referencing
    /// temporary variables.
    #[no_trace]
    style_shared_lock: SharedRwLock,

    /// <https://drafts.csswg.org/cssom/#concept-css-style-sheet-origin-clean-flag>
    origin_clean: Cell<bool>,

    /// In which [Document] that this stylesheet was constructed.
    ///
    /// <https://drafts.csswg.org/cssom/#concept-css-style-sheet-constructor-document>
    constructor_document: Option<Dom<Document>>,

    /// <https://drafts.csswg.org/cssom/#concept-css-style-sheet-disallow-modification-flag>
    disallow_modification: Cell<bool>,

    /// Documents or shadow DOMs thats adopt this stylesheet, they will be notified whenever
    /// the stylesheet is modified.
    adopters: DomRefCell<Vec<StyleSheetListOwner>>,
}

impl CSSStyleSheet {
    fn new_inherited(
        owner: Option<&Element>,
        type_: DOMString,
        href: Option<DOMString>,
        title: Option<DOMString>,
        stylesheet: Arc<StyleStyleSheet>,
        constructor_document: Option<&Document>,
    ) -> CSSStyleSheet {
        CSSStyleSheet {
            stylesheet: StyleSheet::new_inherited(type_, href, title),
            owner_node: MutNullableDom::new(owner),
            owner_rule: None,
            media_list: MutNullableDom::new(None),
            rule_list: MutNullableDom::new(None),
            style_shared_lock: stylesheet.shared_lock.clone(),
            style_stylesheet: DomRefCell::new(stylesheet),
            origin_clean: Cell::new(true),
            constructor_document: constructor_document.map(Dom::from_ref),
            adopters: Default::default(),
            disallow_modification: Cell::new(false),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        window: &Window,
        owner: Option<&Element>,
        type_: DOMString,
        href: Option<DOMString>,
        title: Option<DOMString>,
        stylesheet: Arc<StyleStyleSheet>,
        constructor_document: Option<&Document>,
        can_gc: CanGc,
    ) -> DomRoot<CSSStyleSheet> {
        reflect_dom_object(
            Box::new(CSSStyleSheet::new_inherited(
                owner,
                type_,
                href,
                title,
                stylesheet,
                constructor_document,
            )),
            window,
            can_gc,
        )
    }

    pub(super) fn new_imported(
        window: &Window,
        owner_rule: &CSSRule,
        href: Option<DOMString>,
        stylesheet: Arc<StyleStyleSheet>,
        origin_clean: bool,
        can_gc: CanGc,
    ) -> DomRoot<Self> {
        let mut sheet = Self::new_inherited(None, "text/css".into(), href, None, stylesheet, None);
        sheet.owner_rule = Some(Dom::from_ref(owner_rule));
        sheet.origin_clean.set(origin_clean);
        reflect_dom_object(Box::new(sheet), window, can_gc)
    }

    pub(crate) fn from_module(
        cx: &mut JSContext,
        window: &Window,
        url: &ServoUrl,
        source: &str,
    ) -> DomRoot<Self> {
        Self::new_constructed(cx, window, None, url, source, StyleMediaList::empty(), false)
    }

    fn new_constructed(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        base_url: &ServoUrl,
        source: &str,
        media: StyleMediaList,
        disabled: bool,
    ) -> DomRoot<CSSStyleSheet> {
        let doc = window.Document();
        let shared_lock = doc.style_shared_author_lock().clone();
        let stylesheet = Arc::new(StyleStyleSheet::from_str(
            source,
            UrlExtraData(base_url.get_arc()),
            Origin::Author,
            Arc::new(shared_lock.wrap(media)),
            shared_lock,
            None,
            Some(window.css_error_reporter()),
            doc.quirks_mode(),
            AllowImportRules::No,
        ));
        if disabled {
            stylesheet.set_disabled(true);
        }
        reflect_dom_object_with_proto_and_cx(
            Box::new(CSSStyleSheet::new_inherited(
                None,
                "text/css".into(),
                None,
                None,
                stylesheet,
                Some(&doc),
            )),
            window,
            proto,
            cx,
        )
    }

    pub(crate) fn rulelist(&self, cx: &mut JSContext) -> DomRoot<CSSRuleList> {
        self.rule_list.or_init(|| {
            let sheet = self.style_stylesheet.borrow();
            let guard = sheet.shared_lock.read();
            let rules = sheet.contents(&guard).rules.clone();
            CSSRuleList::new(
                cx,
                self.global().as_window(),
                self,
                None,
                RulesSource::Rules(rules),
            )
        })
    }

    pub(crate) fn disabled(&self) -> bool {
        self.style_stylesheet.borrow().disabled()
    }

    pub(crate) fn href(&self) -> Option<DOMString> {
        self.upcast::<StyleSheet>().GetHref()
    }

    pub(crate) fn title(&self) -> DOMString {
        self.upcast::<StyleSheet>().GetTitle().unwrap_or_default()
    }

    pub(crate) fn get_rule_count(&self) -> u32 {
        let sheet = self.style_stylesheet.borrow();
        let guard = sheet.shared_lock.read();
        sheet.contents(&guard).rules.read_with(&guard).0.len() as u32
    }

    pub(crate) fn origin(&self) -> Origin {
        let guard = self.style_shared_lock.read();
        self.style_stylesheet()
            .clone()
            .contents
            .read_with(&guard)
            .origin
    }

    pub(crate) fn owner_node(&self) -> Option<DomRoot<Element>> {
        self.owner_node.get()
    }

    pub(super) fn parent_stylesheet(&self) -> Option<DomRoot<CSSStyleSheet>> {
        self.owner_rule.as_ref()?.GetParentStyleSheet()
    }

    pub(crate) fn set_disabled(&self, disabled: bool) {
        if self.style_stylesheet.borrow().set_disabled(disabled) {
            self.notify_invalidations();
        }
    }

    pub(crate) fn set_owner_node(&self, value: Option<&Element>) {
        self.owner_node.set(value);
    }

    pub(crate) fn shared_lock(&self) -> &SharedRwLock {
        &self.style_shared_lock
    }

    pub(crate) fn style_stylesheet(&self) -> Ref<'_, Arc<StyleStyleSheet>> {
        self.style_stylesheet.borrow()
    }

    pub(crate) fn set_origin_clean(&self, origin_clean: bool) {
        self.origin_clean.set(origin_clean);
    }

    pub(crate) fn medialist(&self, cx: &mut JSContext) -> DomRoot<MediaList> {
        self.media_list.or_init(|| {
            MediaList::new(
                cx,
                self.global().as_window(),
                self,
                self.style_stylesheet().media.clone(),
            )
        })
    }

    /// <https://drafts.csswg.org/cssom/#concept-css-style-sheet-constructed-flag>
    #[inline]
    pub(crate) fn is_constructed(&self) -> bool {
        self.constructor_document.is_some()
    }

    pub(crate) fn constructor_document_matches(&self, other_doc: &Document) -> bool {
        match &self.constructor_document {
            Some(doc) => *doc == other_doc,
            None => false,
        }
    }

    /// Add a [StyleSheetListOwner] as an adopter to be notified whenever this stylesheet is
    /// modified.
    #[cfg_attr(crown, expect(crown::unrooted_must_root))]
    pub(crate) fn add_adopter(&self, owner: StyleSheetListOwner) {
        debug_assert!(self.is_constructed());
        self.adopters.borrow_mut().push(owner);
    }

    pub(crate) fn remove_adopter(&self, owner: &StyleSheetListOwner) {
        let adopters = &mut *self.adopters.borrow_mut();
        if let Some(index) = adopters.iter().position(|o| o == owner) {
            adopters.swap_remove(index);
        }
    }

    pub(crate) fn will_modify(&self, cx: &mut JSContext) {
        if let Some(parent) = self.parent_stylesheet() {
            return parent.will_modify(cx);
        }
        let Some(node) = self.owner_node.get() else {
            return;
        };

        if let Some(block) = node.style_block() {
            block.will_modify_stylesheet(cx, &node);
        }
    }

    pub(crate) fn update_style_stylesheet(
        &self,
        style_stylesheet: &Arc<StyleStyleSheet>,
        guard: &SharedRwLockReadGuard,
    ) {
        // When the shared `StylesheetContents` is about to be modified,
        // `CSSStyleSheet::owner_node` performs a copy-on-write to avoid
        // affecting other sharers, see `CSSStyleSheet::will_modify`. And
        // then updates the references to `CssRule` or `PropertyDeclarationBlock`
        // stored in the CSSOMs to ensure that modifications are made only
        // on the new copy.
        *self.style_stylesheet.borrow_mut() = style_stylesheet.clone();
        if let Some(media) = self.media_list.get() {
            media.update_media_list(style_stylesheet.media.clone());
        }
        if let Some(rulelist) = self.rule_list.get() {
            let rules = style_stylesheet.contents(guard).rules.clone();
            rulelist.update_rules(RulesSource::Rules(rules), guard);
        }
    }

    /// Invalidate all stylesheet set this stylesheet is a part on.
    pub(crate) fn notify_invalidations(&self) {
        if let Some(parent) = self.parent_stylesheet() {
            return parent.notify_invalidations();
        }
        let invalidate = |owner: &StyleSheetListOwner| {
            if let StyleSheetListOwner::Document(document) = owner {
                document.invalidate_font_rule_hint(&self.style_stylesheet());
            }
            owner.invalidate_stylesheets();
        };
        if let Some(owner) = self.owner_node() {
            invalidate(&owner.stylesheet_list_owner());
        }
        for adopter in self.adopters.borrow().iter() {
            invalidate(adopter);
        }
    }

    /// <https://drafts.csswg.org/cssom/#concept-css-style-sheet-disallow-modification-flag>
    pub(crate) fn disallow_modification(&self) -> bool {
        self.disallow_modification.get()
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssstylesheet-replacesync> Steps 2+
    fn do_replace_sync(&self, cx: &mut JSContext, text: USVString) {
        let global = self.global();
        let window = global.as_window();

        self.will_modify(cx);
        let contents = Self::parse_replacement(
            &text,
            self.replacement_url_data(),
            &self.style_shared_lock,
            window.css_error_reporter(),
            window.Document().quirks_mode(),
        );
        self.install_replacement(contents);
    }

    fn replacement_url_data(&self) -> UrlExtraData {
        self.style_stylesheet()
            .contents(&self.style_shared_lock.read())
            .url_data
            .clone()
    }

    /// Steps 2–3 of replaceSync and 4.1–4.2 of replace. Parse new rules without
    /// borrowing the live sheet or taking a guard on the document's shared lock.
    fn parse_replacement(
        text: &str,
        url_data: UrlExtraData,
        shared_lock: &SharedRwLock,
        reporter: &CSSErrorReporter,
        quirks_mode: QuirksMode,
    ) -> Arc<StylesheetContents> {
        let _span = profile_traits::trace_span!("ParseStylesheet").entered();
        StylesheetContents::from_str(
            text,
            url_data,
            Origin::Author,
            shared_lock,
            None,
            Some(reporter),
            quirks_mode,
            AllowImportRules::No,
            /* sanitization_data = */ None,
        )
    }

    /// Step 4 of replaceSync and 4.3 of replace. Only Script publishes the rules.
    fn install_replacement(&self, new_contents: Arc<StylesheetContents>) {
        let sheet = self.style_stylesheet();
        {
            let mut write_guard = self.style_shared_lock.write();
            *sheet.contents.write_with(&mut write_guard) = new_contents;
        }

        if let Some(list) = self.rule_list.get() {
            let guard = self.style_shared_lock.read();
            let rules = &sheet.contents(&guard).rules;
            list.replace_rules(rules.clone(), rules.read_with(&guard).0.len());
        }

        // Notify invalidation to update the styles immediately.
        self.notify_invalidations();
    }
}

impl CSSStyleSheetMethods<crate::DomTypeHolder> for CSSStyleSheet {
    /// <https://drafts.csswg.org/cssom/#dom-cssstylesheet-cssstylesheet>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        options: &CSSStyleSheetInit,
    ) -> Fallible<DomRoot<Self>> {
        let doc = window.Document();
        let base_url = doc.base_url();
        let base_url = match &options.baseURL {
            Some(url) => base_url.join(&url.str()).map_err(|_| {
                Error::NotAllowed(Some("Invalid stylesheet base URL".to_string()))
            })?,
            None => base_url,
        };
        let media = match &options.media {
            Some(media) => match media {
                MediaListOrString::MediaList(media_list) => media_list.clone_media_list(),
                MediaListOrString::String(str) => MediaList::parse_media_list(&str.str(), window),
            },
            None => StyleMediaList::empty(),
        };
        Ok(Self::new_constructed(
            cx, window, proto, &base_url, "", media, options.disabled,
        ))
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssstylesheet-ownerrule>
    fn GetOwnerRule(&self) -> Option<DomRoot<CSSRule>> {
        self.owner_rule.as_ref().map(|rule| DomRoot::from_ref(&**rule))
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssstylesheet-cssrules>
    fn GetCssRules(&self, cx: &mut JSContext) -> Fallible<DomRoot<CSSRuleList>> {
        // If the origin-clean flag is unset, we throw an error as the API implicitly allows modification of CSS rules.
        if !self.origin_clean.get() {
            return Err(Error::Security(Some(
                "Not allowed to access cross-origin style sheet".to_string(),
            )));
        }
        Ok(self.rulelist(cx))
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssstylesheet-insertrule>
    fn InsertRule(&self, cx: &mut JSContext, rule: DOMString, index: u32) -> Fallible<u32> {
        // Step 1. If the origin-clean flag is unset, throw a SecurityError exception.
        if !self.origin_clean.get() {
            return Err(Error::Security(Some(
                "Not allowed to access cross-origin style sheet".to_string(),
            )));
        }

        // Step 2. If the disallow modification flag is set, throw a NotAllowedError DOMException.
        if self.disallow_modification() {
            return Err(Error::NotAllowed(Some(
                "This method can only be called on modifiable style sheets".to_string(),
            )));
        }

        self.rulelist(cx)
            .insert_rule(cx, &rule, index, CssRuleTypes::default(), None)
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssstylesheet-deleterule>
    fn DeleteRule(&self, cx: &mut JSContext, index: u32) -> ErrorResult {
        // Step 1. If the origin-clean flag is unset, throw a SecurityError exception.
        if !self.origin_clean.get() {
            return Err(Error::Security(Some(
                "Not allowed to access cross-origin style sheet".to_string(),
            )));
        }

        // Step 2. If the disallow modification flag is set, throw a NotAllowedError DOMException.
        if self.disallow_modification() {
            return Err(Error::NotAllowed(Some(
                "This method can only be called on modifiable style sheets".to_string(),
            )));
        }
        self.rulelist(cx).remove_rule(cx, index)
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssstylesheet-rules>
    fn GetRules(&self, cx: &mut JSContext) -> Fallible<DomRoot<CSSRuleList>> {
        self.GetCssRules(cx)
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssstylesheet-removerule>
    fn RemoveRule(&self, cx: &mut JSContext, index: u32) -> ErrorResult {
        self.DeleteRule(cx, index)
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssstylesheet-addrule>
    fn AddRule(
        &self,
        cx: &mut js::context::JSContext,
        selector: DOMString,
        block: DOMString,
        optional_index: Option<u32>,
    ) -> Fallible<i32> {
        // > 1. Let *rule* be an empty string.
        // > 2. Append *selector* to *rule*.
        let mut rule = selector;

        // > 3. Append " { " to *rule*.
        // > 4. If *block* is not empty, append *block*, followed by a space, to *rule*.
        // > 5. Append "}" to *rule*.
        if block.is_empty() {
            rule.push_str(" { }");
        } else {
            rule.push_str(" { ");
            rule.push_str(&block.str());
            rule.push_str(" }");
        };

        // > 6. Let *index* be *optionalIndex* if provided, or the number of CSS rules in the stylesheet otherwise.
        let index = optional_index.unwrap_or_else(|| self.rulelist(cx).Length());

        // > 7. Call `insertRule()`, with *rule* and *index* as arguments.
        self.InsertRule(cx, rule, index)?;

        // > 8. Return -1.
        Ok(-1)
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssstylesheet-replace>
    fn Replace(&self, cx: &mut CurrentRealm, text: USVString) -> Fallible<Rc<Promise>> {
        // Step 1. Let promise be a promise.
        let promise = Promise::new_in_realm(cx);

        // Step 2. If the constructed flag is not set, or the disallow modification flag is set,
        // reject promise with a NotAllowedError DOMException and return promise.
        if !self.is_constructed() {
            return Err(Error::NotAllowed(Some(
                "This method can only be called on constructed style sheets".to_string(),
            )));
        }
        if self.disallow_modification() {
            return Err(Error::NotAllowed(Some(
                "This method can only be called on modifiable style sheets".to_string(),
            )));
        }

        // Step 3. Set the disallow modification flag.
        self.disallow_modification.set(true);

        // Step 4. In parallel, do these steps:
        let trusted_sheet = Trusted::new(self);
        let trusted_promise = TrustedPromise::new(promise.clone());
        let resolve = move |cx: &mut JSContext, sheet: DomRoot<Self>| {
            // Steps 4.4–4.5. Resolving can invoke a then getter that replaces the sheet again.
            sheet.disallow_modification.set(false);
            trusted_promise.root().resolve_native(cx, &sheet);
        };

        let global = self.global();
        let window = global.as_window();
        // A constructed sheet can outlive its frame. Its completion belongs to
        // the script thread, not the frame's cancellable document task queue.
        let sender = window.event_loop_sender();
        let queue = move |task| {
            let source = TaskSourceName::DOMManipulation;
            let _ = sender.send(CommonScriptMsg::Task(source.into(), task, None, source));
        };
        if pref!(dom_parallel_css_parsing_enabled)
            && let Some(pool) = STYLE_THREAD_POOL.pool().as_ref()
        {
            let url_data = self.replacement_url_data();
            let shared_lock = self.style_shared_lock.clone();
            let reporter = window.css_error_reporter().clone();
            let quirks_mode = window.Document().quirks_mode();
            let replacements = REPLACEMENTS.with(Arc::clone);
            let (ready, slot) = bounded(1);
            replacements.lock().push_back(slot);

            pool.spawn(move || {
                let contents =
                    Self::parse_replacement(&text, url_data, &shared_lock, &reporter, quirks_mode);
                let task = task!(cssstylesheet_replace: move |cx| {
                    let sheet = trusted_sheet.root();
                    sheet.will_modify(cx);
                    sheet.install_replacement(contents);
                    resolve(cx, sheet);
                });
                let _ = ready.send(Box::new(task));

                // Drain only the ready prefix, in the order replace() was called.
                let mut replacements = replacements.lock();
                while let Some(slot) = replacements.front() {
                    match slot.try_recv() {
                        Ok(task) => queue(task),
                        Err(TryRecvError::Disconnected) => {},
                        Err(TryRecvError::Empty) => break,
                    }
                    replacements.pop_front();
                }
            });
        } else {
            queue(Box::new(task!(cssstylesheet_replace: move |cx| {
                let sheet = trusted_sheet.root();
                sheet.do_replace_sync(cx, text);
                resolve(cx, sheet);
            })));
        }

        Ok(promise)
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssstylesheet-replacesync>
    fn ReplaceSync(&self, cx: &mut js::context::JSContext, text: USVString) -> Result<(), Error> {
        // Step 1. If the constructed flag is not set, or the disallow modification flag is set,
        // throw a NotAllowedError DOMException.
        if !self.is_constructed() || self.disallow_modification() {
            return Err(Error::NotAllowed(Some(
                "This method can only be called on constructed style sheets".to_string(),
            )));
        }
        if self.disallow_modification() {
            return Err(Error::NotAllowed(Some(
                "This method can only be called on modifiable style sheets".to_string(),
            )));
        }
        self.do_replace_sync(cx, text);
        Ok(())
    }
}
