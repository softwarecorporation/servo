/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::LazyLock;

use dom_struct::dom_struct;
use html5ever::local_name;
use js::context::JSContext;
use script_bindings::reflector::Reflector;
use servo_arc::Arc;
use servo_url::ServoUrl;
use style::attr::AttrValue;
use style::custom_properties::Name;
use style::properties::{
    Importance, LonghandId, PropertyDeclarationBlock, PropertyId, ShorthandId,
    SourcePropertyDeclaration, parse_one_declaration_into, parse_style_attribute,
};
use style::selector_parser::PseudoElement;
use style::shared_lock::Locked;
use style::stylesheets::{CssRuleType, Origin, StylesheetInDocument, UrlExtraData};
use style_traits::ParsingMode;

use super::cssfontfacerule::CSSFontFaceRule;
use super::cssrule::CSSRule;
use crate::dom::bindings::codegen::Bindings::CSSStyleDeclarationBinding::CSSStyleDeclarationMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::element::Element;
use crate::dom::html::htmlselectelement::HTMLSelectElement;
use crate::dom::node::{Node, NodeFlags, NodeTraits};
use crate::dom::window::{LayoutValue, Window};

// http://dev.w3.org/csswg/cssom/#the-cssstyledeclaration-interface
#[dom_struct]
pub(crate) struct CSSStyleDeclaration {
    reflector_: Reflector,
    owner: CSSStyleOwner,
    readonly: bool,
    #[no_trace]
    pseudo: Option<PseudoElement>,
    #[no_trace]
    custom_names: RefCell<Option<Box<LayoutValue<Vec<Name>>>>>,
    flat_tree_version: RefCell<Option<LayoutValue<u64>>>,
}

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) enum CSSStyleOwner {
    /// Used when calling `getComputedStyle()` with an invalid pseudo-element selector.
    /// See <https://drafts.csswg.org/cssom/#dom-window-getcomputedstyle>
    Null,
    Element(Dom<Element>),
    FontFace(Dom<CSSFontFaceRule>),
    CSSRule(
        Dom<CSSRule>,
        #[ignore_malloc_size_of = "Stylo"]
        #[no_trace]
        RefCell<Arc<Locked<PropertyDeclarationBlock>>>,
    ),
}

impl Element {
    pub(crate) fn commit_declarations(&self, cx: &mut JSContext, declarations: Vec<style::properties::PropertyDeclaration>) {
        if declarations.is_empty() {
            return;
        }
        CSSStyleOwner::Element(Dom::from_ref(self)).mutate_associated_block(cx, |block, changed| {
            *changed = false;
            for declaration in declarations {
                let mut source = SourcePropertyDeclaration::with_one(declaration);
                let mut updates = Default::default();
                if block.prepare_for_update(&source, Importance::Normal, &mut updates) {
                    block.update(source.drain(), Importance::Normal, &mut updates);
                    *changed = true;
                }
            }
        });
    }

    /// Resize a UA shadow fill without reparsing its background and height.
    pub(crate) fn set_fill_width(&self, cx: &mut JSContext, fraction: f64) {
        use style::properties::PropertyDeclaration;
        use style::values::generics::NonNegative;
        use style::values::specified::{LengthPercentage, NoCalcPercentage, Size};

        let width = Size::LengthPercentage(NonNegative(LengthPercentage::Percentage(
            NoCalcPercentage::new(fraction as f32),
        )));
        CSSStyleOwner::Element(Dom::from_ref(self)).mutate_associated_block(cx, |block, changed| {
            *changed = block.push(PropertyDeclaration::Width(width), Importance::Normal);
        });
    }
}

