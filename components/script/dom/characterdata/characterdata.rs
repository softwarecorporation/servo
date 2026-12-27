/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! DOM bindings for `CharacterData`.
use std::borrow::Cow;
use std::cell::{Cell, LazyCell, RefCell};
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::cell::{DomRefCell, Ref};
use script_bindings::codegen::InheritTypes::{CharacterDataTypeId, NodeTypeId, TextTypeId};

use crate::dom::bindings::codegen::Bindings::CharacterDataBinding::CharacterDataMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::Node_Binding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::ProcessingInstructionBinding::ProcessingInstructionMethods;
use crate::dom::bindings::codegen::UnionTypes::NodeOrString;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{DomRoot, LayoutDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::cdatasection::CDATASection;
use crate::dom::comment::Comment;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::mutationobserver::{Mutation, MutationKind, MutationObserver};
use crate::dom::node::virtualmethods::vtable_for;
use crate::dom::node::{ChildrenMutation, Node, NodeDamage};
use crate::dom::processinginstruction::ProcessingInstruction;
use crate::dom::text::Text;

// https://dom.spec.whatwg.org/#characterdata
#[dom_struct]
pub(crate) struct CharacterData {
    node: Node,
    data: DomRefCell<TextData>,
    utf16_length: Cell<Option<u32>>,
}

/// Local to one surviving text node in one normalize call. Records retain only
/// the append-only copy, never the live text or a reference to this state.
#[derive(Default)]
pub(crate) struct AppendSnapshots {
    version: u64,
    buffer: RefCell<Option<Rc<DomRefCell<String>>>>,
}

impl AppendSnapshots {
    pub(crate) fn snapshot(&self, data: &CharacterData) -> Option<(Rc<DomRefCell<String>>, usize)> {
        let data = data.data.borrow();
        let TextData::Utf8(text) = &*data else {
            // The layout string may contain replacement characters.
            self.buffer.borrow_mut().take();
            return None;
        };
        let mut slot = self.buffer.borrow_mut();
        // A small record must not pin an arbitrarily large later prefix.
        if let Some(buffer) = slot.as_ref() {
            let start = buffer.borrow().len();
            if text.len() <= start.next_power_of_two() {
                buffer.borrow_mut().push_str(&text[start..]);
                return Some((Rc::clone(buffer), text.len()));
            }
        }
        let buffer = Rc::new(DomRefCell::new(text.clone()));
        *slot = Some(Rc::clone(&buffer));
        Some((buffer, text.len()))
    }
}

/// Layout borrows UTF-8. Keep the original units only when that view is lossy.
#[derive(JSTraceable, MallocSizeOf, PartialEq)]
enum TextData {
    Utf8(String),
    Unpaired(Box<UnpairedText>),
}

#[derive(JSTraceable, MallocSizeOf, PartialEq)]
struct UnpairedText {
    text: String,
    units: Vec<u16>,
    lone_surrogates: usize,
}

/// Unlike a live Text node, a read result needs no lossy layout view. Switch
/// to code units once, even if a later sibling completes a surrogate pair.
pub(crate) enum TextBuffer {
    Utf8(String),
    Wide(Vec<u16>),
}

impl Default for TextBuffer {
    fn default() -> Self {
        Self::Utf8(String::new())
    }
}

impl TextBuffer {
    pub(crate) fn from_pair(first: &CharacterData, second: &CharacterData) -> Self {
        let mut buffer = if first.unpaired_units().is_some() || second.unpaired_units().is_some() {
            // Use a known code-unit count without scanning either string for length.
            // For uncached UTF-8 the byte length is an upper bound.
            let units = |node: &CharacterData| match &*node.data.borrow() {
                TextData::Unpaired(data) => data.units.len(),
                TextData::Utf8(s) => node.utf16_length.get().map_or(s.len(), |n| n as usize),
            };
            Self::Wide(Vec::with_capacity(units(first) + units(second)))
        } else {
            let mut text = String::new();
            text.reserve(first.data().len() + second.data().len());
            Self::Utf8(text)
        };
        first.append_to(&mut buffer);
        second.append_to(&mut buffer);
        buffer
    }

    fn push_str(&mut self, text: &str) {
        match self {
            Self::Utf8(s) => s.push_str(text),
            Self::Wide(units) => units.extend(text.encode_utf16()),
        }
    }

    fn push_units(&mut self, tail: &[u16]) {
        match self {
            Self::Wide(units) => units.extend_from_slice(tail),
            Self::Utf8(s) => {
                let mut units = Vec::with_capacity(s.len() + tail.len());
                units.extend(s.encode_utf16());
                units.extend_from_slice(tail);
                *self = Self::Wide(units);
            },
        }
    }

    pub(crate) fn append_substring(&mut self, value: DOMString) {
        if let Some(units) = value.wide_units() {
            self.push_units(&units);
        } else {
            self.push_str(&value.str());
        }
    }

    pub(crate) fn into_dom_string(self) -> DOMString {
        match self {
            Self::Wide(units) => DOMString::from_owned_units(units),
            Self::Utf8(text) => text.into(),
        }
    }
}

impl From<DOMString> for TextData {
    fn from(value: DOMString) -> Self {
        if let Some(units) = value.wide_units() {
            return Self::from_units(Cow::Borrowed(&units));
        }
        Self::Utf8(value.into())
    }
}

impl TextData {
    fn from_units(units: Cow<'_, [u16]>) -> Self {
        match String::from_utf16(&units) {
            Ok(text) => Self::Utf8(text),
            Err(_) => {
                use encoding_rs::mem::{convert_utf16_to_str, utf16_valid_up_to};

                // The failed decode guarantees a first error. Stop checking at the second
                // so dense errors never require a validation call per surrogate.
                let single_error = (256..=isize::MAX as usize / 3).contains(&units.len()) && {
                    let tail = &units[utf16_valid_up_to(&units) + 1..];
                    utf16_valid_up_to(tail) == tail.len()
                };
                let (text, lone_surrogates) = if single_error {
                    let mut text = "\0".repeat(units.len() * 3);
                    let written = convert_utf16_to_str(&units, &mut text);
                    text.truncate(written);
                    text.shrink_to_fit();
                    (text, 1)
                } else {
                    let mut count = 0;
                    let text = char::decode_utf16(units.iter().copied())
                        .map(|unit| unit.unwrap_or_else(|_| {
                            count += 1;
                            char::REPLACEMENT_CHARACTER
                        }))
                        .collect();
                    (text, count)
                };
                Self::Unpaired(Box::new(UnpairedText {
                    text,
                    units: units.into_owned(),
                    lone_surrogates,
                }))
            },
        }
    }

    fn text(&self) -> &String {
        match self {
            Self::Utf8(text) => text,
            Self::Unpaired(data) => &data.text,
        }
    }

    fn units(&self) -> Vec<u16> {
        match self {
            Self::Utf8(text) => text.encode_utf16().collect(),
            Self::Unpaired(data) => data.units.clone(),
        }
    }

    fn push_str(&mut self, text: &str) {
        match self {
            Self::Utf8(s) => s.push_str(text),
            Self::Unpaired(data) => {
                data.units.extend(text.encode_utf16());
                data.text.push_str(text);
            }
        }
    }

    fn append(&mut self, other: &Self) {
        let Self::Unpaired(tail) = other else {
            self.push_str(other.text());
            return;
        };
        if let Self::Utf8(text) = self {
            *self = Self::Unpaired(Box::new(UnpairedText {
                units: text.encode_utf16().collect(),
                text: std::mem::take(text),
                lone_surrogates: 0,
            }));
        }
        let Self::Unpaired(data) = self else { unreachable!() };
        // Only the boundary can change the two existing layout strings.
        data.lone_surrogates += tail.lone_surrogates;
        if let (Some(high @ 0xd800..=0xdbff), Some(low @ 0xdc00..=0xdfff)) =
            (data.units.last().copied(), tail.units.first().copied())
        {
            data.lone_surrogates -= 2;
            data.text.pop();
            data.text.push(char::decode_utf16([high, low]).next().unwrap().unwrap());
            data.text.push_str(&tail.text[char::REPLACEMENT_CHARACTER.len_utf8()..]);
        } else {
            data.text.push_str(&tail.text);
        }
        data.units.extend_from_slice(&tail.units);
    }
}

impl CharacterData {
    pub(crate) fn new_inherited(data: DOMString, document: &Document) -> CharacterData {
        CharacterData {
            node: Node::new_inherited(document),
            utf16_length: Cell::new(data.known_utf16_length().map(|len| len.0 as u32)),
            data: DomRefCell::new(data.into()),
        }
    }

    pub(crate) fn split_detached_utf8(
        &self,
        cx: &mut JSContext,
        offset: u32,
        count: u32,
    ) -> DomRoot<Text> {
        let node = self.upcast::<Node>();
        let tail = Text::new(cx, DOMString::new(), &node.owner_doc());
        let other = tail.upcast::<CharacterData>();
        self.queue_mutation_record(None);
        {
            let mut data = self.data.borrow_mut();
            let TextData::Utf8(text) = &mut *data else {
                unreachable!()
            };
            let from_end = count < offset;
            let mut remaining = offset.min(count) as usize;
            let mut byte = if from_end { text.len() } else { 0 };
            if text.len() == (offset + count) as usize {
                byte = offset as usize;
                remaining = 0;
            } else {
                let mut chars = text.chars();
                while remaining != 0 {
                    let c = if from_end { chars.next_back() } else { chars.next() }.unwrap();
                    if c.len_utf16() > remaining {
                        if from_end {
                            byte -= c.len_utf8();
                        }
                        break;
                    }
                    remaining -= c.len_utf16();
                    let rest = chars.as_str().len();
                    byte = if from_end { rest } else { text.len() - rest };
                }
            }
            *other.data.borrow_mut() = if offset == 0 {
                TextData::Utf8(std::mem::take(text))
            } else if remaining == 0 {
                TextData::Utf8(text.split_off(byte))
            } else {
                // The cut bisects a pair. Encode the exact units once and keep
                // both layout strings, replacing just the bisected scalar.
                let mut encoded = text.encode_utf16();
                let mut units = Vec::with_capacity(offset as usize);
                units.extend(encoded.by_ref().take(offset as usize));
                let mut right = Vec::with_capacity(count as usize);
                right.extend(encoded);
                let mut suffix = String::with_capacity(text.len() - byte);
                suffix.push(char::REPLACEMENT_CHARACTER);
                suffix.push_str(&text[byte + 4..]);
                text.truncate(byte);
                text.push(char::REPLACEMENT_CHARACTER);
                *data = TextData::Unpaired(Box::new(UnpairedText {
                    text: std::mem::take(text),
                    units,
                    lone_surrogates: 1,
                }));
                TextData::Unpaired(Box::new(UnpairedText {
                    text: suffix,
                    units: right,
                    lone_surrogates: 1,
                }))
            };
            let head = match &mut *data {
                TextData::Utf8(text) => text,
                TextData::Unpaired(raw) => &mut raw.text,
            };
            if count != 0 && head.len() < head.capacity() / 2 {
                head.shrink_to_fit();
            }
        }
        other.utf16_length.set(Some(count));
        if !node.ranges_is_empty() {
            node.ranges().replace_code_units(node, offset, count, 0);
        }
        self.content_changed(cx, Some(offset));
        tail
    }

    pub(crate) fn clone_with_data(
        &self,
        cx: &mut js::context::JSContext,
        data: DOMString,
        document: &Document,
    ) -> DomRoot<Node> {
        match self.upcast::<Node>().type_id() {
            NodeTypeId::CharacterData(CharacterDataTypeId::Comment) => {
                DomRoot::upcast(Comment::new(cx, data, document, None))
            }
            NodeTypeId::CharacterData(CharacterDataTypeId::ProcessingInstruction) => {
                let pi = self.downcast::<ProcessingInstruction>().unwrap();
                DomRoot::upcast(ProcessingInstruction::new(cx, pi.Target(), data, document))
            }
            NodeTypeId::CharacterData(CharacterDataTypeId::Text(TextTypeId::CDATASection)) => {
                DomRoot::upcast(CDATASection::new(cx, data, document))
            }
            NodeTypeId::CharacterData(CharacterDataTypeId::Text(TextTypeId::Text)) => {
                DomRoot::upcast(Text::new(cx, data, document))
            }
            _ => unreachable!(),
        }
    }

    #[inline]
    pub(crate) fn data(&self) -> Ref<'_, String> {
        Ref::map(self.data.borrow(), TextData::text)
    }

    pub(crate) fn unpaired_units(&self) -> Option<Ref<'_, [u16]>> {
        Ref::filter_map(self.data.borrow(), |data| match data {
            TextData::Unpaired(data) => Some(data.units.as_slice()),
            TextData::Utf8(_) => None,
        }).ok()
    }

    pub(crate) fn code_unit_at(&self, offset: u32) -> Option<u16> {
        let length = self.Length();
        if offset >= length {
            return None;
        }
        match &*self.data.borrow() {
            TextData::Unpaired(data) => data.units.get(offset as usize).copied(),
            // A UTF-8 string has one byte per UTF-16 unit only for ASCII.
            TextData::Utf8(text) if text.len() == length as usize => {
                Some(u16::from(text.as_bytes()[offset as usize]))
            },
            TextData::Utf8(text) if offset >= length / 2 => text.chars().rev()
                .flat_map(|c| {
                    let mut units = [0; 2];
                    let count = c.encode_utf16(&mut units).len();
                    units.into_iter().take(count).rev()
                })
                .nth((length - offset - 1) as usize),
            TextData::Utf8(text) => text.encode_utf16().nth(offset as usize),
        }
    }

    pub(crate) fn same_data(&self, other: &Self) -> bool {
        *self.data.borrow() == *other.data.borrow()
    }

    pub(crate) fn append_to(&self, content: &mut TextBuffer) {
        match &*self.data.borrow() {
            TextData::Utf8(text) => content.push_str(text),
            TextData::Unpaired(data) => content.push_units(&data.units),
        }
    }

    pub(crate) fn append_sibling(
        &self,
        cx: &mut JSContext,
        sibling: &Self,
        length: u32,
        snapshots: &mut AppendSnapshots,
    ) {
        let node = self.upcast::<Node>();
        let before = node.inclusive_descendants_version();
        if snapshots.version != before {
            snapshots.buffer.get_mut().take();
        }
        self.queue_mutation_record(Some(snapshots));
        if node.inclusive_descendants_version() != before {
            snapshots.buffer.get_mut().take();
        }
        self.data.borrow_mut().append(&sibling.data.borrow());
        snapshots.version = self.content_changed(cx, Some(length));
    }

    // Compact once per run, not each time a split pair becomes valid.
    pub(crate) fn finish_append(&self) {
        let mut data = self.data.borrow_mut();
        if let TextData::Unpaired(wide) = &mut *data
            && wide.lone_surrogates == 0
        {
            *data = TextData::Utf8(std::mem::take(&mut wide.text));
        }
    }

    #[inline]
    pub(crate) fn append_data(&self, cx: &mut JSContext, data: &str) {
        self.queue_mutation_record(None);
        self.data.borrow_mut().push_str(data);
        self.content_changed(cx, None);
    }

    fn content_changed(&self, cx: &mut JSContext, length: Option<u32>) -> u64 {
        self.utf16_length.set(length);
        let node = self.upcast::<Node>();
        // Editing data cannot change descendant elements, classes, IDs or names.
        node.dirty_for_change(NodeDamage::Other, false);
        // Capture before notifying the parent: a nested edit must break sharing.
        let version = node.inclusive_descendants_version();

        if let Some(parent) = node.GetParentNode() {
            if self.is::<Text>() {
                vtable_for(&parent).children_changed(cx, &ChildrenMutation::ChangeText);
            } else if let Some(element) = parent.downcast::<Element>()
                && let Some(block) = element.style_block()
            {
                // Direct comment and processing instruction edits replace the
                // sheet even though they do not change the CSS text.
                block.update_a_style_block(cx, element);
            }
        }
        version
    }

    // Queue a MutationObserver record before changing the content.
    fn queue_mutation_record(&self, snapshots: Option<&AppendSnapshots>) {
        let mutation = LazyCell::new(|| Mutation::CharacterData { data: self, snapshots });
        MutationObserver::queue_a_mutation_record(
            self.upcast::<Node>(),
            MutationKind::CharacterData,
            mutation,
        );
    }
}

