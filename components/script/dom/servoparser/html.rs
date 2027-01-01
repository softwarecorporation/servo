/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![cfg_attr(crown, expect(crown::unrooted_must_root))]

use std::cell::{Cell, RefCell};
use std::io;

use html5ever::buffer_queue::BufferQueue;
use html5ever::serialize::TraversalScope::IncludeNode;
use html5ever::serialize::{AttrRef, Serialize, Serializer, TraversalScope};
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{
    TagKind, Token, TokenSink, TokenSinkResult, Tokenizer as HtmlTokenizer, TokenizerOpts,
};
use html5ever::tree_builder::{
    QuirksMode as HTML5EverQuirksMode, Tracer, TreeBuilder, TreeBuilderOpts, TreeSink,
};
use html5ever::{ExpandedName, QualName, local_name, ns};
use js::jsapi::JSTracer;
use markup5ever::TokenizerResult;
use rustc_hash::FxHashSet;
use script_bindings::script_runtime::temp_cx;
use script_bindings::trace::CustomTraceable;
use servo_url::ServoUrl;
use style::attr::AttrValue;
use style::context::QuirksMode as StyleContextQuirksMode;
use xml5ever::LocalName;

use crate::dom::bindings::codegen::Bindings::HTMLTemplateElementBinding::HTMLTemplateElementMethods;
use crate::dom::bindings::codegen::Bindings::ShadowRootBinding::ShadowRootMode;
use crate::dom::bindings::codegen::GenericBindings::ShadowRootBinding::ShadowRoot_Binding::ShadowRootMethods;
use crate::dom::bindings::inheritance::{Castable, CharacterDataTypeId, NodeTypeId};
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::characterdata::CharacterData;
use crate::dom::document::Document;
use crate::dom::documentfragment::DocumentFragment;
use crate::dom::documenttype::DocumentType;
use crate::dom::element::Element;
use crate::dom::html::htmltemplateelement::HTMLTemplateElement;
use crate::dom::node::Node;
use crate::dom::processinginstruction::ProcessingInstruction;
use crate::dom::servoparser::{ParsingAlgorithm, Sink};
use crate::dom::shadowroot::ShadowRoot;

// html5ever 0.39 has two FIXME(#118) paths for SVG scripts. Keep the candidate
// in the traced sink until the builder has finished processing the token.
#[derive(JSTraceable, MallocSizeOf)]
pub(super) struct SvgScriptProbe<H: crate::JSTraceable> {
    #[no_trace]
    #[ignore_malloc_size_of = "TagKind has no heap allocations"]
    watching: Cell<Option<TagKind>>,
    candidate: RefCell<Option<H>>,
}

impl<H: Clone + crate::JSTraceable> SvgScriptProbe<H> {
    pub(super) fn new() -> Self {
        Self {
            watching: Cell::new(None),
            candidate: RefCell::new(None),
        }
    }

    pub(super) fn observe(&self, kind: TagKind, name: ExpandedName<'_>, node: &H) {
        if self.watching.get() == Some(kind)
            && *name.ns == ns!(svg)
            && *name.local == local_name!("script")
        {
            self.candidate.replace(Some(node.clone()));
        }
    }
}

pub(super) trait SvgScriptSink: TreeSink<Handle: crate::JSTraceable> {
    fn svg_script_probe(&self) -> &SvgScriptProbe<Self::Handle>;
}

impl SvgScriptSink for Sink {
    fn svg_script_probe(&self) -> &SvgScriptProbe<Dom<Node>> {
        &self.svg_script_probe
    }
}

pub(super) struct SvgScriptAdapter<S: TreeSink>(pub(super) TreeBuilder<S::Handle, S>);

#[expect(unsafe_code)]
unsafe impl CustomTraceable for SvgScriptAdapter<Sink> {
    unsafe fn trace(&self, trc: *mut JSTracer) {
        // The builder traces both its handles and the sink (including the probe).
        unsafe { CustomTraceable::trace(&self.0, trc) }
    }
}

impl<S: SvgScriptSink> TokenSink for SvgScriptAdapter<S> {
    type Handle = S::Handle;