impl CSSStyleOwner {
    // Mutate the declaration block associated to this style owner, and
    // optionally indicate if it has changed (assumed to be true).
    fn mutate_associated_block<F, R>(&self, cx: &mut JSContext, f: F) -> R
    where
        F: FnOnce(&mut PropertyDeclarationBlock, &mut bool) -> R,
    {
        // TODO(emilio): This has some duplication just to avoid dummy clones.
        //
        // This is somewhat complex but the complexity is encapsulated.
        let mut changed = true;
        match *self {
            CSSStyleOwner::FontFace(_) => unreachable!("Font descriptors have no property block"),
            CSSStyleOwner::Null => unreachable!(
                "CSSStyleDeclaration should always be read-only when CSSStyleOwner is Null"
            ),
            CSSStyleOwner::Element(ref element) => {
                let document = element.owner_document();
                let shared_lock = document.style_shared_author_lock();
                let mut attribute_pdb = element.style_attribute().borrow_mut().take();

                // When there are mutation observers, the old PDB and the new PDB need to
                // co-exist so that both attribute values can be serialized and sent to
                // the observer. In that case, first clone the block and mutate that instead
                // of mutating the existing one.
                if element.needs_preserved_style_attribute_after_change() {
                    attribute_pdb = attribute_pdb.map(|attribute_pdb| {
                        let new_pdb = attribute_pdb.read_with(&shared_lock.read()).clone();
                        Arc::new(shared_lock.wrap(new_pdb))
                    });
                }

                let (attribute_pdb, result) = if let Some(attribute_pdb) = attribute_pdb {
                    let mut guard = shared_lock.write();
                    let writable_pdb = attribute_pdb.write_with(&mut guard);
                    let result = f(writable_pdb, &mut changed);
                    (attribute_pdb, result)
                } else {
                    let mut new_pdb = PropertyDeclarationBlock::new();
                    let result = f(&mut new_pdb, &mut changed);

                    changed = !new_pdb.declarations().is_empty();
                    if !changed {
                        return result;
                    }

                    (Arc::new(shared_lock.wrap(new_pdb)), result)
                };

                // If nothing changed, replace the unchanged PDB in the attribute and just
                // return. Note that there's no need to remove the attribute here if the
                // declaration block is empty (see
                // https://github.com/whatwg/html/issues/2306).
                if !changed {
                    *element.style_attribute().borrow_mut() = Some(attribute_pdb);
                    return result;
                }

                element.set_attribute(
                    cx,
                    &local_name!("style"),
                    AttrValue::from_declaration(attribute_pdb, shared_lock.clone()),
                );
                result
            },
            CSSStyleOwner::CSSRule(ref rule, ref pdb) => {
                rule.parent_stylesheet().will_modify(cx);
                let result = {
                    let mut guard = rule.shared_lock().write();
                    f(&mut *pdb.borrow().write_with(&mut guard), &mut changed)
                };
                if changed {
                    rule.parent_stylesheet().notify_invalidations();
                }
                result
            },
        }
    }

    fn with_block<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&PropertyDeclarationBlock) -> R,
    {
        match *self {
            CSSStyleOwner::FontFace(_) => unreachable!("Font descriptors have no property block"),
            CSSStyleOwner::Null => {
                unreachable!("Should never call with_block for CSStyleOwner::Null")
            },
            CSSStyleOwner::Element(ref el) => match *el.style_attribute().borrow() {
                Some(ref pdb) => {
                    let document = el.owner_document();
                    let guard = document.style_shared_author_lock().read();
                    f(pdb.read_with(&guard))
                },
                None => {
                    let pdb = PropertyDeclarationBlock::new();
                    f(&pdb)
                },
            },
            CSSStyleOwner::CSSRule(ref rule, ref pdb) => {
                let guard = rule.shared_lock().read();
                f(pdb.borrow().read_with(&guard))
            },
        }
    }

    fn window(&self) -> DomRoot<Window> {
        match *self {
            CSSStyleOwner::Null => {
                unreachable!("Should never try to access window of CSStyleOwner::Null")
            },
            CSSStyleOwner::Element(ref el) => el.owner_window(),
            CSSStyleOwner::FontFace(ref rule) => DomRoot::from_ref(rule.global().as_window()),
            CSSStyleOwner::CSSRule(ref rule, _) => DomRoot::from_ref(rule.global().as_window()),
        }
    }

    fn base_url(&self) -> ServoUrl {
        let rule: &CSSRule = match *self {
            CSSStyleOwner::Null => {
                unreachable!("Should never try to access base URL of CSStyleOwner::Null")
            },
            CSSStyleOwner::Element(ref el) => return el.owner_document().base_url(),
            CSSStyleOwner::FontFace(ref rule) => rule.upcast(),
            CSSStyleOwner::CSSRule(ref rule, _) => rule,
        };
        let guard = rule.shared_lock().read();
        ServoUrl::from(
            rule.parent_stylesheet()
                .style_stylesheet()
                .contents(&guard)
                .url_data
                .0
                .clone(),
        )
    }
}

