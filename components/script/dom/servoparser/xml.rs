/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![cfg_attr(crown, expect(crown::unrooted_must_root))]

use std::cell::Cell;

use js::jsapi::JSTracer;
use markup5ever::{TokenizerResult, local_name, namespace_prefix, ns};
use script_bindings::trace::CustomTraceable;
use servo_url::ServoUrl;
use xml5ever::buffer_queue::BufferQueue;
use xml5ever::tokenizer::{ProcessResult, Token, TokenSink, XmlTokenizer};
use xml5ever::tree_builder::XmlTreeBuilder;

use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::html::htmlscriptelement::HTMLScriptElement;
use crate::dom::node::Node;
use crate::dom::servoparser::{ParsingAlgorithm, Sink};
use crate::dom::svg::svgscriptelement::SVGScriptElement;

struct XmlTokens(XmlTreeBuilder<Dom<Node>, Sink>);

#[expect(unsafe_code)]
unsafe impl CustomTraceable for XmlTokens {
    unsafe fn trace(&self, trc: *mut JSTracer) {
        // The builder owns all open element handles and the DOM sink.
        unsafe { CustomTraceable::trace(&self.0, trc) }
    }
}

impl TokenSink for XmlTokens {
    type Handle = Dom<Node>;

    fn process_token(&self, token: Token) -> ProcessResult<Self::Handle> {
        // The XML declaration is metadata, not a ProcessingInstruction node.
        if let Token::ProcessingInstruction(pi) = &token && &*pi.target == "xml" {
            return ProcessResult::Continue;
        }
        // xml5ever prepends each declaration, then drops them after binding
        // names. Reverse that prefix to preserve order among declarations.
        let Token::Tag(tag) = &token else {
            return self.0.process_token(token);
        };
        if tag.attrs.is_empty() {
            return self.0.process_token(token);
        }
        {
            let mut declarations = self.0.sink.xml_declarations.borrow_mut();
            for attr in tag.attrs.iter().rev() {
                if attr.name.prefix == Some(namespace_prefix!("xmlns")) ||
                    (attr.name.prefix.is_none() && attr.name.local == local_name!("xmlns"))
                {
                    let mut attr = attr.clone();
                    attr.name.ns = ns!(xmlns);
                    declarations.push(attr);
                }
            }
        }
        let result = self.0.process_token(token);
        self.0.sink.xml_declarations.borrow_mut().clear();
        result
    }

    fn end(&self) {
        self.0.end();
    }
}

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct Tokenizer {
    #[ignore_malloc_size_of = "Defined in xml5ever"]
    #[custom_trace]
    inner: XmlTokenizer<XmlTokens>,
}

impl Tokenizer {
    pub(crate) fn new(document: &Document, url: ServoUrl) -> Self {
        let sink = Sink {
            base_url: url,
            document: Dom::from_ref(document),
            current_line: Cell::new(1),
            script: Default::default(),
            svg_script_probe: super::html::SvgScriptProbe::new(),
            pending_svg_styles: None,
            xml_declarations: Default::default(),
            parsing_algorithm: ParsingAlgorithm::Normal,
            registry_state: Default::default(),
            custom_element_reaction_stack: document.custom_element_reaction_stack(),
        };

        let tb = XmlTreeBuilder::new(sink, Default::default());
        let tok = XmlTokenizer::new(XmlTokens(tb), Default::default());

        Tokenizer { inner: tok }
    }

    pub(crate) fn feed(&self, input: &BufferQueue) -> TokenizerResult<DomRoot<Element>> {
        loop {
            match self.inner.run(input) {
                TokenizerResult::Done => return TokenizerResult::Done,
                TokenizerResult::Script(handle) => {
                    // XML5ever yields every local name 'script', regardless of namespace.
                    if let Some(script) = handle.downcast::<Element>() &&
                        (script.is::<HTMLScriptElement>() || script.is::<SVGScriptElement>())
                    {
                        return TokenizerResult::Script(DomRoot::from_ref(script));
                    }
                },
                TokenizerResult::EncodingIndicator(encoding) => {
                    return TokenizerResult::EncodingIndicator(encoding);
                },
            }
        }
    }

    pub(crate) fn end(&self) {
        self.inner.end()
    }

    pub(crate) fn url(&self) -> &ServoUrl {
        &self.inner.sink.0.sink.base_url
    }

    pub(crate) fn get_current_line(&self) -> u32 {
        self.inner.sink.0.sink.current_line.get() as u32
    }
}