    fn process_token(&self, token: Token, line: u64) -> TokenSinkResult<Self::Handle> {
        let tree = &self.0;
        let Token::TagToken(tag) = &token else {
            return tree.process_token(token, line);
        };
        if tag.name != local_name!("script")
            || (tag.kind == TagKind::StartTag && !tag.self_closing)
            || tree.is_fragment()
        {
            return tree.process_token(token, line);
        }

        let probe = tree.sink.svg_script_probe();
        probe.watching.set(Some(tag.kind));
        if tag.kind == TagKind::EndTag {
            // This query calls elem_name only on the adjusted current node.
            // Disarm before the end-tag algorithm searches ancestors.
            tree.adjusted_current_node_present_but_not_in_html_namespace();
            probe.watching.set(None);
        }
        let result = tree.process_token(token, line);
        probe.watching.set(None);
        match (result, probe.candidate.take()) {
            (TokenSinkResult::Continue, Some(node)) => TokenSinkResult::Script(node),
            (result, _) => result,
        }
    }

    fn end(&self) {
        self.0.end();
    }

    fn adjusted_current_node_present_but_not_in_html_namespace(&self) -> bool {
        self.0.adjusted_current_node_present_but_not_in_html_namespace()
    }
}

/// A line feed and the indentation after it always end up in one text node.
/// html5ever emits the line feed as a character token of its own, so the sink
/// would otherwise append the indentation to the new node in a second step.
/// Only a fragment is joined: it is built in an inert document that no observer
/// can reach, and every insertion mode treats whitespace tokens alike.
struct FragmentText<S> {
    enabled: bool,
    line_feed: Cell<Option<(u64, StrTendril)>>,
    inner: S,
}

impl<S: TokenSink> FragmentText<S> {
    fn joined(inner: S) -> Self {
        Self {
            enabled: true,
            line_feed: Cell::new(None),
            inner,
        }
    }

    fn separate(inner: S) -> Self {
        Self {
            enabled: false,
            line_feed: Cell::new(None),
            inner,
        }
    }

    fn flush(&self) {
        if let Some((line, feed)) = self.line_feed.take() {
            let _ = self.inner.process_token(Token::CharacterTokens(feed), line);
        }
    }
}

#[expect(unsafe_code)]
unsafe impl CustomTraceable for FragmentText<SvgScriptAdapter<Sink>> {
    unsafe fn trace(&self, trc: *mut JSTracer) {
        // A held line feed is plain text; the adapter traces the builder and its sink.
        unsafe { CustomTraceable::trace(&self.inner, trc) }
    }
}

impl<S: TokenSink> TokenSink for FragmentText<S> {
    type Handle = S::Handle;

    fn process_token(&self, token: Token, line: u64) -> TokenSinkResult<Self::Handle> {
        if self.enabled {
            if let Token::CharacterTokens(text) = &token {
                if let Some((held_line, mut feed)) = self.line_feed.take() {
                    if held_line == line && text.bytes().all(|b| b == b' ' || b == b'\t') {
                        feed.push_tendril(text);
                        return self
                            .inner
                            .process_token(Token::CharacterTokens(feed), held_line);
                    }
                    let held = Token::CharacterTokens(feed);
                    let _ = self.inner.process_token(held, held_line);
                }
                if &**text == "\n" {
                    self.line_feed.set(Some((line, text.clone())));
                    return TokenSinkResult::Continue;
                }
            } else {
                self.flush();
            }
        }
        self.inner.process_token(token, line)
    }

    fn end(&self) {
        self.flush();
        self.inner.end();
    }

    fn adjusted_current_node_present_but_not_in_html_namespace(&self) -> bool {
        self.flush();
        self.inner.adjusted_current_node_present_but_not_in_html_namespace()
    }
}

// html5ever truncates the stack for foreign end tags without calling TreeSink::pop,
// and never pushes self-closing tags. Of the handles retained by the builder, only
// the open stack can contain an SVG style created by this parser. Check it once
// per feed, before handing a script back to the caller, not once per style.
pub(super) fn take_closed_svg_styles<H: Clone, S: TreeSink<Handle = H>>(
    tree: &TreeBuilder<H, S>,
    pending: &mut Vec<H>,
    id: fn(&H) -> usize,
) -> Vec<H> {
    if pending.is_empty() {
        return Vec::new();
    }

    struct Retained<H> {
        id: fn(&H) -> usize,
        ids: RefCell<FxHashSet<usize>>,
    }
    impl<H> Tracer for Retained<H> {
        type Handle = H;

        fn trace_handle(&self, node: &H) {
            self.ids.borrow_mut().insert((self.id)(node));
        }
    }

    let retained = Retained {
        id,
        ids: Default::default(),
    };
    tree.trace_handles(&retained);
    let ids = retained.ids.into_inner();
    pending
        .extract_if(.., |node| !ids.contains(&id(node)))
        .collect()
}

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct Tokenizer {
    #[ignore_malloc_size_of = "Defined in html5ever"]
    #[custom_trace]
    inner: HtmlTokenizer<FragmentText<SvgScriptAdapter<Sink>>>,
}