impl CharacterDataMethods<crate::DomTypeHolder> for CharacterData {
    /// <https://dom.spec.whatwg.org/#dom-characterdata-data>
    fn Data(&self) -> DOMString {
        let data = self.data.borrow();
        match &*data {
            TextData::Unpaired(data) => DOMString::from_code_units(&data.units),
            TextData::Utf8(text) => text.clone().into(),
        }
    }

    /// <https://dom.spec.whatwg.org/#dom-characterdata-data>
    fn SetData(&self, cx: &mut JSContext, data: DOMString) {
        self.queue_mutation_record(None);
        let length = data.known_utf16_length().map(|len| len.0 as u32);
        let data = TextData::from(data);
        let node = self.upcast::<Node>();
        let has_ranges = !node.ranges_is_empty();
        // Equal writes still notify the parent (e.g. a style block). A live
        // range may move the selection, so keep normal damage in that case.
        if !has_ranges && node.is_connected() && self.is::<Text>() &&
            *self.data.borrow() == data
        {
            node.rev_version_for_change(false);
            if let Some(parent) = node.GetParentNode() {
                vtable_for(&parent).children_changed(cx, &ChildrenMutation::UnchangedText);
            }
            return;
        }
        *self.data.borrow_mut() = data;
        if has_ranges {
            node.ranges().reset_offsets(node);
        }
        self.content_changed(cx, length);
    }

