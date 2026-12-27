/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};

use html5ever::local_name;
use js::context::JSContext;
use net_traits::ReferrerPolicy;
use script_bindings::cell::DomRefCell;
use script_bindings::root::Dom;
use servo_arc::Arc;
use style::media_queries::MediaList as StyleMediaList;
use style::stylesheets::{Stylesheet, StylesheetInDocument, UrlExtraData};

use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::csp::{CspReporting, InlineCheckType};
use crate::dom::css::cssstylesheet::CSSStyleSheet;
use crate::dom::css::stylesheet::StyleSheet as DOMStyleSheet;
use crate::dom::css::stylesheetcontentscache::{
    StylesheetContentsCache, StylesheetContentsCacheKey,
};
use crate::dom::documentorshadowroot::StylesheetSource;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, Element, ElementCreator};
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::html::htmlstyleelement::HTMLStyleElement;
use crate::dom::medialist::MediaList;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{BindContext, ChildrenMutation, Node, NodeTraits, UnbindContext};
use crate::dom::svg::svgelement::SVGElement;
use crate::dom::svg::svgstyleelement::SVGStyleElement;
use crate::script_runtime::CanGc;
use crate::stylesheet_loader::StylesheetOwner;

/// The same inline stylesheet lifecycle applies to HTML and SVG style elements.
#[derive(JSTraceable, MallocSizeOf)]
pub(crate) struct StyleBlock {
    #[conditional_malloc_size_of]
    #[no_trace]
    stylesheet: DomRefCell<Option<Arc<Stylesheet>>>,
    #[no_trace]
    stylesheetcontents_cache_key: DomRefCell<Option<StylesheetContentsCacheKey>>,
    cssom_stylesheet: MutNullableDom<CSSStyleSheet>,
    /// <https://html.spec.whatwg.org/multipage/#a-style-sheet-that-is-blocking-scripts>
    parser_inserted: bool,
    in_stack_of_open_elements: Cell<bool>,
    pending_loads: Cell<u32>,
    any_failed_load: Cell<bool>,
}