impl Tokenizer {
    pub(crate) fn new(
        document: &Document,
        url: ServoUrl,
        fragment_context: Option<super::FragmentContext>,
        parsing_algorithm: ParsingAlgorithm,
    ) -> Self {
        let custom_element_reaction_stack = document.custom_element_reaction_stack();
        let sink = Sink {
            base_url: url,
            document: Dom::from_ref(document),
            current_line: Cell::new(1),
            script: Default::default(),
            svg_script_probe: SvgScriptProbe::new(),
            pending_svg_styles: Some(Default::default()),
            xml_declarations: Default::default(),
            parsing_algorithm,
            registry_state: Default::default(),
            custom_element_reaction_stack,
        };

        let quirks_mode = match document.quirks_mode() {
            StyleContextQuirksMode::Quirks => HTML5EverQuirksMode::Quirks,
            StyleContextQuirksMode::LimitedQuirks => HTML5EverQuirksMode::LimitedQuirks,
            StyleContextQuirksMode::NoQuirks => HTML5EverQuirksMode::NoQuirks,
        };

        let options = TreeBuilderOpts {
            scripting_enabled: document.scripting_enabled(),
            iframe_srcdoc: document.url().as_str() == "about:srcdoc",
            quirks_mode,
            ..Default::default()
        };

        let inner = if let Some(fragment_context) = fragment_context {
            let tree_builder = TreeBuilder::new_for_fragment(
                sink,
                Dom::from_ref(fragment_context.context_elem),
                fragment_context.form_elem.map(Dom::from_ref),
                options,
            );

            let tokenizer_options = TokenizerOpts {
                initial_state: Some(tree_builder.tokenizer_state_for_context_elem(
                    fragment_context.context_element_allows_scripting,
                )),
                ..Default::default()
            };

            HtmlTokenizer::new(
                FragmentText::joined(SvgScriptAdapter(tree_builder)),
                tokenizer_options,
            )
        } else {
            HtmlTokenizer::new(
                FragmentText::separate(SvgScriptAdapter(TreeBuilder::new(sink, options))),
                Default::default(),
            )
        };

        Tokenizer { inner }
    }

    pub(crate) fn feed(&self, input: &BufferQueue) -> TokenizerResult<DomRoot<Element>> {
        let result = match self.inner.feed(input) {
            TokenizerResult::Done => TokenizerResult::Done,
            TokenizerResult::Script(script) => {
                TokenizerResult::Script(DomRoot::from_ref(script.downcast().unwrap()))
            },
            TokenizerResult::EncodingIndicator(encoding) => {
                TokenizerResult::EncodingIndicator(encoding)
            },
        };
        self.finish_svg_styles();
        result
    }

    pub(crate) fn end(&self) {
        self.inner.end();
        self.finish_svg_styles();
    }

    fn finish_svg_styles(&self) {
        let tree = &self.inner.sink.inner.0;
        let Some(pending) = &tree.sink.pending_svg_styles else {
            return;
        };
        let closed = take_closed_svg_styles(tree, &mut pending.borrow_mut(), |node| {
            node.as_ptr() as usize
        });
        // Root the batch before pop can run script. Root in reverse so processing
        // siblings in source order removes each root from the end of the root list.
        let mut roots: Vec<_> = closed.iter().rev().map(Dom::as_rooted).collect();
        while let Some(node) = roots.pop() {
            tree.sink.pop(&Dom::from_ref(&node));
        }
    }

    pub(crate) fn url(&self) -> &ServoUrl {
        &self.inner.sink.inner.0.sink.base_url
    }

    pub(crate) fn set_plaintext_state(&self) {
        self.inner.set_plaintext_state();
    }

    pub(crate) fn get_current_line(&self) -> u32 {
        self.inner.sink.inner.0.sink.current_line.get() as u32
    }
}