#[derive(MallocSizeOf, PartialEq)]
pub(crate) enum CSSModificationAccess {
    ReadWrite,
    Readonly,
}

fn remove_property(decls: &mut PropertyDeclarationBlock, id: &PropertyId) -> bool {
    let first_declaration = decls.first_declaration_to_remove(id);
    let first_declaration = match first_declaration {
        Some(i) => i,
        None => return false,
    };
    decls.remove_property(id, first_declaration);
    true
}

impl CSSStyleDeclaration {
    #[cfg_attr(crown, expect(crown::unrooted_must_root))]
    pub(crate) fn new_inherited(
        owner: CSSStyleOwner,
        pseudo: Option<PseudoElement>,
        modification_access: CSSModificationAccess,
    ) -> CSSStyleDeclaration {
        // If creating a CSSStyleDeclaration with CSSSStyleOwner::Null, this should always
        // be in read-only mode.
        assert!(
            !matches!(owner, CSSStyleOwner::Null) ||
                modification_access == CSSModificationAccess::Readonly
        );

        CSSStyleDeclaration {
            reflector_: Reflector::new(),
            owner,
            readonly: modification_access == CSSModificationAccess::Readonly,
            pseudo,
            custom_names: RefCell::default(),
            flat_tree_version: RefCell::default(),
        }
    }

    pub(crate) fn update_property_declaration_block(
        &self,
        pdb: &Arc<Locked<PropertyDeclarationBlock>>,
    ) {
        if let CSSStyleOwner::CSSRule(_, pdb_cell) = &self.owner {
            *pdb_cell.borrow_mut() = pdb.clone();
        } else {
            panic!("update_rule called on CSSStyleDeclaration with a Element owner");
        }
    }

    /// Step 5 of <https://drafts.csswg.org/cssom/#dom-window-getcomputedstyle>.
    fn computed_element(&self) -> Option<&Element> {
        let CSSStyleOwner::Element(element) = &self.owner else {
            return None;
        };
        let node = element.upcast::<Node>();
        if !node.is_connected() {
            return None;
        }
        let document = node.owner_doc();
        let context = document.browsing_context()?;
        if document.has_shadow_roots() {
            // Hidden slot fallback can retain style data after layout. Reuse only a
            // successful walk in this window, before any DOM or assignment change.
            let version = document.upcast::<Node>().inclusive_descendants_version();
            let window = document.window();
            let mut cached = self.flat_tree_version.borrow_mut();
            if cached.as_ref().and_then(|entry| entry.get_for_window(window)) != Some(&version) {
                // The native select paints a label instead of slotting its options.
                // Resolve their styles without boxes, still checking every outer host.
                if !node.is_in_flat_tree_including(|host| host.is::<HTMLSelectElement>()) {
                    return None;
                }
                *cached = Some(window.cache_layout_value(version));
            }
        }
        if let Some(frame) = context.frame_element() {
            // Flush before checking the frame's box or reusing cached custom property names.
            document.window().sync_iframe_viewport_for_style();
            if !frame.has_css_layout_box() {
                return None;
            }
        }
        Some(element)
    }

    fn with_custom_names<T>(&self, element: &Element, read: impl FnOnce(&[Name]) -> T) -> T {
        let node = element.upcast::<Node>();
        let document = node.owner_doc();
        let window = document.window();
        if let Some(names) = self
            .custom_names
            .borrow()
            .as_ref()
            .and_then(|entry| entry.get_for_window(window)) &&
            !document.restyle_reason().needs_restyle()
        {
            return read(names);
        }
        let style = window.computed_style_query(node.to_trusted_node_address(), self.pseudo);
        let mut cache = self.custom_names.borrow_mut();
        let Some(style) = style else {
            *cache = None;
            return read(&[]);
        };
        let properties = style.custom_properties();
        // Shared maps visit descendants first. Even an invalid override hides its ancestor.
        let mut seen = HashSet::new();
        let names = properties
            .inherited
            .iter()
            .chain(properties.non_inherited.iter())
            .filter_map(move |(name, value)| (seen.insert(name) && value.is_some()).then_some(name))
            .cloned()
            .collect::<Vec<_>>();
        let result = read(&names);
        *cache = Some(Box::new(window.cache_layout_value(names)));
        result
    }

