/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashMap;
use std::ops::Range;

use dom_struct::dom_struct;
use html5ever::ns;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto_and_cx};
use xml5ever::serialize::TraversalScope;

use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::XMLSerializerBinding::XMLSerializerMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::characterdata::CharacterData;
use crate::dom::document::Document;
use crate::dom::documentfragment::DocumentFragment;
use crate::dom::documenttype::DocumentType;
use crate::dom::element::Element;
use crate::dom::html::htmltemplateelement::HTMLTemplateElement;
use crate::dom::node::Node;
use crate::dom::types::{CDATASection, Comment, ProcessingInstruction};
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct XMLSerializer {
    reflector_: Reflector,
    window: Dom<Window>,
}

impl XMLSerializer {
    fn new_inherited(window: &Window) -> XMLSerializer {
        XMLSerializer {
            reflector_: Reflector::new(),
            window: Dom::from_ref(window),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<XMLSerializer> {
        reflect_dom_object_with_proto_and_cx(
            Box::new(XMLSerializer::new_inherited(window)),
            window,
            proto,
            cx,
        )
    }
}

impl XMLSerializerMethods<crate::DomTypeHolder> for XMLSerializer {
    /// <https://w3c.github.io/DOM-Parsing/#dom-xmlserializer>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> Fallible<DomRoot<XMLSerializer>> {
        Ok(XMLSerializer::new(cx, window, proto))
    }

    /// <https://w3c.github.io/DOM-Parsing/#the-xmlserializer-interface>
    fn SerializeToString(&self, root: &Node) -> Fallible<DOMString> {
        serialize_xml(root, TraversalScope::IncludeNode)
    }
}

enum XmlCommand {
    Node(DomRoot<Node>),
    EndElement {
        name: Range<usize>,
        prefix_count: usize,
        default_namespace: String,
    },
}

/// XML serialization has its own traversal: HTML's traversal suppresses void
/// children and treats CDATA as text before an XML writer ever sees the nodes.
pub(crate) fn serialize_xml(root: &Node, scope: TraversalScope) -> Fallible<DOMString> {
    let mut serializer = XmlSerialization {
        output: String::new(),
        prefixes: vec![(ns!(xml).to_string(), "xml".to_owned())],
        default_namespace: String::new(),
        prefix_index: 1,
    };
    let mut stack = Vec::new();
    if scope == TraversalScope::IncludeNode {
        stack.push(XmlCommand::Node(DomRoot::from_ref(root)));
    } else if let Some(child) = first_xml_child(root) {
        stack.push(XmlCommand::Node(child));
    }

    while let Some(command) = stack.pop() {
        match command {
            XmlCommand::EndElement {
                name,
                prefix_count,
                default_namespace,
            } => {
                serializer.output.push_str("</");
                serializer.output.extend_from_within(name);
                serializer.output.push('>');
                serializer.prefixes.truncate(prefix_count);
                serializer.default_namespace = default_namespace;
            },
            XmlCommand::Node(node) => {
                // Keep one pending sibling per level, never all children of a wide tree.
                if !std::ptr::eq(&*node, root)
                    && let Some(next) = node.GetNextSibling()
                {
                    stack.push(XmlCommand::Node(next));
                }
                if let Some(element) = node.downcast::<Element>() {
                    let prefix_count = serializer.prefixes.len();
                    let default_namespace = serializer.default_namespace.clone();
                    let name = serializer.start_element(element);
                    let child = first_xml_child(&node);
                    if child.is_none() && (element.namespace() != &ns!(html) || element.is_void()) {
                        if element.namespace() == &ns!(html) {
                            serializer.output.push(' ');
                        }
                        serializer.output.push_str("/>");
                        serializer.prefixes.truncate(prefix_count);
                        serializer.default_namespace = default_namespace;
                    } else {
                        serializer.output.push('>');
                        stack.push(XmlCommand::EndElement {
                            name,
                            prefix_count,
                            default_namespace,
                        });
                        if let Some(child) = child {
                            stack.push(XmlCommand::Node(child));
                        }
                    }
                } else if node.is::<Document>() || node.is::<DocumentFragment>() {
                    if let Some(child) = node.GetFirstChild() {
                        stack.push(XmlCommand::Node(child));
                    }
                } else if let Some(data) = node.downcast::<CharacterData>() {
                    let data = data.data();
                    if node.is::<CDATASection>() {
                        serializer.output.push_str("<![CDATA[");
                        serializer.output.push_str(&data);
                        serializer.output.push_str("]]>");
                    } else if node.is::<Comment>() {
                        serializer.output.push_str("<!--");
                        serializer.output.push_str(&data);
                        serializer.output.push_str("-->");
                    } else if let Some(pi) = node.downcast::<ProcessingInstruction>() {
                        serializer.output.push_str("<?");
                        serializer.output.push_str(&pi.target().str());
                        serializer.output.push(' ');
                        serializer.output.push_str(&data);
                        serializer.output.push_str("?>");
                    } else {
                        write_xml_escaped(&mut serializer.output, &data, false);
                    }
                } else if let Some(doctype) = node.downcast::<DocumentType>() {
                    serializer.output.push_str("<!DOCTYPE ");
                    serializer.output.push_str(&doctype.name().str());
                    if !doctype.public_id().is_empty() {
                        serializer.output.push_str(" PUBLIC ");
                        write_xml_id(&mut serializer.output, &doctype.public_id().str());
                    } else if !doctype.system_id().is_empty() {
                        serializer.output.push_str(" SYSTEM");
                    }
                    if !doctype.system_id().is_empty() {
                        serializer.output.push(' ');
                        write_xml_id(&mut serializer.output, &doctype.system_id().str());
                    }
                    serializer.output.push('>');
                } else if !node.is::<crate::dom::attr::Attr>() {
                    return Err(Error::Type(
                        c"root must be a Node or an Attr object".to_owned(),
                    ));
                }
            },
        }
    }

    Ok(DOMString::from(serializer.output))
}

fn first_xml_child(node: &Node) -> Option<DomRoot<Node>> {
    if let Some(template) = node.downcast::<HTMLTemplateElement>() {
        template
            .existing_contents()?
            .upcast::<Node>()
            .GetFirstChild()
    } else {
        node.GetFirstChild()
    }
}

struct XmlSerialization {
    output: String,
    // Scoped history avoids copying all namespace bindings at every depth.
    // EndElement truncates it, so declarations cannot leak to siblings.
    prefixes: Vec<(String, String)>,
    default_namespace: String,
    prefix_index: usize,
}

impl XmlSerialization {
    fn preferred_prefix(&self, namespace: &str, preferred: Option<&str>) -> Option<String> {
        // XML namespace undeclarations never make a prefix usable for names.
        if namespace.is_empty() {
            return None;
        }
        let candidates = self.prefixes.iter().rev().filter(|(ns, prefix)| {
            ns == namespace && self.namespace_for_prefix(prefix) == Some(namespace)
        });
        if let Some(preferred) = preferred {
            if candidates.clone().any(|(_, prefix)| prefix == preferred) {
                return Some(preferred.to_owned());
            }
        }
        candidates.map(|(_, prefix)| prefix.clone()).next()
    }