    /// <https://dom.spec.whatwg.org/#dom-characterdata-length>
    fn Length(&self) -> u32 {
        if let Some(length) = self.utf16_length.get() {
            return length;
        }
        let data = self.data.borrow();
        let length = match &*data {
            TextData::Utf8(text) if text.is_ascii() => text.len(),
            // Each scalar takes one unit, plus one for each four-byte UTF-8 sequence.
            TextData::Utf8(text) => {
                text.chars().count() + text.bytes().filter(|&byte| byte >= 0xf0).count()
            },
            TextData::Unpaired(data) => data.units.len(),
        } as u32;
        self.utf16_length.set(Some(length));
        length
    }

    /// <https://dom.spec.whatwg.org/#dom-characterdata-substringdata>
    fn SubstringData(&self, offset: u32, count: u32) -> Fallible<DOMString> {
        let data = self.data.borrow();
        let offset = offset as usize;
        let count = count as usize;
        if let TextData::Unpaired(data) = &*data {
            let tail = data.units.get(offset..).ok_or(Error::IndexSize(None))?;
            return Ok(DOMString::from_code_units(&tail[..count.min(tail.len())]));
        }
        let text = data.text();
        let length = self.utf16_length.get().map(|n| n as usize);
        if length.map_or_else(|| text.is_ascii(), |n| n == text.len()) {
            let tail = text.get(offset..).ok_or(Error::IndexSize(None))?;
            return Ok(DOMString::from(&tail[..count.min(tail.len())]));
        }
        if let Some(mut end) = length {
            let suffix = end.checked_sub(offset).ok_or(Error::IndexSize(None))?;
            if count == 0 || suffix == 0 {
                return Ok(DOMString::from_owned_units(Vec::new()));
            }
            if suffix < offset {
                // Find the scalar containing the first requested unit. If it starts
                // one unit earlier, skip only its high surrogate, not the whole pair.
                for (byte, c) in text.char_indices().rev() {
                    end -= c.len_utf16();
                    if end <= offset {
                        let units = text[byte..].encode_utf16().skip(offset - end);
                        return Ok(DOMString::from_owned_units(units.take(count).collect()));
                    }
                }
            }
        }
        let mut units = text.encode_utf16();
        if offset != 0 && units.nth(offset - 1).is_none() {
            return Err(Error::IndexSize(None));
        }
        Ok(DOMString::from_owned_units(units.take(count).collect()))
    }