    fn get_computed_style(&self, property: PropertyId) -> DOMString {
        let Some(element) = self.computed_element() else {
            return DOMString::new();
        };
        let node = element.upcast::<Node>();
        node.owner_window().resolved_style_query(
            node.to_trusted_node_address(),
            self.pseudo,
            property,
        )
    }

    pub(super) fn get_property_value(&self, id: PropertyId) -> DOMString {
        if let CSSStyleOwner::FontFace(rule) = &self.owner {
            return match id {
                PropertyId::NonCustom(id) => rule.descriptor_value(id.name()),
                PropertyId::Custom(_) => DOMString::new(),
            };
        }
        if matches!(self.owner, CSSStyleOwner::Null) {
            return DOMString::new();
        }

        if self.readonly {
            // Readonly style declarations are used for getComputedStyle.
            return self.get_computed_style(id);
        }

        let mut string = String::new();

        self.owner.with_block(|pdb| {
            pdb.property_value_to_css(&id, &mut string).unwrap();
        });

        DOMString::from(string)
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssstyledeclaration-setproperty>
    pub(super) fn set_property(
        &self,
        cx: &mut JSContext,
        id: PropertyId,
        value: DOMString,
        priority: DOMString,
    ) -> ErrorResult {
        self.set_property_inner(cx, PotentiallyParsedPropertyId::Parsed(id), value, priority)
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssstyledeclaration-setproperty>
    ///
    /// This function receives a `PotentiallyParsedPropertyId` instead of a `DOMString` in case
    /// the caller already has a parsed property ID.
    fn set_property_inner(
        &self,
        cx: &mut JSContext,
        id: PotentiallyParsedPropertyId,
        value: DOMString,
        priority: DOMString,
    ) -> ErrorResult {
        // Step 1. If the readonly flag is set, then throw a NoModificationAllowedError exception.
        if self.readonly {
            return Err(Error::NoModificationAllowed(None));
        }

        if let CSSStyleOwner::FontFace(rule) = &self.owner {
            if priority.is_empty() || value.is_empty() {
                match id {
                    PotentiallyParsedPropertyId::Parsed(PropertyId::NonCustom(id)) => {
                        rule.set_descriptors(cx, Some(id.name()), &value.str());
                    },
                    PotentiallyParsedPropertyId::NotParsed(name) => {
                        rule.set_descriptors(cx, Some(&name.str()), &value.str());
                    },
                    PotentiallyParsedPropertyId::Parsed(PropertyId::Custom(_)) => {},
                }
            }
            return Ok(());
        }

        let id = match id {
            PotentiallyParsedPropertyId::Parsed(id) => {
                if !id.enabled_for_all_content() {
                    return Ok(());
                }

                id
            },
            PotentiallyParsedPropertyId::NotParsed(unparsed) => {
                match PropertyId::parse_enabled_for_all_content(&unparsed.str()) {
                    Ok(id) => id,
                    Err(..) => return Ok(()),
                }
            },
        };
        let base_url = UrlExtraData(self.owner.base_url().get_arc());
        self.owner.mutate_associated_block(cx, |pdb, changed| {
            // Step 3. If value is the empty string, invoke removeProperty()
            // with property as argument and return.
            if value.is_empty() {
                *changed = remove_property(pdb, &id);
                return Ok(());
            }

            // Step 4. If priority is not the empty string and is not an ASCII case-insensitive
            // match for the string "important", then return.
            let importance = match &*priority.str() {
                "" => Importance::Normal,
                p if p.eq_ignore_ascii_case("important") => Importance::Important,
                _ => {
                    *changed = false;
                    return Ok(());
                },
            };

            // Step 5
            let window = self.owner.window();
            let quirks_mode = window.Document().quirks_mode();
            let mut declarations = SourcePropertyDeclaration::default();
            let result = parse_one_declaration_into(
                &mut declarations,
                id,
                &value.str(),
                Origin::Author,
                &base_url,
                Some(window.css_error_reporter()),
                ParsingMode::DEFAULT,
                quirks_mode,
                CssRuleType::Style,
            );

            // Step 6
            match result {
                Ok(()) => {},
                Err(_) => {
                    *changed = false;
                    return Ok(());
                },
            }

            let mut updates = Default::default();
            *changed = pdb.prepare_for_update(&declarations, importance, &mut updates);

            if !*changed {
                return Ok(());
            }

            // Step 7
            // Step 8
            pdb.update(declarations.drain(), importance, &mut updates);

            Ok(())
        })
    }
}

pub(crate) static ENABLED_LONGHAND_PROPERTIES: LazyLock<Vec<LonghandId>> = LazyLock::new(|| {
    // The 'all' shorthand contains all the enabled longhands with 2 exceptions:
    // 'direction' and 'unicode-bidi', so these must be added afterward.
    let mut enabled_longhands: Vec<LonghandId> = ShorthandId::All.longhands().collect();
    if PropertyId::NonCustom(LonghandId::Direction.into()).enabled_for_all_content() {
        enabled_longhands.push(LonghandId::Direction);
    }
    if PropertyId::NonCustom(LonghandId::UnicodeBidi.into()).enabled_for_all_content() {
        enabled_longhands.push(LonghandId::UnicodeBidi);
    }

    // Sort lexicographically, but with vendor-prefixed properties after standard ones.
    enabled_longhands.sort_unstable_by(|a, b| {
        let a = a.name();
        let b = b.name();
        let is_a_vendor_prefixed = a.starts_with('-');
        let is_b_vendor_prefixed = b.starts_with('-');
        if is_a_vendor_prefixed == is_b_vendor_prefixed {
            a.partial_cmp(b).unwrap()
        } else if is_b_vendor_prefixed {
            Ordering::Less
        } else {
            Ordering::Greater
        }
    });
    enabled_longhands
});

enum PotentiallyParsedPropertyId {
    Parsed(PropertyId),
    NotParsed(DOMString),
}

impl CSSStyleDeclarationMethods<crate::DomTypeHolder> for CSSStyleDeclaration {
    /// <https://drafts.csswg.org/cssom/#dom-cssstyledeclaration-parentrule>
    fn GetParentRule(&self) -> Option<DomRoot<CSSRule>> {
        match &self.owner {
            CSSStyleOwner::FontFace(rule) => Some(DomRoot::from_ref(rule.upcast())),
            CSSStyleOwner::CSSRule(rule, _) => Some(DomRoot::from_ref(rule)),
            CSSStyleOwner::Element(_) | CSSStyleOwner::Null => None,
        }
    }

    /// <https://dev.w3.org/csswg/cssom/#dom-cssstyledeclaration-length>
    fn Length(&self) -> u32 {
        if let CSSStyleOwner::FontFace(rule) = &self.owner {
            return rule.with_descriptors(|d| d.len() as u32);
        }
        if self.readonly {
            let Some(element) = self.computed_element() else {
                return 0;
            };
            let custom = self.with_custom_names(element, <[Name]>::len);
            return (ENABLED_LONGHAND_PROPERTIES.len() + custom) as u32;
        }
        self.owner.with_block(|pdb| pdb.declarations().len() as u32)
    }

    /// <https://dev.w3.org/csswg/cssom/#dom-cssstyledeclaration-item>
    fn Item(&self, index: u32) -> DOMString {
        self.IndexedGetter(index).unwrap_or_default()
    }

    /// <https://dev.w3.org/csswg/cssom/#dom-cssstyledeclaration-getpropertyvalue>
    fn GetPropertyValue(&self, property: DOMString) -> DOMString {
        if let CSSStyleOwner::FontFace(rule) = &self.owner {
            return rule.descriptor_value(&property.str());
        }
        let id = match PropertyId::parse_enabled_for_all_content(&property.str()) {
            Ok(id) => id,
            Err(..) => return DOMString::new(),
        };
        self.get_property_value(id)
    }

    /// <https://dev.w3.org/csswg/cssom/#dom-cssstyledeclaration-getpropertypriority>
    fn GetPropertyPriority(&self, property: DOMString) -> DOMString {
        if self.readonly || matches!(self.owner, CSSStyleOwner::FontFace(_)) {
            return DOMString::new();
        }
        let id = match PropertyId::parse_enabled_for_all_content(&property.str()) {
            Ok(id) => id,
            Err(..) => return DOMString::new(),
        };

        self.owner.with_block(|pdb| {
            if pdb.property_priority(&id).important() {
                DOMString::from("important")
            } else {
                // Step 4
                DOMString::new()
            }
        })
    }

    /// <https://dev.w3.org/csswg/cssom/#dom-cssstyledeclaration-setproperty>
    fn SetProperty(
        &self,
        cx: &mut JSContext,
        property: DOMString,
        value: DOMString,
        priority: DOMString,
    ) -> ErrorResult {
        self.set_property_inner(
            cx,
            PotentiallyParsedPropertyId::NotParsed(property),
            value,
            priority,
        )
    }

    /// <https://dev.w3.org/csswg/cssom/#dom-cssstyledeclaration-removeproperty>
    fn RemoveProperty(&self, cx: &mut JSContext, property: DOMString) -> Fallible<DOMString> {
        if let CSSStyleOwner::FontFace(rule) = &self.owner {
            let previous = rule.descriptor_value(&property.str());
            rule.set_descriptors(cx, Some(&property.str()), "");
            return Ok(previous);
        }
        // Step 1
        if self.readonly {
            return Err(Error::NoModificationAllowed(None));
        }

        let id = match PropertyId::parse_enabled_for_all_content(&property.str()) {
            Ok(id) => id,
            Err(..) => return Ok(DOMString::new()),
        };

        let mut string = String::new();
        self.owner.mutate_associated_block(cx, |pdb, changed| {
            pdb.property_value_to_css(&id, &mut string).unwrap();
            *changed = remove_property(pdb, &id);
        });

        // Step 6
        Ok(DOMString::from(string))
    }

    /// <https://dev.w3.org/csswg/cssom/#the-cssstyledeclaration-interface>
    fn IndexedGetter(&self, index: u32) -> Option<DOMString> {
        if let CSSStyleOwner::FontFace(rule) = &self.owner {
            return rule
                .with_descriptors(|d| d.at(index as usize).map(|id| DOMString::from(id.name())));
        }
        if self.readonly {
            let element = self.computed_element()?;
            if let Some(longhand) = ENABLED_LONGHAND_PROPERTIES.get(index as usize) {
                return Some(DOMString::from(longhand.name()));
            }
            return self.with_custom_names(element, |names| {
                names
                    .get(index as usize - ENABLED_LONGHAND_PROPERTIES.len())
                    .map(|name| DOMString::from(format!("--{name}")))
            });
        }
        self.owner.with_block(|pdb| {
            let declaration = pdb.declarations().get(index as usize)?;
            Some(DOMString::from(declaration.id().name()))
        })
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssstyledeclaration-csstext>
    fn CssText(&self) -> DOMString {
        if let CSSStyleOwner::FontFace(rule) = &self.owner {
            use style_traits::ToCss;
            return rule.with_descriptors(|d| DOMString::from(d.to_css_string().trim_end()));
        }
        if self.readonly {
            // Readonly style declarations are used for getComputedStyle.
            return DOMString::new();
        }
        if let CSSStyleOwner::Element(element) = &self.owner &&
            element.upcast::<Node>().get_flag(NodeFlags::CANONICAL_STYLE_ATTRIBUTE)
        {
            return element.get_string_attribute(&local_name!("style"));
        }
        self.owner.with_block(|pdb| {
            let mut serialization = String::new();
            pdb.to_css(&mut serialization).unwrap();
            DOMString::from(serialization)
        })
    }

    /// <https://drafts.csswg.org/cssom/#dom-cssstyledeclaration-csstext>
    fn SetCssText(&self, cx: &mut JSContext, value: DOMString) -> ErrorResult {
        if let CSSStyleOwner::FontFace(rule) = &self.owner {
            rule.set_descriptors(cx, None, &value.str());
            return Ok(());
        }
        let window = self.owner.window();

        // Step 1
        if self.readonly {
            return Err(Error::NoModificationAllowed(None));
        }

        let quirks_mode = window.Document().quirks_mode();
        let base_url = UrlExtraData(self.owner.base_url().get_arc());
        self.owner.mutate_associated_block(cx, |pdb, _changed| {
            // Step 3
            *pdb = parse_style_attribute(
                &value.str(),
                &base_url,
                Some(window.css_error_reporter()),
                quirks_mode,
                CssRuleType::Style,
            );
        });

        Ok(())
    }
}
