/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashSet;

use html5ever::{LocalName, Namespace, Prefix, QualName, local_name, namespace_prefix, ns};
use js::context::JSContext;
use xml::common::Position;
use xml::name::OwnedName;
use xml::namespace::{NS_XML_URI, NS_XMLNS_URI};
use xml::reader::XmlEvent;
use xml::{Encoding, ParserConfig};

use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::HTMLTemplateElementBinding::HTMLTemplateElementMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::documentfragment::DocumentFragment;
use crate::dom::documenttype::DocumentType;
use crate::dom::element::{CustomElementCreationMode, Element, ElementCreator};
use crate::dom::html::htmlscriptelement::HTMLScriptElement;
use crate::dom::html::htmltemplateelement::HTMLTemplateElement;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::Node;
use crate::dom::node::virtualmethods::vtable_for;

/// Parse under a temporary root so the reader accepts text and multiple siblings.
/// The nearest declaration wins and no nodes leave the inert document on error.
pub(crate) fn parse_xml_fragment(
    cx: &mut JSContext,
    context: &Element,
    markup: DOMString,
) -> Fallible<DomRoot<Element>> {
    let node = context.upcast::<Node>();
    let mut source = String::with_capacity(markup.len() + 32);
    source.push_str("<fragment");
    let mut bound = HashSet::new();
    let mut bind = |prefix: &str, uri: &str| {
        if !bound.insert(Prefix::from(prefix)) {
            return;
        }
        source.push_str(" xmlns");
        if !prefix.is_empty() {
            source.push(':');
            source.push_str(prefix);
        }
        source.push_str("=\"");
        source.push_str(&xml::escape::escape_str_attribute(uri));
        source.push('"');
    };
    for ancestor in node.inclusive_ancestors(ShadowIncluding::No) {
        let Some(element) = ancestor.downcast::<Element>() else {
            break;
        };
        if element.namespace() != &ns!() {
            bind(
                element.prefix().as_deref().unwrap_or(""),
                element.namespace(),
            );
        }
        for attr in element.attrs().borrow().iter() {
            if attr.namespace() == &ns!(xmlns) {
                let prefix = if attr.prefix().is_some() {
                    &**attr.local_name()
                } else {
                    ""
                };
                bind(prefix, &attr.value());
            }
        }
    }
    source.push('>');
    source.push_str(&markup.str());
    source.push_str("</fragment>");
    let document = node.owner_doc().clone_document(cx);
    parse(cx, &document, source.into()).map_err(|_| Error::Syntax(None))?;
    document.GetDocumentElement().ok_or(Error::Syntax(None))
}

fn qualified_name(name: OwnedName) -> QualName {
    QualName::new(
        name.prefix.map(Prefix::from),
        Namespace::from(name.namespace.unwrap_or_default()),
        LocalName::from(name.local_name),
    )
}

fn declare(cx: &mut JSContext, element: &Element, prefix: &str, uri: &str) -> Result<(), ()> {
    if uri == NS_XMLNS_URI || (uri == NS_XML_URI && prefix != "xml") {
        return Err(());
    }
    let name = if prefix.is_empty() {
        QualName::new(None, ns!(xmlns), local_name!("xmlns"))
    } else {
        QualName::new(Some(namespace_prefix!("xmlns")), ns!(xmlns), prefix.into())
    };
    element.set_attribute_from_parser(cx, name, uri.into());
    Ok(())
}

/// The reader exposes only the flattened namespace map. Recover explicit
/// declarations (including redundant ones) from the validated start tag.
/// Literal '<' is forbidden in XML attribute values, but '>' and '=' are legal.
fn source_attributes(mut tag: &str) -> impl Iterator<Item = (&str, &str)> {
    tag = tag.trim_start_matches(|c: char| !c.is_ascii_whitespace());
    std::iter::from_fn(move || {
        let (key, rest) = tag.split_once('=')?;
        let value = rest.trim_ascii_start();
        let quote = value.chars().next()?;
        let (raw, rest) = value.strip_prefix(quote)?.split_once(quote)?;
        tag = rest;
        Some((key.trim_ascii(), raw))
    })
}

/// XML 1.0 §3.3.3: a literal tab or line feed becomes a space; a character
/// reference to the same character keeps its value. The reader decodes both.
fn normalize_attribute(raw: &str, value: &mut String) {
    if !raw.contains(['\t', '\n']) {
        return;
    }
    if !raw.contains("&#") {
        *value = value.replace(['\t', '\n'], " ");
        return;
    }
    let mut source = raw.chars();
    let mut normalized = String::with_capacity(value.len());
    for ch in value.chars() {
        match source.next() {
            Some('&') => {
                // Numeric and predefined references expand to one scalar. Do not
                // guess offsets inside variable-length DTD replacements.
                let Some((reference, rest)) = source.as_str().split_once(';') else {
                    return;
                };
                if !reference.starts_with('#')
                    && !matches!(reference, "lt" | "gt" | "amp" | "quot" | "apos")
                {
                    return;
                }
                source = rest.chars();
                normalized.push(ch);
            },
            Some('\t' | '\n') => normalized.push(' '),
            _ => normalized.push(ch),
        }
    }
    *value = normalized;
}

