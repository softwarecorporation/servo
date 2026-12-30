/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{LocalName, ns};
use indexmap::IndexSet;
use js::context::JSContext;
use rustc_hash::FxHashSet;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_cx};
use style::str::HTML_SPACE_CHARACTERS;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::DOMTokenListBinding::DOMTokenListMethods;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::element::Element;
use crate::dom::node::NodeTraits;

enum Tokens<R> {
    Parsed(R),
    Exact(DOMString),
}

fn units(value: &DOMString) -> Vec<u16> {
    if let Some(wide) = value.wide_units() {
        return wide.to_vec();
    }
    value.str().encode_utf16().collect()
}

fn is_space(unit: &u16) -> bool {
    matches!(*unit, 9 | 10 | 12 | 13 | 32)
}

// Membership does not depend on deduplication or token order.
#[cold]
fn exact_contains(text: &DOMString, token: &[u16]) -> bool {
    if token.is_empty() {
        return false;
    }
    if let Some(wide) = text.wide_units() {
        return wide.split(is_space).any(|part| part == token);
    }
    // A scalar attribute cannot contain an unpaired surrogate. Only the
    // replacement argument may be unpaired, so still check a scalar old token.
    String::from_utf16(token).is_ok_and(|s| {
        text.str()
            .split(HTML_SPACE_CHARACTERS)
            .any(|part| part == s)
    })
}

#[cold]
fn exact_tokens(text: &DOMString) -> IndexSet<Vec<u16>> {
    let encoded;
    let wide = text.wide_units();
    let slice = match wide.as_deref() {
        Some(units) => units,
        None => {
            encoded = text.str().encode_utf16().collect::<Vec<_>>();
            &encoded[..]
        },
    };
    slice
        .split(is_space)
        .filter(|s| !s.is_empty())
        .map(<[u16]>::to_vec)
        .collect()
}

fn checked_units(token: &DOMString) -> Fallible<Vec<u16>> {
    let token = units(token);
    if token.is_empty() {
        return Err(Error::Syntax(None));
    }
    if token.iter().any(is_space) {
        return Err(Error::InvalidCharacter(None));
    }
    Ok(token)
}

#[dom_struct]
pub(crate) struct DOMTokenList {
    reflector_: Reflector,
    element: Dom<Element>,
    #[no_trace]
    local_name: LocalName,
    #[no_trace]
    supported_tokens: Option<Vec<Atom>>,
}

impl DOMTokenList {
    pub(crate) fn new_inherited(
        element: &Element,
        local_name: LocalName,
        supported_tokens: Option<Vec<Atom>>,
    ) -> DOMTokenList {
        DOMTokenList {
            reflector_: Reflector::new(),
            element: Dom::from_ref(element),
            local_name,
            supported_tokens,
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        element: &Element,
        local_name: &LocalName,
        supported_tokens: Option<Vec<Atom>>,
    ) -> DomRoot<DOMTokenList> {
        reflect_dom_object_with_cx(
            Box::new(DOMTokenList::new_inherited(
                element,
                local_name.clone(),
                supported_tokens,
            )),
            &*element.owner_window(),
            cx,
        )
    }

    // Inspect arguments before string conversion: a lone surrogate must not match
    // a literal replacement character even when the attribute itself is scalar.
    fn tokens<'a, R>(
        &self,
        args: impl IntoIterator<Item = &'a DOMString>,
        parsed: impl Fn(&[Atom]) -> R,
    ) -> Tokens<R> {
        let wide_arg = args.into_iter().any(|arg| {
            arg.wide_units()
                .is_some_and(|s| char::decode_utf16(s.iter().copied()).any(|c| c.is_err()))
        });
        self.element
            .with_attribute(&ns!(), &self.local_name, |attr| {
                let original = attr.as_attr().and_then(|a| a.original_units());
                if original.is_some() || wide_arg {
                    let text = original.map_or_else(|| attr.to_dom_string(), |s| *s);
                    return Tokens::Exact(text);
                }
                Tokens::Parsed(parsed(attr.value().as_tokens()))
            })
            .unwrap_or_else(|| {
                if wide_arg {
                    Tokens::Exact(DOMString::default())
                } else {
                    Tokens::Parsed(parsed(&[]))
                }
            })
    }

    fn update_exact(&self, cx: &mut JSContext, tokens: IndexSet<Vec<u16>>) {
        if tokens.is_empty() && !self.element.has_attribute(&self.local_name) {
            return;
        }
        let mut text = Vec::new();
        for token in tokens {
            if !text.is_empty() {
                text.push(32);
            }
            text.extend(token);
        }
        self.SetValue(cx, DOMString::from_owned_units(text));
    }