    /// <https://dom.spec.whatwg.org/#dom-characterdata-appenddata>
    fn AppendData(&self, cx: &mut JSContext, data: DOMString) {
        self.queue_mutation_record(None);
        let length = self.utf16_length.get().and_then(|old| {
            old.checked_add(u32::try_from(data.len_utf16().0).ok()?)
        });
        self.data.borrow_mut().append(&data.into());
        self.finish_append();
        self.content_changed(cx, length);
    }

    /// <https://dom.spec.whatwg.org/#dom-characterdata-insertdata>
    fn InsertData(&self, cx: &mut JSContext, offset: u32, arg: DOMString) -> ErrorResult {
        // > The insertData(offset, data) method steps are to replace data of this with offset, 0, and data.
        self.ReplaceData(cx, offset, 0, arg)
    }

    /// <https://dom.spec.whatwg.org/#dom-characterdata-deletedata>
    fn DeleteData(&self, cx: &mut JSContext, offset: u32, count: u32) -> ErrorResult {
        // > The deleteData(offset, count) method steps are to replace data of this with offset, count, and the empty string.
        self.ReplaceData(cx, offset, count, DOMString::new())
    }

    /// <https://dom.spec.whatwg.org/#dom-characterdata-replacedata>
    fn ReplaceData(
        &self,
        cx: &mut JSContext,
        offset: u32,
        count: u32,
        arg: DOMString,
    ) -> ErrorResult {
        let start = offset as usize;
        let length = self.Length() as usize;
        if start > length {
            return Err(Error::IndexSize(None));
        }
        let removed = (count as usize).min(length - start);
        if start == 0 && removed == length {
            self.SetData(cx, arg);
            return Ok(());
        }
        let end = start + removed;
        let inserted = arg.len_utf16().0;
        self.queue_mutation_record(None);
        {
            let mut data = self.data.borrow_mut();
            // Walk from the closer end. A boundary inside a surrogate pair
            // has no corresponding UTF-8 byte offset.
            let byte_offset = |text: &str, units: usize, offset: usize| -> Option<usize> {
                let suffix = units - offset;
                let from_end = suffix < offset;
                if text.len() == units || (!from_end && text.as_bytes()[..offset].is_ascii()) {
                    return Some(offset);
                }
                if from_end && text.as_bytes()[text.len() - suffix..].is_ascii() {
                    return Some(text.len() - suffix);
                }
                // On the second lookup, keep the original ASCII flank shortcut
                // if using the nearer boundary reversed the walk direction.
                if units < length && start <= length / 2 && end > length / 2 {
                    if start <= length - end && !from_end &&
                        text.as_bytes()[text.len() - suffix..].is_ascii()
                    {
                        return Some(text.len() - suffix);
                    }
                    if start > length - end && from_end && text.as_bytes()[..offset].is_ascii() {
                        return Some(offset);
                    }
                }
                let mut remaining = offset.min(suffix);
                let mut chars = text.chars();
                while remaining > 0 {
                    let c = if from_end { chars.next_back()? } else { chars.next()? };
                    remaining = remaining.checked_sub(c.len_utf16())?;
                }
                let rest = chars.as_str().len();
                Some(if from_end { rest } else { text.len() - rest })
            };
            // Resolve the nearer boundary first. On the remaining slice the
            // second walk spans at most the removed units, even at the midpoint.
            let byte_range = |text: &str| -> Option<std::ops::Range<usize>> {
                if text.len() == length {
                    return Some(start..end);
                }
                if start <= length - end {
                    let first = byte_offset(text, length, start)?;
                    let width = byte_offset(&text[first..], length - start, removed)?;
                    Some(first..first + width)
                } else {
                    let last = byte_offset(text, length, end)?;
                    let first = byte_offset(&text[..last], end, start)?;
                    Some(first..last)
                }
            };
            // Decode only the inserted text when both endpoints are scalar boundaries.
            let wide = arg.wide_units();
            if let TextData::Utf8(text) = &mut *data
                && let Some(range) = byte_range(text)
                && let Ok(decoded) = wide.as_deref().map(String::from_utf16).transpose()
            {
                if let Some(decoded) = decoded {
                    text.replace_range(range, &decoded);
                } else {
                    text.replace_range(range, &arg.str());
                }
            } else if let TextData::Unpaired(raw) = &mut *data
                && wide.is_none()
                && inserted != 0
                && !raw.units[start..end].iter().any(|unit| matches!(unit, 0xd800..=0xdfff))
                && let Some(range) = byte_range(&raw.text)
            {
                // Replacing scalar text with nonempty UTF-8 cannot join two lone
                // surrogates or change their count. Update both views in place.
                let replacement = arg.str();
                raw.text.replace_range(range, &replacement);
                raw.units.splice(start..end, replacement.encode_utf16());
            } else if let TextData::Utf8(text) = &mut *data
                && removed == 0
                && inserted != 0
                && wide.is_none()
                && start > 0
                && start < length
                && let Some(first) = byte_offset(text, length, start - 1)
            {
                // A scalar insertion missed the UTF-8 path only because it split
                // a pair. Keep the layout string and materialize exact units once.
                let replacement = arg.str();
                let mut units = Vec::with_capacity(length + inserted);
                units.extend(text.encode_utf16());
                units.splice(start..start, replacement.encode_utf16());
                text.reserve_exact(replacement.len() + 2);
                text.replace_range(first..first + 4, &format!("\u{fffd}{}\u{fffd}", &*replacement));
                *data = TextData::Unpaired(Box::new(UnpairedText {
                    text: std::mem::take(text),
                    units,
                    lone_surrogates: 2,
                }));
            } else if let TextData::Unpaired(raw) = &mut *data
                && inserted == 0
                && removed != 0
                && raw.lone_surrogates == 2
                && start > 0
                && end < length
                && let high @ 0xd800..=0xdbff = raw.units[start - 1]
                && let low @ 0xdc00..=0xdfff = raw.units[end]
                && !raw.units[start..end].iter().any(|unit| matches!(unit, 0xd800..=0xdfff))
                && let Some(first) = byte_offset(&raw.text, length, start - 1)
                && let Some(last) = byte_offset(&raw.text, length, end + 1)
            {
                // Removing a scalar gap joins the only two lone halves. Discard
                // the exact units without cloning or decoding the entire node.
                let pair = char::decode_utf16([high, low]).next().unwrap().unwrap();
                raw.text.replace_range(first..last, pair.encode_utf8(&mut [0; 4]));
                if raw.text.len() < raw.text.capacity() / 2 {
                    raw.text.shrink_to_fit();
                }
                *data = TextData::Utf8(std::mem::take(&mut raw.text));
            } else {
                let mut units = data.units();
                if let Some(replacement) = wide {
                    units.splice(start..end, replacement.iter().copied());
                } else {
                    units.splice(start..end, arg.str().encode_utf16());
                }
                *data = TextData::from_units(Cow::Owned(units));
            }
        }
        // Steps 8-11.
        let node = self.upcast::<Node>();
        if !node.ranges_is_empty() {
            node.ranges()
                .replace_code_units(node, offset, removed as u32, inserted as u32);
        }
        self.content_changed(cx, Some((length - removed + inserted) as u32));
        Ok(())
    }

