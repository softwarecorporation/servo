/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::borrow::Cow;
use std::cell::Cell;
use std::rc::Rc;

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::JSContext;
use js::rust::HandleObject;
use net_traits::request::ParserMetadata;
use script_bindings::cell::DomRefCell;
use style::str::HTML_SPACE_CHARACTERS;

use crate::document_loader::{LoadBlocker, LoadType};
use crate::dom::bindings::codegen::Bindings::SVGScriptElementBinding::SVGScriptElementMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::csp::{CspReporting, InlineCheckType};
use crate::dom::document::Document;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{
    AttributeMutation, Element, ElementCreator, cors_setting_for_element,
    cors_settings_attribute_credential_mode, referrer_policy_for_element,
};
use crate::dom::globalscope::script_execution::ErrorReporting;
use crate::dom::html::htmlscriptelement::{
    ExternalScriptKind, SCRIPT_JS_MIMES, Script, ScriptResult, ScriptType, fetch_a_classic_script,
};
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{ChildrenMutation, CloneChildrenFlag, Node, NodeTraits};
use crate::dom::svg::svganimatedstring::SVGAnimatedString;
use crate::dom::svg::svgelement::SVGElement;
use crate::script_module::{
    ModuleTree, ScriptFetchOptions, fetch_an_external_module_script, fetch_inline_module_script,
};
use crate::script_runtime::IntroductionType;

#[dom_struct]
pub(crate) struct SVGScriptElement {
    svgelement: SVGElement,
    script_document: MutNullableDom<Document>,
    force_async: Cell<bool>,
    #[conditional_malloc_size_of]
    inline_module: DomRefCell<Option<Rc<ModuleTree>>>,
    href: MutNullableDom<SVGAnimatedString>,
    load_blocker: DomRefCell<Option<LoadBlocker>>,
    external: Cell<bool>,
    already_started: Cell<bool>,
    line_number: u64,
}

impl SVGScriptElement {
    pub(crate) fn new(
        cx: &mut JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
        creator: ElementCreator,
    ) -> DomRoot<Self> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(Self {
                svgelement: SVGElement::new_inherited(local_name, prefix, document),
                href: Default::default(),
                load_blocker: Default::default(),
                external: Cell::new(false),
                force_async: Cell::new(!creator.is_parser_created()),
                inline_module: Default::default(),
                script_document: MutNullableDom::new(
                    creator.is_parser_created().then_some(document),
                ),
                already_started: Cell::new(false),
                line_number: creator.return_line_number(),
            }),
            document,
            proto,
        )
    }

    /// <https://svgwg.org/svg2-draft/interact.html#ScriptElement>
    pub(crate) fn prepare(&self, cx: &mut JSContext, parser_document: &Document) {
        if self.script_document != Some(parser_document) {
            return;
        }
        // An empty script or an unsupported type can be retried by a later DOM mutation.
        self.script_document.set(None);
        self.force_async.set(
            !self
                .upcast::<Element>()
                .has_attribute(&local_name!("async")),
        );
        self.prepare_script(cx, Some(parser_document));
    }

    fn prepare_script(&self, cx: &mut JSContext, parser_document: Option<&Document>) {
        if self.already_started.get() || !self.upcast::<Node>().is_connected() {
            return;
        }
        let element = self.upcast::<Element>();
        let href = SVGAnimatedString::href_value(element);
        let text = href
            .is_none()
            .then(|| self.upcast::<Node>().child_text_content());
        if text.as_ref().is_some_and(|text| text.is_empty()) {
            return;
        }

        let type_attribute = element.get_string_attribute(&local_name!("type"));
        let normalized = type_attribute.to_ascii_lowercase();
        let script_type = match normalized.trim_matches(HTML_SPACE_CHARACTERS) {
            "module" => ScriptType::Module,
            mime if type_attribute.is_empty() || SCRIPT_JS_MIMES.contains(&mime) => {
                ScriptType::Classic
            },
            _ => return,
        };

        let doc = self.owner_document();
        if parser_document.is_some_and(|parser| parser != &*doc) || !doc.scripting_enabled() {
            return;
        }
        self.already_started.set(true);
        if parser_document.is_some() {
            self.force_async.set(false);
        }
        self.script_document.set(Some(&doc));
        let global = doc.global();

        let cryptographic_nonce =
            if element.is_nonceable() || !element.has_attribute(&local_name!("nonce")) {
                element.nonce_value().trim().to_owned()
            } else {
                String::new()
            };
        let mut options = ScriptFetchOptions {
            cryptographic_nonce,
            integrity_metadata: element
                .get_attribute_string_value(&local_name!("integrity"))
                .unwrap_or_default(),
            parser_metadata: if parser_document.is_some() {
                ParserMetadata::ParserInserted
            } else {
                ParserMetadata::NotParserInserted
            },
            referrer_policy: referrer_policy_for_element(element),
            credentials_mode: cors_settings_attribute_credential_mode(element),
            render_blocking: false,
        };
        let kind = ExternalScriptKind::for_script(
            element,
            parser_document.is_some(),
            self.Async(),
            script_type,
        );
        if let Some(href) = href {
            let Some(url) = (!href.is_empty())
                .then(|| doc.base_url().join(&href).ok())
                .flatten()
            else {
                global
                    .task_manager()
                    .dom_manipulation_task_source()
                    .queue_simple_event(self.upcast(), atom!("error"));
                return;
            };
            self.external.set(true);
            *self.load_blocker.borrow_mut() =
                Some(LoadBlocker::new(&doc, LoadType::Script(url.clone())));
            kind.enqueue(&doc, element);
            if script_type == ScriptType::Module {
                if !element.has_attribute(&local_name!("integrity")) {
                    options.integrity_metadata = global
                        .import_map()
                        .resolve_a_module_integrity_metadata(&url);
                }
                let script = DomRoot::from_ref(element);
                fetch_an_external_module_script(cx, url, &global, options, move |cx, tree| {
                    script.finish_script_fetch(cx, kind, tree.map(Script::Module).ok_or(()));
                });
                return;
            }
            fetch_a_classic_script(
                element,
                kind,
                url,
                cors_setting_for_element(element),
                options,
                doc.encoding(),
            );
            return;
        }
        let text = text.unwrap();
        let source = text.str();
        if global
            .get_csp_list()
            .should_elements_inline_type_behavior_be_blocked(
                cx,
                &global,
                element,
                InlineCheckType::Script,
                &source,
                self.line_number as u32,
            )
        {
            return;
        }
        if script_type == ScriptType::Module {
            drop(source);
            let base_url = doc.base_url();
            *self.load_blocker.borrow_mut() =
                Some(LoadBlocker::new(&doc, LoadType::Script(base_url.clone())));
            kind.enqueue(&doc, element);
            let script = DomRoot::from_ref(element);
            fetch_inline_module_script(
                cx,
                &global,
                Rc::new(text),
                base_url,
                options,
                self.line_number as u32,
                Some(IntroductionType::INLINE_SCRIPT),
                move |_, tree| script.queue_inline_module(kind, tree),
            );
            return;
        }
        let script = global.create_a_classic_script(
            cx,
            Cow::Borrowed(&source),
            doc.base_url(),
            options,
            ErrorReporting::Unmuted,
            Some(IntroductionType::INLINE_SCRIPT),
            self.line_number as u32,
            false,
        );
        let result = Ok(Script::Classic(script));

        if parser_document.is_some()
            && doc
                .get_current_parser()
                .is_some_and(|parser| parser.script_nesting_level() <= 1)
            && doc.has_a_stylesheet_that_is_blocking_scripts()
        {
            doc.set_pending_parsing_blocking_script(self.upcast::<Element>(), Some(result));
        } else {
            self.execute(cx, result);
        }
    }

    pub(crate) fn inline_module(&self) -> &DomRefCell<Option<Rc<ModuleTree>>> {
        &self.inline_module
    }

    pub(crate) fn finish_fetch(
        &self,
        cx: &mut JSContext,
        kind: ExternalScriptKind,
        result: ScriptResult,
    ) {
        if let Some(doc) = self.script_document.get() {
            kind.finish(cx, &doc, self.upcast(), result);
        }
        LoadBlocker::terminate(&self.load_blocker, cx);
    }

    /// <https://html.spec.whatwg.org/multipage/#execute-the-script-element>
    pub(crate) fn execute(&self, cx: &mut JSContext, result: ScriptResult) {
        let Some(preparation_time_document) = self.script_document.take() else {
            return;
        };
        let doc = self.owner_document();
        if *doc != *preparation_time_document || !doc.scripting_enabled() {
            return;
        }

        self.upcast::<Element>()
            .run_prepared_script(cx, &doc, self.external.get(), result);
    }
}