    fn check_token_exceptions(&self, token: &DOMString) -> Fallible<Atom> {
        token.with_str_reference(|slice| match slice {
            "" => Err(Error::Syntax(None)),
            slice if slice.find(HTML_SPACE_CHARACTERS).is_some() => {
                Err(Error::InvalidCharacter(None))
            },
            slice => Ok(Atom::from(slice)),
        })
    }

    /// <https://dom.spec.whatwg.org/#concept-dtl-update>
    fn perform_update_steps(&self, cx: &mut JSContext, atoms: Vec<Atom>) {
        // Step 1
        if !self.element.has_attribute(&self.local_name) && atoms.is_empty() {
            return;
        }
        // step 2
        self.element
            .set_attribute(cx, &self.local_name, atoms.into())
    }

    /// <https://dom.spec.whatwg.org/#concept-domtokenlist-validation>
    fn validation_steps(&self, token: &str) -> Fallible<bool> {
        match &self.supported_tokens {
            None => Err(Error::Type(
                c"This attribute has no supported tokens".to_owned(),
            )),
            Some(supported_tokens) => Ok(supported_tokens
                .iter()
                .any(|supported| token.eq_ignore_ascii_case(supported))),
        }
    }
}

/// <https://dom.spec.whatwg.org/#domtokenlist>
impl DOMTokenListMethods<crate::DomTypeHolder> for DOMTokenList {
    /// <https://dom.spec.whatwg.org/#dom-domtokenlist-length>
    fn Length(&self) -> u32 {
        match self.tokens([], |atoms| atoms.len()) {
            Tokens::Parsed(len) => len as u32,
            Tokens::Exact(text) => exact_tokens(&text).len() as u32,
        }
    }

    /// <https://dom.spec.whatwg.org/#dom-domtokenlist-item>
    fn Item(&self, index: u32) -> Option<DOMString> {
        match self.tokens([], |tokens| {
            tokens
                .get(index as usize)
                .map(|token| DOMString::from(&**token))
        }) {
            Tokens::Parsed(item) => item,
            Tokens::Exact(text) => exact_tokens(&text)
                .get_index(index as usize)
                .map(|s| DOMString::from_code_units(s)),
        }
    }

    /// <https://dom.spec.whatwg.org/#dom-domtokenlist-contains>
    fn Contains(&self, token: DOMString) -> bool {
        match self.tokens([&token], |atoms| {
            token.with_str_reference(|s| {
                // Up to seven bytes fit inline in string_cache. Avoid interning longer
                // queries on small lists, but keep word comparisons for large scans.
                if s.len() > 7 && atoms.len() <= 8 {
                    atoms.iter().any(|atom| &**atom == s)
                } else {
                    atoms.contains(&Atom::from(s))
                }
            })
        }) {
            Tokens::Parsed(found) => found,
            Tokens::Exact(text) => exact_contains(&text, &units(&token)),
        }
    }

    /// <https://dom.spec.whatwg.org/#dom-domtokenlist-add>
    fn Add(&self, cx: &mut JSContext, tokens: Vec<DOMString>) -> ErrorResult {
        let mut atoms = match self.tokens(&tokens, <[Atom]>::to_vec) {
            Tokens::Parsed(atoms) => atoms,
            Tokens::Exact(text) => {
                let mut set = exact_tokens(&text);
                for token in &tokens {
                    set.insert(checked_units(token)?);
                }
                self.update_exact(cx, set);
                return Ok(());
            },
        };
        if tokens.len() >= 128 && atoms.len() >= 256 {
            let mut seen = FxHashSet::default();
            seen.reserve(atoms.len() + tokens.len());
            seen.extend(atoms.iter().cloned());
            for token in &tokens {
                let token = self.check_token_exceptions(token)?;
                if seen.insert(token.clone()) {
                    atoms.push(token);
                }
            }
        } else {
            for token in &tokens {
                let token = self.check_token_exceptions(token)?;
                if !atoms.contains(&token) {
                    atoms.push(token);
                }
            }
        }
        self.perform_update_steps(cx, atoms);
        Ok(())
    }

    /// <https://dom.spec.whatwg.org/#dom-domtokenlist-remove>
    fn Remove(&self, cx: &mut JSContext, tokens: Vec<DOMString>) -> ErrorResult {
        let mut atoms = match self.tokens(&tokens, <[Atom]>::to_vec) {
            Tokens::Parsed(atoms) => atoms,
            Tokens::Exact(text) => {
                let mut set = exact_tokens(&text);
                for token in &tokens {
                    set.shift_remove(&checked_units(token)?);
                }
                self.update_exact(cx, set);
                return Ok(());
            },
        };
        if tokens.len() >= 128 && atoms.len() >= 256 {
            let mut removed = FxHashSet::default();
            removed.reserve(tokens.len());
            for token in &tokens {
                removed.insert(self.check_token_exceptions(token)?);
            }
            atoms.retain(|atom| !removed.contains(atom));
        } else {
            for token in &tokens {
                let token = self.check_token_exceptions(token)?;
                atoms
                    .iter()
                    .position(|atom| *atom == token)
                    .map(|index| atoms.remove(index));
            }
        }
        self.perform_update_steps(cx, atoms);
        Ok(())
    }