impl StyleBlock {
    pub(crate) fn new(creator: ElementCreator) -> Self {
        Self {
            stylesheet: DomRefCell::new(None),
            stylesheetcontents_cache_key: DomRefCell::new(None),
            cssom_stylesheet: MutNullableDom::new(None),
            parser_inserted: creator.is_parser_created(),
            in_stack_of_open_elements: Cell::new(creator.is_parser_created()),
            pending_loads: Cell::new(0),
            any_failed_load: Cell::new(false),
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#update-a-style-block>
    pub(crate) fn update_a_style_block(&self, cx: &mut JSContext, element: &Element) {
        if self.in_stack_of_open_elements.get() {
            return;
        }

        // Step 2. If element has an associated CSS style sheet, remove the CSS style sheet in question.
        self.clean_stylesheet_ownership();
        self.unregister_stylesheet(element);

        // During removal the style element is already disconnected, but its
        // former shadow root still needs to flush the changed sheet list.
        if let Some(root) = element.containing_shadow_root()
            && root.upcast::<Node>().is_connected()
        {
            root.invalidate_stylesheets();
        }

        // Step 3. If element is not connected, then return.
        let node = element.upcast::<Node>();
        if !node.is_connected() {
            return;
        }
        assert!(
            node.is_in_a_document_tree() || node.is_in_a_shadow_tree(),
            "This stylesheet does not have an owner, so there's no reason to parse its contents"
        );

        // Step 4. If element's type attribute is present and its value is neither the empty string
        // nor an ASCII case-insensitive match for "text/css", then return.
        let mut type_attribute = element.get_string_attribute(&local_name!("type"));
        type_attribute.make_ascii_lowercase();
        if !type_attribute.is_empty() && type_attribute != "text/css" {
            return;
        }

        // Step 5: If the Should element's inline behavior be blocked by Content Security Policy? algorithm
        // returns "Blocked" when executed upon the style element, "style",
        // and the style element's child text content, then return. [CSP]
        let doc = element.owner_document();
        let global = &element.owner_global();
        let data = node.child_text_content();
        let text = data.str();
        if global
            .get_csp_list()
            .should_elements_inline_type_behavior_be_blocked(
                cx,
                global,
                element,
                InlineCheckType::Style,
                &text,
                doc.get_current_parser_line(),
            )
        {
            return;
        }

        // Step 6. Create a CSS style sheet with the following properties:
        let shared_lock = node.owner_doc().style_shared_author_lock().clone();
        let media = element.get_string_attribute(&local_name!("media"));
        let mq = Arc::new(shared_lock.wrap(MediaList::parse_media_list(
            &media.str(),
            &element.owner_window(),
        )));

        // For duplicate style sheets with identical content, `StylesheetContents` can be reused
        // to avoid reedundant parsing of the style sheets. Additionally, the cache hit rate of
        // stylo's `CascadeDataCache` can now be significantly improved. When shared `StylesheetContents`
        // is modified, copy-on-write will occur, see `CSSStyleSheet::will_modify`.
        let (cache_key, contents) = StylesheetContentsCache::get_or_insert_with(
            &text,
            &shared_lock,
            UrlExtraData(doc.base_url().get_arc()),
            doc.quirks_mode(),
            element,
        );

        let disabled = DOMStyleSheet::owner_title(element)
            .is_some_and(|title| !doc.select_stylesheet_set(title, false));
        let sheet = Arc::new(Stylesheet {
            contents: shared_lock.wrap(contents),
            shared_lock,
            media: mq,
            disabled: AtomicBool::new(disabled),
        });

        // From here we differ from the spec. Since we have a cache,
        // we have two situations:
        //
        // 1. We hit the cache. No fetch ever runs, hence we don't
        // need to muddy with render-/load-blocking
        // 2. We don't hit the cache. In this scenario, we once again
        // have two sub-scenarios:
        //   a. We synchronously parse the contents without any `@import`.
        //      This means we can proceed as in situation 1
        //   b. We synchronously parse the contents and we encounter 1+
        //      `@import` rules. In that case, we do start to load urls.
        //
        // For situation 1 and 2a, we can immediately fire the load event
        // since we are done.
        if self.pending_loads.get() == 0 {
            // Step 4 of https://html.spec.whatwg.org/multipage/#the-style-element:critical-subresources
            //
            // Step 4. Queue an element task on the networking task source given element and the following steps:
            // Step 4.1. If success is true, fire an event named load at element.
            global
                .task_manager()
                .networking_task_source()
                .queue_simple_event(element.upcast(), atom!("load"));
        }

        // For situation 2b, we need to do more work.
        // Therefore, the following steps are actually implemented in
        // `ElementStylesheetLoader::load_with_element`.
        //
        //     Step 7. If element contributes a script-blocking style sheet,
        //     append element to its node document's script-blocking style sheet set.
        //
        //     Step 8. If element's media attribute's value matches the environment
        //     and element is potentially render-blocking, then block rendering on element.

        // Finally, update our stylesheet, regardless of which scenario we ran into
        self.clean_stylesheet_ownership();
        self.set_stylesheet(cx, element, sheet, cache_key);
    }

    // FIXME(emilio): This is duplicated with HTMLLinkElement::set_stylesheet.
    //
    // With the reuse of `StylesheetContent` for same stylesheet string content,
    // this function has a bit difference with `HTMLLinkElement::set_stylesheet` now.
    fn set_stylesheet(
        &self,
        cx: &mut JSContext,
        element: &Element,
        s: Arc<Stylesheet>,
        cache_key: Option<StylesheetContentsCacheKey>,
    ) {
        *self.stylesheet.borrow_mut() = Some(s.clone());
        *self.stylesheetcontents_cache_key.borrow_mut() = cache_key;
        element
            .stylesheet_list_owner()
            .add_owned_stylesheet(cx, element, s);
    }

    pub(crate) fn will_modify_stylesheet(&self, cx: &mut JSContext, element: &Element) {
        if let Some(stylesheet_with_owned_contents) = self.create_owned_contents_stylesheet() {
            // Only the backing sheet changes. Keep the owner and its reflected rules live.
            self.unregister_stylesheet(element);
            if let Some(cssom_stylesheet) = self.cssom_stylesheet.get() {
                let guard = stylesheet_with_owned_contents.shared_lock.read();
                cssom_stylesheet.update_style_stylesheet(&stylesheet_with_owned_contents, &guard);
            }
            self.set_stylesheet(cx, element, stylesheet_with_owned_contents, None);
        }
    }

    pub(crate) fn get_stylesheet(&self) -> Option<Arc<Stylesheet>> {
        self.stylesheet.borrow().clone()
    }

    pub(crate) fn get_cssom_stylesheet(&self, element: &Element) -> Option<DomRoot<CSSStyleSheet>> {
        self.get_stylesheet().map(|sheet| {
            self.cssom_stylesheet.or_init(|| {
                CSSStyleSheet::new(
                    &element.owner_window(),
                    Some(element),
                    "text/css".into(),
                    None, // todo handle location
                    DOMStyleSheet::owner_title(element),
                    sheet,
                    None, // constructor_document
                    CanGc::deprecated_note(),
                )
            })
        })
    }

    fn create_owned_contents_stylesheet(&self) -> Option<Arc<Stylesheet>> {
        let cache_key = self.stylesheetcontents_cache_key.borrow_mut().take()?;
        if cache_key.is_uniquely_owned() {
            StylesheetContentsCache::remove(cache_key);
            return None;
        }

        let stylesheet_with_shared_contents = self.stylesheet.borrow().clone()?;
        let lock = stylesheet_with_shared_contents.shared_lock.clone();
        let guard = stylesheet_with_shared_contents.shared_lock.read();
        let stylesheet_with_owned_contents = Arc::new(Stylesheet {
            contents: lock.wrap(
                stylesheet_with_shared_contents
                    .contents(&guard)
                    .deep_clone(&lock, None, &guard),
            ),
            shared_lock: lock,
            media: stylesheet_with_shared_contents.media.clone(),
            disabled: AtomicBool::new(
                stylesheet_with_shared_contents
                    .disabled
                    .load(Ordering::SeqCst),
            ),
        });

        Some(stylesheet_with_owned_contents)
    }

    fn clean_stylesheet_ownership(&self) {
        if let Some(cssom_stylesheet) = self.cssom_stylesheet.get() {
            // If the CSSOMs change from having an owner node to being ownerless, they may still
            // potentially modify shared stylesheets. Thus, create an new `Stylesheet` with owned
            // `StylesheetContents` to ensure that the potentially modifications are only made on
            // the owned `StylesheetContents`.
            if let Some(stylesheet) = self.create_owned_contents_stylesheet() {
                let guard = stylesheet.shared_lock.read();
                cssom_stylesheet.update_style_stylesheet(&stylesheet, &guard);
            }
            cssom_stylesheet.set_owner_node(None);
        }
        self.cssom_stylesheet.set(None);
    }

    fn unregister_stylesheet(&self, element: &Element) {
        if let Some(s) = self.stylesheet.borrow_mut().take() {
            element
                .stylesheet_list_owner()
                .remove_stylesheet(StylesheetSource::Element(Dom::from_ref(element)), &s);
            let _ = self.stylesheetcontents_cache_key.borrow_mut().take();
        }
    }

    fn attribute_mutated(
        &self,
        cx: &mut js::context::JSContext,
        element: &Element,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        let node = element.upcast::<Node>();
        if !(node.is_in_a_document_tree() || node.is_in_a_shadow_tree())
            || self.in_stack_of_open_elements.get()
        {
            return;
        }

        if attr.name() == "title" {
            if let Some(sheet) = self.cssom_stylesheet.get() {
                sheet.upcast::<DOMStyleSheet>().update_title(element);
            }
        } else if attr.name() == "type" {
            if let AttributeMutation::Set(Some(old_value), _) = mutation
                && **old_value == **attr.value()
            {
                return;
            }
            self.update_a_style_block(cx, element);
        } else if attr.name() == "media"
            && let Some(ref stylesheet) = *self.stylesheet.borrow_mut()
        {
            let shared_lock = node.owner_doc().style_shared_author_lock().clone();
            let mut guard = shared_lock.write();
            let media = stylesheet.media.write_with(&mut guard);
            match mutation {
                AttributeMutation::Set(..) => {
                    *media = MediaList::parse_media_list(&attr.value(), &element.owner_window())
                },
                AttributeMutation::Removed => *media = StyleMediaList::empty(),
            };
            element.stylesheet_list_owner().invalidate_stylesheets();
        }
    }

    fn load_finished(&self, succeeded: bool) -> Option<bool> {
        assert!(self.pending_loads.get() > 0, "What finished?");
        if !succeeded {
            self.any_failed_load.set(true);
        }

        self.pending_loads.set(self.pending_loads.get() - 1);
        if self.pending_loads.get() != 0 {
            return None;
        }

        let any_failed = self.any_failed_load.get();
        self.any_failed_load.set(false);
        Some(any_failed)
    }
}

// Keep DOM dispatch on the concrete element: the superclass (including nonce
// handling) differs, but all stylesheet state belongs to its StyleBlock.
macro_rules! impl_style_element {
    ($style:ty, $base:ty) => {
        impl VirtualMethods for $style {
            fn super_type(&self) -> Option<&dyn VirtualMethods> {
                Some(self.upcast::<$base>())
            }

            fn children_changed(&self, cx: &mut JSContext, mutation: &ChildrenMutation) {
                self.upcast::<$base>().children_changed(cx, mutation);
                self.block().update_a_style_block(cx, self.upcast());
            }

            fn bind_to_tree(&self, cx: &mut JSContext, context: &BindContext) {
                self.upcast::<$base>().bind_to_tree(cx, context);
                self.block().update_a_style_block(cx, self.upcast());
            }

            fn pop(&self, cx: &mut JSContext) {
                self.upcast::<$base>().pop(cx);
                if self.block().in_stack_of_open_elements.replace(false) {
                    self.block().update_a_style_block(cx, self.upcast());
                }
            }

            fn unbind_from_tree(&self, cx: &mut JSContext, context: &UnbindContext) {
                self.upcast::<$base>().unbind_from_tree(cx, context);
                self.block().update_a_style_block(cx, self.upcast());
            }

            fn attribute_mutated(
                &self,
                cx: &mut JSContext,
                attr: AttrRef<'_>,
                mutation: AttributeMutation,
            ) {
                self.upcast::<$base>().attribute_mutated(cx, attr, mutation);
                self.block()
                    .attribute_mutated(cx, self.upcast(), attr, mutation);
            }
        }

        impl StylesheetOwner for $style {
            fn increment_pending_loads_count(&self) {
                let pending = &self.block().pending_loads;
                pending.set(pending.get() + 1);
            }

            fn load_finished(&self, succeeded: bool) -> Option<bool> {
                self.block().load_finished(succeeded)
            }

            fn parser_inserted(&self) -> bool {
                self.block().parser_inserted
            }

            fn potentially_render_blocking(&self) -> bool {
                self.parser_inserted() || self.explicitly_render_blocking()
            }

            fn referrer_policy(&self, _cx: &mut JSContext) -> ReferrerPolicy {
                ReferrerPolicy::EmptyString
            }

            fn set_origin_clean(&self, origin_clean: bool) {
                if let Some(sheet) = self.block().get_cssom_stylesheet(self.upcast()) {
                    sheet.set_origin_clean(origin_clean);
                }
            }
        }
    };
}

impl_style_element!(HTMLStyleElement, HTMLElement);
impl_style_element!(SVGStyleElement, SVGElement);