impl VirtualMethods for SVGScriptElement {
    fn children_changed(&self, cx: &mut JSContext, mutation: &ChildrenMutation) {
        self.super_type().unwrap().children_changed(cx, mutation);
        if !self.already_started.get()
            && self.script_document.get().is_none()
            && self.upcast::<Node>().is_connected()
        {
            let script = DomRoot::from_ref(self);
            self.owner_document().add_delayed_task(
                task!(SvgScriptPrepare: |cx, script: DomRoot<SVGScriptElement>| {
                    script.prepare_script(cx, None);
                }),
            );
        }
    }

    fn post_connection_steps(&self, cx: &mut JSContext) {
        self.super_type().unwrap().post_connection_steps(cx);
        if self.script_document.get().is_none() {
            self.prepare_script(cx, None);
        }
    }

    fn attribute_mutated(
        &self,
        cx: &mut JSContext,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        self.super_type()
            .unwrap()
            .attribute_mutated(cx, attr, mutation);
        if attr.local_name() == &local_name!("async")
            && attr.namespace() == &ns!()
            && matches!(mutation, AttributeMutation::Set(..))
        {
            self.force_async.set(false);
        } else if self.script_document.get().is_none()
            && attr.local_name() == &local_name!("href")
            && matches!(attr.namespace(), &ns!() | &ns!(xlink))
            && matches!(mutation, AttributeMutation::Set(..))
        {
            self.prepare_script(cx, None);
        }
    }

    fn cloning_steps(
        &self,
        cx: &mut JSContext,
        copy: &Node,
        doc: Option<&Document>,
        children: CloneChildrenFlag,
    ) {
        self.super_type()
            .unwrap()
            .cloning_steps(cx, copy, doc, children);
        copy.downcast::<Self>()
            .unwrap()
            .already_started
            .set(self.already_started.get());
    }

    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGElement>() as &dyn VirtualMethods)
    }
}

impl SVGScriptElementMethods<crate::DomTypeHolder> for SVGScriptElement {
    fn Async(&self) -> bool {
        self.force_async.get()
            || self
                .upcast::<Element>()
                .has_attribute(&local_name!("async"))
    }

    fn SetAsync(&self, cx: &mut JSContext, value: bool) {
        self.force_async.set(false);
        self.upcast::<Element>()
            .set_bool_attribute(cx, &local_name!("async"), value);
    }

    make_bool_getter!(Defer, "defer");
    make_bool_setter!(SetDefer, "defer");

    fn Href(&self, cx: &mut JSContext) -> DomRoot<SVGAnimatedString> {
        self.href
            .or_init(|| SVGAnimatedString::new(cx, self.upcast()))
    }
    make_getter!(Type, "type");
    make_setter!(SetType, "type");
}