    /// <https://dom.spec.whatwg.org/#dom-childnode-before>
    fn Before(&self, cx: &mut JSContext, nodes: Vec<NodeOrString>) -> ErrorResult {
        self.upcast::<Node>().before(cx, nodes)
    }

    /// <https://dom.spec.whatwg.org/#dom-childnode-after>
    fn After(&self, cx: &mut JSContext, nodes: Vec<NodeOrString>) -> ErrorResult {
        self.upcast::<Node>().after(cx, nodes)
    }

    /// <https://dom.spec.whatwg.org/#dom-childnode-replacewith>
    fn ReplaceWith(&self, cx: &mut JSContext, nodes: Vec<NodeOrString>) -> ErrorResult {
        self.upcast::<Node>().replace_with(cx, nodes)
    }

    /// <https://dom.spec.whatwg.org/#dom-childnode-remove>
    fn Remove(&self, cx: &mut JSContext) {
        self.upcast::<Node>().remove_self(cx);
    }

    /// <https://dom.spec.whatwg.org/#dom-nondocumenttypechildnode-previouselementsibling>
    fn GetPreviousElementSibling(&self) -> Option<DomRoot<Element>> {
        self.upcast::<Node>().previous_element_sibling()
    }

    /// <https://dom.spec.whatwg.org/#dom-nondocumenttypechildnode-nextelementsibling>
    fn GetNextElementSibling(&self) -> Option<DomRoot<Element>> {
        self.upcast::<Node>().next_element_sibling()
    }
}

impl<'dom> LayoutDom<'dom, CharacterData> {
    #[expect(unsafe_code)]
    #[inline]
    pub(crate) fn data_for_layout(self) -> &'dom str {
        unsafe { self.unsafe_get().data.borrow_for_layout().text() }
    }
}
