/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::borrow::Cow;
use std::cell::Cell;

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::JSContext;
use js::rust::HandleObject;
use net_traits::request::ParserMetadata;
use style::str::HTML_SPACE_CHARACTERS;

use crate::dom::bindings::codegen::Bindings::SVGScriptElementBinding::SVGScriptElementMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::csp::{CspReporting, InlineCheckType};
use crate::dom::document::Document;
use crate::dom::element::{
    Element, ElementCreator, cors_settings_attribute_credential_mode, referrer_policy_for_element,
};
use crate::dom::event::eventtarget::EventTarget;
use crate::dom::globalscope::script_execution::ErrorReporting;
use crate::dom::html::htmlscriptelement::{SCRIPT_JS_MIMES, Script, ScriptResult};
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::svg::svgelement::SVGElement;
use crate::script_module::ScriptFetchOptions;
use crate::script_runtime::IntroductionType;

#[dom_struct]
pub(crate) struct SVGScriptElement {
    svgelement: SVGElement,
    parser_document: MutNullableDom<Document>,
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
                parser_document: MutNullableDom::new(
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
        if self.already_started.replace(true)
            || self.parser_document.get().as_deref() != Some(parser_document)
        {
            return;
        }

        let element = self.upcast::<Element>();
        // External SVG scripts are not supported yet. Even an empty reference
        // selects the external-script path, never the inline fallback.
        if element.has_attribute(&local_name!("href"))
            || element
                .get_attribute_string_value_with_namespace(&ns!(xlink), &local_name!("href"))
                .is_some()
        {
            return;
        }

        let node = self.upcast::<Node>();
        let text = node.child_text_content();
        if text.is_empty() || !node.is_connected() {
            return;
        }

        let type_attribute = element.get_string_attribute(&local_name!("type"));
        if !type_attribute.is_empty()
            && !SCRIPT_JS_MIMES.contains(
                &type_attribute
                    .to_ascii_lowercase()
                    .trim_matches(HTML_SPACE_CHARACTERS),
            )
        {
            return;
        }

        let doc = self.owner_document();
        if &*doc != parser_document || !doc.scripting_enabled() {
            return;
        }

        let global = doc.global();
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

        let cryptographic_nonce =
            if element.is_nonceable() || !element.has_attribute(&local_name!("nonce")) {
                element.nonce_value().trim().to_owned()
            } else {
                String::new()
            };
        let options = ScriptFetchOptions {
            cryptographic_nonce,
            integrity_metadata: element
                .get_attribute_string_value(&local_name!("integrity"))
                .unwrap_or_default(),
            parser_metadata: ParserMetadata::ParserInserted,
            referrer_policy: referrer_policy_for_element(element),
            credentials_mode: cors_settings_attribute_credential_mode(element),
            render_blocking: false,
        };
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

        if doc
            .get_current_parser()
            .is_some_and(|parser| parser.script_nesting_level() <= 1)
            && doc.has_a_stylesheet_that_is_blocking_scripts()
        {
            doc.set_pending_parsing_blocking_script(self.upcast::<Element>(), Some(result));
        } else {
            self.execute(cx, result);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#execute-the-script-element>
    pub(crate) fn execute(&self, cx: &mut JSContext, result: ScriptResult) {
        let Some(preparation_time_document) = self.parser_document.take() else {
            return;
        };
        let doc = self.owner_document();
        if *doc != *preparation_time_document || !doc.scripting_enabled() {
            return;
        }

        match result {
            Ok(Script::Classic(classic_script)) => {
                doc.run_classic_script_for_element(cx, self.upcast::<Element>(), classic_script);
            },
            Err(()) => {
                self.upcast::<EventTarget>().fire_event(cx, atom!("error"));
            },
            Ok(Script::Module(_) | Script::ImportMap(_)) => {},
        }
    }
}

impl VirtualMethods for SVGScriptElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGElement>() as &dyn VirtualMethods)
    }
}

impl SVGScriptElementMethods<crate::DomTypeHolder> for SVGScriptElement {
    make_getter!(Type, "type");
    make_setter!(SetType, "type");
}