/// <https://html.spec.whatwg.org/multipage/#html-fragment-serialisation-algorithm>
fn start_element<S: Serializer>(element: &Element, serializer: &mut S) -> io::Result<()> {
    let name = QualName::new(
        None,
        element.namespace().clone(),
        element.local_name().clone(),
    );

    let mut attributes = vec![];

    // The "is" value of an element is treated as if it was an attribute and it is serialized before all
    // other attributes. If the element already has an "is" attribute then the "is" value is ignored.
    if !element.has_attribute(&LocalName::from("is")) &&
        let Some(is_value) = element.get_is()
    {
        let qualified_name = QualName::new(None, ns!(), LocalName::from("is"));

        attributes.push((qualified_name, AttrValue::String(is_value.to_string())));
    }

    // Collect all the "normal" attributes
    attributes.extend(element.attrs().borrow().iter().map(|attr| {
        // html5ever supplies canonical prefixes only for these three namespaces.
        let qname = match *attr.namespace() {
            ns!(xml) | ns!(xmlns) | ns!(xlink) => {
                QualName::new(None, attr.namespace().clone(), attr.local_name().clone())
            },
            _ => QualName::new(None, ns!(), attr.name().clone()),
        };
        let value = attr.value().clone();
        (qname, value)
    }));

    let attr_refs = attributes.iter().map(|(qname, value)| {
        let ar: AttrRef = (qname, &**value);
        ar
    });
    serializer.start_elem(name, attr_refs)?;
    Ok(())
}

enum SerializationCommand {
    OpenElement(DomRoot<Element>),
    CloseElement(QualName),
    SerializeNonelement(DomRoot<Node>),
    SerializeShadowRoot(DomRoot<ShadowRoot>),
}

struct SerializationIterator {
    stack: Vec<SerializationCommand>,

    /// Whether or not shadow roots should be serialized
    serialize_shadow_roots: bool,

    /// List of shadow root objects that should be serialized
    shadow_roots: Vec<DomRoot<ShadowRoot>>,
}

enum SerializationChildrenIterator<C, S> {
    None,
    Children(C),
    ShadowContents(S),
}

impl SerializationIterator {
    fn new(
        cx: &mut js::context::JSContext,
        node: &Node,
        skip_first: bool,
        serialize_shadow_roots: bool,
        shadow_roots: Vec<DomRoot<ShadowRoot>>,
    ) -> SerializationIterator {
        let mut ret = SerializationIterator {
            stack: vec![],
            serialize_shadow_roots,
            shadow_roots,
        };
        if skip_first || node.is::<DocumentFragment>() || node.is::<Document>() {
            ret.handle_node_contents(cx, node);
        } else {
            ret.push_node(node);
        }
        ret
    }

    fn handle_node_contents(&mut self, cx: &mut js::context::JSContext, node: &Node) {
        if node.downcast::<Element>().is_some_and(Element::is_void) {
            return;
        }

        if let Some(template_element) = node.downcast::<HTMLTemplateElement>() {
            for child in template_element.Content(cx).upcast::<Node>().rev_children() {
                self.push_node(&child);
            }
        } else {
            for child in node.rev_children() {
                self.push_node(&child);
            }
        }

        if let Some(shadow_root) = node.downcast::<Element>().and_then(Element::shadow_root) {
            let should_be_serialized = (self.serialize_shadow_roots && shadow_root.Serializable()) ||
                self.shadow_roots.contains(&shadow_root);
            if !shadow_root.is_user_agent_widget() && should_be_serialized {
                self.stack
                    .push(SerializationCommand::SerializeShadowRoot(shadow_root));
            }
        }
    }

    fn push_node(&mut self, node: &Node) {
        let Some(element) = node.downcast::<Element>() else {
            self.stack.push(SerializationCommand::SerializeNonelement(
                DomRoot::from_ref(node),
            ));
            return;
        };

        self.stack
            .push(SerializationCommand::OpenElement(DomRoot::from_ref(
                element,
            )));
    }
}

impl Iterator for SerializationIterator {
    type Item = SerializationCommand;

    #[expect(unsafe_code)]
    fn next(&mut self) -> Option<SerializationCommand> {
        // TODO: https://github.com/servo/servo/issues/42839
        let mut cx = unsafe { temp_cx() };
        let cx = &mut cx;
        let res = self.stack.pop()?;

        match &res {
            SerializationCommand::OpenElement(element) => {
                let name = QualName::new(
                    None,
                    element.namespace().clone(),
                    element.local_name().clone(),
                );
                self.stack.push(SerializationCommand::CloseElement(name));
                self.handle_node_contents(cx, element.upcast());
            },
            SerializationCommand::SerializeShadowRoot(shadow_root) => {
                self.stack
                    .push(SerializationCommand::CloseElement(QualName::new(
                        None,
                        ns!(),
                        local_name!("template"),
                    )));
                self.handle_node_contents(cx, shadow_root.upcast());
            },
            _ => {},
        }

        Some(res)
    }
}