    /// <https://dom.spec.whatwg.org/#dom-domtokenlist-toggle>
    fn Toggle(&self, cx: &mut JSContext, token: DOMString, force: Option<bool>) -> Fallible<bool> {
        let (token, position) = match self.tokens([&token], |atoms| {
            self.check_token_exceptions(&token).map(|token| {
                let position = atoms.iter().position(|atom| *atom == token);
                (token, position)
            })
        }) {
            Tokens::Parsed(result) => result?,
            Tokens::Exact(text) => {
                let token = checked_units(&token)?;
                if let Some(force) = force {
                    if exact_contains(&text, &token) == force {
                        return Ok(force);
                    }
                }
                let mut set = exact_tokens(&text);
                let present = set.shift_remove(&token);
                if !present {
                    set.insert(token);
                }
                self.update_exact(cx, set);
                return Ok(!present);
            },
        };
        if force == Some(position.is_some()) {
            return Ok(position.is_some());
        }
        let mut atoms = self.element.get_tokenlist_attribute(&self.local_name);
        if let Some(index) = position {
            atoms.remove(index);
        } else {
            atoms.push(token);
        }
        self.perform_update_steps(cx, atoms);
        Ok(position.is_none())
    }

    /// <https://dom.spec.whatwg.org/#dom-domtokenlist-value>
    fn Value(&self) -> DOMString {
        self.element.get_string_attribute(&self.local_name)
    }

    /// <https://dom.spec.whatwg.org/#dom-domtokenlist-value>
    fn SetValue(&self, cx: &mut JSContext, value: DOMString) {
        self.element
            .set_tokenlist_attribute(cx, &self.local_name, value);
    }

    /// <https://dom.spec.whatwg.org/#dom-domtokenlist-replace>
    fn Replace(
        &self,
        cx: &mut JSContext,
        token: DOMString,
        new_token: DOMString,
    ) -> Fallible<bool> {
        if token.is_empty() || new_token.is_empty() {
            // Step 1.
            return Err(Error::Syntax(None));
        }
        let replacement = match self.tokens([&token, &new_token], |atoms| {
            if token.contains_html_space_characters() || new_token.contains_html_space_characters()
            {
                return Err(Error::InvalidCharacter(None));
            }
            let token = token.with_str_reference(|s| Atom::from(s));
            Ok(atoms
                .iter()
                .position(|atom| *atom == token)
                .map(|pos| (pos, atoms.to_vec())))
        }) {
            Tokens::Parsed(result) => result?,
            Tokens::Exact(text) => {
                let old = checked_units(&token)?;
                let new = checked_units(&new_token)?;
                if !exact_contains(&text, &old) {
                    return Ok(false);
                }
                let mut set = exact_tokens(&text);
                let Some((pos, _)) = set.shift_remove_full(&old) else {
                    return Ok(false);
                };
                if set.get_index_of(&new).is_none_or(|idx| idx >= pos) {
                    set.shift_insert(pos, new);
                }
                self.update_exact(cx, set);
                return Ok(true);
            },
        };
        let mut result = false;
        if let Some((pos, mut atoms)) = replacement {
            let new_token = Atom::from(new_token);
            match atoms.iter().position(|atom| *atom == new_token) {
                Some(redundant_pos) if redundant_pos > pos => {
                    // The replacement is already in the list, later,
                    // so we perform the replacement and remove the
                    // later copy.
                    atoms[pos] = new_token;
                    atoms.remove(redundant_pos);
                },
                Some(redundant_pos) if redundant_pos < pos => {
                    // The replacement is already in the list, earlier,
                    // so we remove the index where we'd be putting the
                    // later copy.
                    atoms.remove(pos);
                },
                Some(_) => {
                    // Else we are replacing the token with itself, nothing to change
                },
                None => {
                    // The replacement is not in the list already
                    atoms[pos] = new_token;
                },
            }

            // Step 5.
            self.perform_update_steps(cx, atoms);
            result = true;
        }
        Ok(result)
    }

    /// <https://dom.spec.whatwg.org/#dom-domtokenlist-supports>
    fn Supports(&self, token: DOMString) -> Fallible<bool> {
        self.validation_steps(&token.str())
    }

    // check-tidy: no specs after this line
    fn IndexedGetter(&self, index: u32) -> Option<DOMString> {
        self.Item(index)
    }
}