/// DOMParser receives decoded text, not a byte stream. A declaration cannot
/// change its encoding. The reader expands bounded internal entities locally.
pub(super) fn parse(
    cx: &mut JSContext,
    document: &Document,
    mut input: DOMString,
) -> Result<(), ()> {
    input.normalize_newlines();
    let input = String::from(input);
    let mut reader = ParserConfig::new()
        .override_encoding(Some(Encoding::Utf8))
        .ignore_invalid_encoding_declarations(true)
        .allow_multiple_root_elements(false)
        .ignore_comments(false)
        .create_reader(input.as_bytes());
    let mut parent = DomRoot::from_ref(document.upcast::<Node>());
    loop {
        let child: DomRoot<Node> = match reader.next().map_err(|_| ())? {
            XmlEvent::StartDocument { .. } => continue,
            XmlEvent::EndDocument => return Ok(()),
            XmlEvent::Doctype { .. } => {
                let ids = reader.doctype_ids().ok_or(())?;
                DomRoot::upcast(DocumentType::new(
                    cx,
                    ids.name().into(),
                    ids.public_id().map(DOMString::from),
                    ids.system_id().map(DOMString::from),
                    document,
                ))
            },
            XmlEvent::StartElement {
                name,
                mut attributes,
                namespace,
            } => {
                let element = Element::create(
                    cx,
                    qualified_name(name),
                    None,
                    document,
                    ElementCreator::ParserCreated(reader.position().row + 1),
                    CustomElementCreationMode::Asynchronous,
                    None,
                );
                if let Some(script) = element.downcast::<HTMLScriptElement>() {
                    script.set_already_started(true);
                }
                let consumed = &input[..input.len() - reader.source().len()];
                if let Some(source) = consumed.strip_suffix('>') {
                    let (_, tag) = source.rsplit_once('<').ok_or(())?;
                    if tag.contains("xmlns") || tag.contains(['\t', '\n']) {
                        let mut seen = HashSet::new();
                        let mut ordinary = attributes.iter_mut();
                        for (name, raw) in source_attributes(tag) {
                            let prefix = if name == "xmlns" {
                                ""
                            } else if let Some(prefix) = name.strip_prefix("xmlns:") {
                                prefix
                            } else {
                                let attr = ordinary.next().ok_or(())?;
                                normalize_attribute(raw, &mut attr.value);
                                continue;
                            };
                            if !seen.insert(prefix) {
                                return Err(());
                            }
                            declare(cx, &element, prefix, namespace.get(prefix).ok_or(())?)?;
                        }
                    }
                } else {
                    // Markup expanded from an internal entity has no literal start tag here.
                    for (prefix, uri) in namespace.iter() {
                        if matches!(prefix, "xml" | "xmlns") {
                            continue;
                        }
                        let key = (!prefix.is_empty()).then(|| prefix.into());
                        if Node::locate_namespace(&parent, key).as_ref() != uri {
                            declare(cx, &element, prefix, uri)?;
                        }
                    }
                }
                for attr in attributes {
                    element.set_attribute_from_parser(
                        cx,
                        qualified_name(attr.name),
                        attr.value.into(),
                    );
                }
                DomRoot::upcast(element)
            },
            XmlEvent::EndElement { .. } => {
                vtable_for(&parent).pop(cx);
                parent = parent.GetParentNode().ok_or(())?;
                if let Some(fragment) = parent.downcast::<DocumentFragment>() {
                    parent = DomRoot::upcast(fragment.host().ok_or(())?);
                }
                continue;
            },
            XmlEvent::ProcessingInstruction { name, data } => DomRoot::upcast(
                document
                    .CreateProcessingInstruction(cx, name.into(), data.unwrap_or_default().into())
                    .map_err(|_| ())?,
            ),
            XmlEvent::Comment(text) => DomRoot::upcast(document.CreateComment(cx, text.into())),
            XmlEvent::CData(text) => DomRoot::upcast(
                document
                    .CreateCDATASection(cx, text.into())
                    .map_err(|_| ())?,
            ),
            XmlEvent::Whitespace(text) | XmlEvent::Characters(text) => {
                DomRoot::upcast(document.CreateTextNode(cx, text.into()))
            },
        };
        let contents = parent
            .downcast::<HTMLTemplateElement>()
            .map(|t| t.Content(cx));
        let target = contents
            .as_deref()
            .map(|fragment| fragment.upcast::<Node>())
            .unwrap_or(&parent);
        target.AppendChild(cx, &child).map_err(|_| ())?;
        if child.is::<Element>() {
            parent = child;
        }
    }
}