/// <https://html.spec.whatwg.org/multipage/#html-fragment-serialisation-algorithm>
pub(crate) fn serialize_html_fragment<S: Serializer>(
    cx: &mut js::context::JSContext,
    node: &Node,
    serializer: &mut S,
    traversal_scope: TraversalScope,
    serialize_shadow_roots: bool,
    shadow_roots: Vec<DomRoot<ShadowRoot>>,
    mut write_data: impl FnMut(&mut S, &CharacterData) -> io::Result<bool>,
) -> io::Result<()> {
    let iter = SerializationIterator::new(
        cx,
        node,
        traversal_scope != IncludeNode,
        serialize_shadow_roots,
        shadow_roots,
    );

    for cmd in iter {
        match cmd {
            SerializationCommand::OpenElement(n) => {
                start_element(&n, serializer)?;
            },
            SerializationCommand::CloseElement(name) => {
                serializer.end_elem(name)?;
            },
            SerializationCommand::SerializeNonelement(n) => match n.type_id() {
                NodeTypeId::DocumentType => {
                    let doctype = n.downcast::<DocumentType>().unwrap();
                    serializer.write_doctype(&doctype.name().str())?;
                },

                NodeTypeId::CharacterData(_) if write_data(serializer, n.downcast().unwrap())? => {},
                NodeTypeId::CharacterData(CharacterDataTypeId::Text(_)) => {
                    let cdata = n.downcast::<CharacterData>().unwrap();
                    serializer.write_text(&cdata.data())?;
                },

                NodeTypeId::CharacterData(CharacterDataTypeId::Comment) => {
                    let cdata = n.downcast::<CharacterData>().unwrap();
                    serializer.write_comment(&cdata.data())?;
                },

                NodeTypeId::CharacterData(CharacterDataTypeId::ProcessingInstruction) => {
                    let pi = n.downcast::<ProcessingInstruction>().unwrap();
                    let data = pi.upcast::<CharacterData>().data();
                    serializer.write_processing_instruction(&pi.target().str(), &data)?;
                },

                NodeTypeId::DocumentFragment(_) | NodeTypeId::Attr => {},

                NodeTypeId::Document(_) => panic!("Can't serialize Document node itself"),
                NodeTypeId::Element(_) => panic!("Element shouldn't appear here"),
            },
            SerializationCommand::SerializeShadowRoot(shadow_root) => {
                // Shadow roots are serialized as template elements with a fixed set of
                // attributes. Because these template elements don't actually exist in the DOM
                // we have to make up a vector of attributes ourselves.
                let mut attributes = vec![];
                let mut push_attribute = |name, value| {
                    let qualified_name = QualName::new(None, ns!(), LocalName::from(name));
                    attributes.push((qualified_name, value))
                };

                let mode = if shadow_root.Mode() == ShadowRootMode::Open {
                    "open"
                } else {
                    "closed"
                };
                push_attribute("shadowrootmode", mode);

                if shadow_root.DelegatesFocus() {
                    push_attribute("shadowrootdelegatesfocus", "");
                }

                if shadow_root.Serializable() {
                    push_attribute("shadowrootserializable", "");
                }

                if shadow_root.Clonable() {
                    push_attribute("shadowrootclonable", "");
                }

                // Only omit the boundary when both registries are null or both global.
                let registry = shadow_root.custom_element_registry();
                let document_registry = shadow_root
                    .upcast::<Node>()
                    .owner_doc()
                    .custom_element_registry();
                if registry.is_some() != document_registry.is_some() ||
                    registry.is_some_and(|r| r.is_scoped()) ||
                    document_registry.is_some_and(|r| r.is_scoped())
                {
                    push_attribute("shadowrootcustomelementregistry", "");
                }

                let name = QualName::new(None, ns!(), local_name!("template"));
                serializer.start_elem(name, attributes.iter().map(|(a, b)| (a, *b)))?;
            },
        }
    }

    Ok(())
}

pub(crate) struct HtmlSerialize<'a> {
    node: &'a Node,
}

impl<'a> HtmlSerialize<'a> {
    pub(crate) fn new(node: &'a Node) -> HtmlSerialize<'a> {
        HtmlSerialize { node }
    }
}

impl Serialize for HtmlSerialize<'_> {
    #[expect(unsafe_code)]
    fn serialize<S>(&self, serializer: &mut S, traversal_scope: TraversalScope) -> io::Result<()>
    where
        S: Serializer,
    {
        // TODO: https://github.com/servo/servo/issues/42839
        let mut cx = unsafe { temp_cx() };
        let cx = &mut cx;
        serialize_html_fragment(cx, self.node, serializer, traversal_scope, false, vec![], |_, _| Ok(false))
    }
}