    fn namespace_for_prefix(&self, prefix: &str) -> Option<&str> {
        self.prefixes
            .iter()
            .rev()
            .find_map(|(ns, candidate)| (candidate == prefix).then_some(ns.as_str()))
    }

    fn generate_prefix(&mut self) -> String {
        loop {
            let prefix = format!("ns{}", self.prefix_index);
            self.prefix_index += 1;
            if self.namespace_for_prefix(&prefix).is_none() {
                return prefix;
            }
        }
    }

    fn attribute(&mut self, name: &str, value: &str) {
        self.output.push(' ');
        self.output.push_str(name);
        self.output.push_str("=\"");
        write_xml_escaped(&mut self.output, value, true);
        self.output.push('"');
    }

    /// <https://w3c.github.io/DOM-Parsing/#xml-serializing-an-element-node>
    fn start_element(&mut self, element: &Element) -> Range<usize> {
        let attrs = element.attrs().borrow();
        let mut local_prefixes = HashMap::new();
        let mut local_default = None;
        // Namespace declarations can follow the attribute that needs them.
        for attr in attrs.iter() {
            if attr.namespace() != &ns!(xmlns) {
                continue;
            }
            let value = attr.value().to_string();
            if attr.prefix().is_none() {
                local_default = Some(value);
            } else if value != ns!(xml).as_ref() {
                let prefix = attr.local_name().to_string();
                if self.namespace_for_prefix(&prefix) != Some(value.as_str()) {
                    self.prefixes.push((value.clone(), prefix.clone()));
                    local_prefixes.insert(prefix, value);
                }
            }
        }

        let namespace: &str = element.namespace();
        let prefix = element.prefix();
        let prefix = prefix.as_ref().map(|prefix| &**prefix);
        let local: &str = element.local_name();
        let mut ignore_default = false;
        let mut declaration = None;
        self.output.push('<');
        let start = self.output.len();
        if self.default_namespace == namespace {
            ignore_default = local_default.is_some();
            if namespace == ns!(xml).as_ref() {
                self.output.push_str("xml:");
            }
        } else if let Some(candidate) = self.preferred_prefix(namespace, prefix) {
            self.output.push_str(&candidate);
            self.output.push(':');
            if let Some(default) = &local_default {
                if default != ns!(xml).as_ref() {
                    self.default_namespace.clone_from(default);
                }
            }
        } else if let Some(prefix) = prefix {
            let prefix = if local_prefixes.contains_key(prefix) {
                self.generate_prefix()
            } else {
                prefix.to_owned()
            };
            self.output.push_str(&prefix);
            self.output.push(':');
            declaration = Some(format!("xmlns:{prefix}"));
            self.prefixes.push((namespace.to_owned(), prefix));
            if let Some(default) = &local_default {
                self.default_namespace.clone_from(default);
            }
        } else {
            self.default_namespace = namespace.to_owned();
            if local_default.as_deref() != Some(namespace) {
                ignore_default = true;
                declaration = Some("xmlns".to_owned());
            }
        }
        self.output.push_str(local);
        let name = start..self.output.len();
        if let Some(declaration) = declaration {
            self.attribute(&declaration, namespace);
        }

        for attr in attrs.iter() {
            let namespace: &str = attr.namespace();
            let local: &str = attr.local_name();
            let prefix = attr.prefix().map(|prefix| &**prefix);
            let value = attr.value();
            if attr.namespace() == &ns!(xmlns) {
                if &**value == ns!(xml).as_ref()
                    || (prefix.is_none() && ignore_default)
                    || (prefix.is_some()
                        && local_prefixes.get(local).map(String::as_str) != Some(&**value)
                        && self.namespace_for_prefix(local) == Some(&**value))
                {
                    continue;
                }
                let name = if prefix.is_some() {
                    format!("xmlns:{local}")
                } else {
                    local.to_owned()
                };
                self.attribute(&name, &value);
            } else if namespace.is_empty() {
                // setAttribute("xmlns", ...) is not an XMLNS attribute, but
                // emitting it would still change the parsed element namespace.
                if local != "xmlns" {
                    self.attribute(local, &value);
                }
            } else {
                let candidate = self.preferred_prefix(namespace, prefix).unwrap_or_else(|| {
                    let candidate = prefix
                        .filter(|prefix| self.namespace_for_prefix(prefix).is_none())
                        .map(str::to_owned)
                        .unwrap_or_else(|| self.generate_prefix());
                    self.attribute(&format!("xmlns:{candidate}"), namespace);
                    self.prefixes
                        .push((namespace.to_owned(), candidate.clone()));
                    local_prefixes.insert(candidate.clone(), namespace.to_owned());
                    candidate
                });
                self.attribute(&format!("{candidate}:{local}"), &value);
            }
        }
        name
    }
}

fn write_xml_escaped(output: &mut String, value: &str, attribute: bool) {
    for c in value.chars() {
        match c {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' if attribute => output.push_str("&quot;"),
            '\t' if attribute => output.push_str("&#9;"),
            '\n' if attribute => output.push_str("&#xA;"),
            '\r' if attribute => output.push_str("&#xD;"),
            _ => output.push(c),
        }
    }
}

fn write_xml_id(output: &mut String, id: &str) {
    let quote = if id.contains('"') { '\'' } else { '"' };
    output.push(quote);
    output.push_str(id);
    output.push(quote);
}
