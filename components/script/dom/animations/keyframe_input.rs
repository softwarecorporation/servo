/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! <https://drafts.csswg.org/web-animations-1/#processing-a-keyframes-argument>

use cssparser::{Parser, ParserInput};
use js::context::{JSContext, RawJSContext};
use js::conversions::{ConversionResult, FromJSValConvertible};
use js::jsapi::JSObject;
use js::jsval::{JSVal, ObjectValue};
use js::rust::HandleValue;
use js::v8_glue::{record, string_to_jsval};
use script_bindings::codegen::GenericUnionTypes::UnrestrictedDoubleOrString;
use script_bindings::conversions::StringificationBehavior;
use style::parser::Parse;
use style::properties::{
    Importance, PropertyDeclarationBlock, PropertyId, SourcePropertyDeclaration,
    parse_one_declaration_into,
};
use style::stylesheets::{CssRuleType, Origin, UrlExtraData};
use style::values::computed::TimingFunction;
use style::values::generics::easing::TimingKeyword;
use style::values::specified::animation::TimelineRangeName;
use style::values::specified::easing::TimingFunction as SpecifiedTimingFunction;
use style::values::specified::{NumberOrPercentage, Percentage};
use style_traits::ParsingMode;

use super::super::sample::Keyframes;
use crate::css::parser_context_for_document;
use crate::dom::bindings::codegen::Bindings::CSSNumericValueBinding::CSSNumericValueMethods;
use crate::dom::bindings::codegen::Bindings::CSSUnitValueBinding::CSSUnitValueMethods;
pub(crate) use crate::dom::bindings::codegen::Bindings::KeyframeEffectBinding::CompositeOperationOrAuto as Composite;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::css::cssnumericvalue::CSSNumericValue;
use crate::dom::window::Window;

/// Specified CSS values stay unresolved until layout supplies the target style.
#[derive(Clone, MallocSizeOf)]
pub(crate) struct Keyframe {
    pub(crate) offset: Option<f64>,
    pub(crate) computed_offset: f64,
    #[ignore_malloc_size_of = "Stylo timing function"]
    pub(crate) easing: TimingFunction,
    pub(crate) composite: Composite,
    pub(crate) declarations: PropertyDeclarationBlock,
    pub(super) properties: Vec<(String, String)>,
}

/// Named ranges have no position on a document timeline. Keep their original
/// order for getKeyframes(), outside the tracks used for spacing and sampling.
#[derive(MallocSizeOf)]
pub(crate) struct UnreachableKeyframe {
    pub(super) index: usize,
    #[ignore_malloc_size_of = "Inline range name"]
    pub(super) name: TimelineRangeName,
    pub(super) percent: Finite<f64>,
    pub(super) frame: Keyframe,
}

enum Offset {
    Scalar(UnrestrictedDoubleOrString),
    Range(Option<TimelineRangeName>, DomRoot<CSSNumericValue>),
}

#[expect(unsafe_code)]
impl FromJSValConvertible for Offset {
    type Config = ();

    unsafe fn from_jsval(
        cx: *mut RawJSContext,
        value: HandleValue,
        (): (),
    ) -> Result<ConversionResult<Self>, ()> {
        // The sequence converter supplies its live context for this call.
        let mut cx = unsafe { JSContext::from_raw_ptr(cx) };
        if !value.get().is_object() {
            return Ok(
                match UnrestrictedDoubleOrString::safe_from_jsval(&mut cx, value, ())? {
                    ConversionResult::Success(v) => ConversionResult::Success(Self::Scalar(v)),
                    ConversionResult::Failure(message) => ConversionResult::Failure(message),
                },
            );
        }

        // WebIDL reads offset before rangeName. Keep the native object until
        // processing: later getters can still change its percentage.
        let offset = record::get(value.get(), string_to_jsval("offset"))?;
        rooted!(&in(cx) let offset = offset);
        let ConversionResult::Success(number) =
            DomRoot::<CSSNumericValue>::safe_from_jsval(&mut cx, offset.handle(), ())?
        else {
            return Ok(ConversionResult::Failure(
                c"Expected a CSSNumericValue offset".into(),
            ));
        };
        let name = record::get(value.get(), string_to_jsval("rangeName"))?;
        let range = if name.is_undefined() {
            None
        } else {
            rooted!(&in(cx) let name = name);
            let name = match DOMString::safe_from_jsval(
                &mut cx,
                name.handle(),
                StringificationBehavior::Default,
            )? {
                ConversionResult::Success(name) => name,
                ConversionResult::Failure(message) => {
                    return Ok(ConversionResult::Failure(message));
                },
            };
            match &*name.str() {
                "none" => None,
                text => {
                    let Some(range) = crate::dom::viewtimeline::named_range(text) else {
                        return Ok(ConversionResult::Failure(
                            c"Invalid timeline range name".into(),
                        ));
                    };
                    Some(range)
                },
            }
        };
        Ok(ConversionResult::Success(Self::Range(range, number)))
    }
}

#[derive(Default)]
struct Input {
    composites: Vec<Composite>,
    easings: Vec<DOMString>,
    offsets: Vec<Option<Offset>>,
    properties: Vec<(String, PropertyId, Vec<DOMString>)>,
}

// Use the bridge's WebIDL sequence conversion, including its distinction between
// an absent iterator (try the scalar arm) and an exception (propagate it).
fn values<T: FromJSValConvertible>(
    cx: &mut JSContext,
    value: JSVal,
    indexed: bool,
    config: T::Config,
) -> Fallible<Vec<T>>
where
    T::Config: Clone,
{
    rooted!(&in(cx) let value = value);
    if indexed && value.get().is_object() {
        if let ConversionResult::Success(list) =
            Vec::<T>::safe_from_jsval(cx, value.handle(), config.clone())
                .map_err(|_| Error::JSFailed)?
        {
            return Ok(list);
        }
    }
    match T::safe_from_jsval(cx, value.handle(), config).map_err(|_| Error::JSFailed)? {
        ConversionResult::Success(item) => Ok(vec![item]),
        ConversionResult::Failure(message) => Err(Error::Type(message.into_owned())),
    }
}

fn property_id(name: &str) -> Option<PropertyId> {
    let css = match name {
        "offset" | "easing" | "composite" | "float" => return None,
        "cssFloat" => "float".to_owned(),
        "cssOffset" => "offset".to_owned(),
        name if name.starts_with("--") => name.to_owned(),
        name if name.contains('-') || name.starts_with(|c: char| c.is_ascii_uppercase()) => {
            return None;
        },
        _ => {
            let mut css = String::new();
            for c in name.chars() {
                if c.is_ascii_uppercase() {
                    css.push('-');
                }
                css.push(c.to_ascii_lowercase());
            }
            css
        },
    };
    PropertyId::parse_enabled_for_all_content(&css)
        .ok()
        .filter(PropertyId::is_animatable)
}

impl Input {
    fn read(cx: &mut JSContext, object: JSVal, indexed: bool) -> Fallible<Self> {
        if object.is_null_or_undefined() {
            return Ok(Self::default());
        }
        if !object.is_object() {
            return Err(Error::Type(c"A keyframe must be an object".to_owned()));
        }

        // Dictionary members use ordinary Get, before enumerating CSS properties.
        let member = |name| record::get(object, string_to_jsval(name)).map_err(|_| Error::JSFailed);
        let mut input = Self::default();
        let composite = member("composite")?;
        if !composite.is_undefined() {
            // Convert each enum before requesting the next observable iterator value.
            input.composites = values(cx, composite, indexed, ())?;
        }
        let easing = member("easing")?;
        if !easing.is_undefined() {
            input.easings = values(cx, easing, indexed, StringificationBehavior::Default)?;
        }
        let offset = member("offset")?;
        if !offset.is_undefined() {
            input.offsets = values(cx, offset, indexed, ())?;
        }

        let mut names = Vec::new();
        for key in record::own_keys(object).map_err(|_| Error::JSFailed)? {
            if !key.is_string() || !record::enumerable(object, key).map_err(|_| Error::JSFailed)? {
                continue;
            }
            rooted!(&in(cx) let name = key);
            let name = DOMString::from_js_string(cx, name.handle()).map_err(|_| Error::JSFailed)?;
            let name = name.str().to_string();
            if let Some(id) = property_id(&name) {
                names.push((name, key, id));
            }
        }
        names.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, key, id) in names {
            let value = record::get(object, key).map_err(|_| Error::JSFailed)?;
            let list = values(cx, value, indexed, StringificationBehavior::Default)?;
            input.properties.push((name, id, list));
        }
        Ok(input)
    }
}

// Read each dictionary *before* requesting the next iterator value. A generator
// can mutate and yield the same object repeatedly.
#[expect(unsafe_code)]
impl FromJSValConvertible for Input {
    type Config = ();

    unsafe fn from_jsval(
        cx: *mut RawJSContext,
        value: HandleValue,
        (): (),
    ) -> Result<ConversionResult<Self>, ()> {
        // The sequence converter passes its live context for this synchronous call.
        let mut cx = unsafe { JSContext::from_raw_ptr(cx) };
        match Self::read(&mut cx, value.get(), false) {
            Ok(input) => Ok(ConversionResult::Success(input)),
            Err(Error::Type(message)) => Ok(ConversionResult::Failure(message.into())),
            Err(_) => Err(()),
        }
    }
}

/// Distribute unspecified offsets between their nearest specified neighbors.
fn space(frames: &mut [Keyframe]) -> Fallible<()> {
    let Some(last) = frames.len().checked_sub(1) else {
        return Ok(());
    };
    let mut previous = 0.0;
    for offset in frames.iter().filter_map(|frame| frame.offset) {
        if !(previous..=1.0).contains(&offset) {
            return Err(Error::Type(
                c"Offsets must be nondecreasing and in [0, 1]".to_owned(),
            ));
        }
        previous = offset;
    }
    frames[0].computed_offset = frames[0]
        .offset
        .unwrap_or(if last == 0 { 1.0 } else { 0.0 });
    let mut start = 0;
    for end in 1..=last {
        if frames[end].offset.is_none() && end != last {
            continue;
        }
        let a = frames[start].computed_offset;
        let b = frames[end].offset.unwrap_or(1.0);
        for index in start + 1..end {
            frames[index].computed_offset =
                a + (b - a) * (index - start) as f64 / (end - start) as f64;
        }
        frames[end].computed_offset = b;
        start = end;
    }
    Ok(())
}

pub(super) fn process(
    cx: &mut JSContext,
    window: &Window,
    object: *mut JSObject,
) -> Fallible<Keyframes> {
    if object.is_null() {
        return Ok(Keyframes::default());
    }
    rooted!(&in(cx) let object = ObjectValue(object));
    let (inputs, indexed) = match Vec::<Input>::safe_from_jsval(cx, object.handle(), ())
        .map_err(|_| Error::JSFailed)?
    {
        ConversionResult::Success(inputs) => (inputs, false),
        ConversionResult::Failure(_) => (vec![Input::read(cx, object.get(), true)?], true),
    };

    let document = window.Document();
    let url = UrlExtraData(document.base_url().get_arc());
    let context =
        parser_context_for_document(&document, CssRuleType::Keyframe, ParsingMode::DEFAULT, &url);
    let mut frames = Vec::new();
    let mut unreachable = Vec::new();
    for input in inputs {
        // Merge indexed lists at equal provisional positions, not at equal
        // explicit offsets. Sequence entries (including empty ones) stay distinct.
        let mut entries = Vec::new();
        let mut has_logical = false;
        for (name, id, list) in input.properties {
            // Expansion runs after the getters. Longhands beat shorthands,
            // then physical beats logical, then narrower wins. Only sampling
            // knows which sides overlap in the target's writing mode.
            let (logical, breadth) = match id.as_shorthand() {
                Ok(shorthand) => (
                    shorthand.longhands().any(|id| id.is_logical()),
                    shorthand.longhands().count(),
                ),
                Err(property) => (property.is_logical(), 0),
            };
            has_logical |= logical;
            let priority = (breadth == 0, !logical, std::cmp::Reverse(breadth));
            let len = list.len();
            for (index, value) in list.into_iter().enumerate() {
                let position = if len == 1 {
                    1.0
                } else {
                    index as f64 / (len - 1) as f64
                };
                entries.push((position, priority, id.clone(), name.clone(), value));
            }
        }
        entries.sort_by_key(|(position, priority, ..)| (position.to_bits(), *priority));
        // Validate even surplus easings and easings on an empty input.
        let mut easings = Vec::new();
        for easing in input.easings {
            let text = easing.str();
            let mut source = ParserInput::new(&text);
            let parsed = Parser::new(&mut source)
                .parse_entirely(|parser| SpecifiedTimingFunction::parse(&context, parser))
                .map_err(|_| Error::Type(c"Invalid keyframe easing".to_owned()))?;
            easings.push(parsed.to_computed_value_without_context());
        }
        if easings.is_empty() {
            easings.push(TimingFunction::Keyword(TimingKeyword::Linear));
        }
        let mut composites = input.composites;
        if composites.is_empty() {
            composites.push(Composite::Auto);
        }
        let mut entries = entries.into_iter().peekable();
        let mut index = 0;
        while entries.peek().is_some() || (!indexed && index == 0) || index < input.offsets.len() {
            let position = entries.peek().map(|entry| entry.0);
            let mut declarations = PropertyDeclarationBlock::new();
            let mut properties = Vec::new();
            while let Some((_, (_, _, breadth), id, name, value)) =
                entries.next_if(|entry| Some(entry.0) == position)
            {
                let mut parsed = SourcePropertyDeclaration::default();
                if parse_one_declaration_into(
                    &mut parsed,
                    id.clone(),
                    &value.str(),
                    Origin::Author,
                    &url,
                    None,
                    ParsingMode::DEFAULT,
                    document.quirks_mode(),
                    // Script keyframes accept animatable style properties, including
                    // shorthands like place-self that Stylo excludes from @keyframes.
                    CssRuleType::Style,
                )
                .is_ok()
                {
                    declarations.extend(parsed.drain(), Importance::Normal);
                    // Serialize before later longhands overwrite parts of this shorthand.
                    let mut css = String::new();
                    declarations.property_value_to_css(&id, &mut css).unwrap();
                    properties.push((breadth, name, css));
                }
            }
            // getKeyframes() exposes the original breadth / IDL name order,
            // not the order in which conflicting declarations were expanded.
            if has_logical {
                properties.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            }
            let properties = properties.into_iter().map(|(_, name, css)| (name, css)).collect();
            let mut range = None;
            let offset = match input.offsets.get(index).and_then(Option::as_ref) {
                None => None,
                Some(Offset::Range(name, number)) => {
                    let percent = number.To(cx, USVString("percent".into()))?.Value();
                    if let Some(name) = name {
                        range = Some((*name, percent));
                        None
                    } else {
                        Some(*percent / 100.0)
                    }
                },
                Some(Offset::Scalar(UnrestrictedDoubleOrString::UnrestrictedDouble(n))) => Some(*n),
                Some(Offset::Scalar(UnrestrictedDoubleOrString::String(text))) => {
                    let text = text.str();
                    let mut source = ParserInput::new(&text);
                    let mut parser = Parser::new(&mut source);
                    let invalid = || Error::Type(c"Invalid keyframe offset".to_owned());
                    if let Ok(name) = parser.try_parse(TimelineRangeName::parse) {
                        let percent = parser
                            .parse_entirely(|p| Percentage::parse(&context, p))
                            .ok()
                            .and_then(|p| p.resolve())
                            .and_then(|p| Finite::new(f64::from(p) * 100.0))
                            .ok_or_else(invalid)?;
                        range = Some((name, percent));
                        None
                    } else {
                        parser.skip_whitespace();
                        let start = parser.position();
                        let (value, token) = parser
                            .parse_entirely(|p| {
                                NumberOrPercentage::parse(&context, p)
                                    .map(|value| (value, p.slice_from(start)))
                            })
                            .map_err(|_| invalid())?;
                        // Stylo stores numbers as f32. Keep literals at WebIDL double
                        // precision so equal string and numeric offsets stay equal.
                        let literal = token.strip_suffix('%').map_or_else(
                            || token.parse::<f64>().ok(),
                            |n| n.parse::<f64>().ok().map(|v| v / 100.0),
                        );
                        Some(match literal {
                            Some(number) => number,
                            None => f64::from(
                                value
                                    .to_computed_value_without_context()
                                    .map_err(|_| invalid())?
                                    .value(),
                            ),
                        })
                    }
                },
            };
            // Parse unused indexed offsets for syntax and units, but only
            // check numeric bounds and spacing for offsets assigned to frames.
            if indexed && position.is_none() {
                index += 1;
                continue;
            }
            let frame = Keyframe {
                offset,
                computed_offset: 0.0,
                easing: easings[index % easings.len()].clone(),
                composite: composites[index % composites.len()],
                declarations,
                properties,
            };
            if let Some((name, percent)) = range {
                unreachable.push(UnreachableKeyframe {
                    index: frames.len() + unreachable.len(),
                    name,
                    percent,
                    frame,
                });
            } else {
                frames.push(frame);
            }
            index += 1;
        }
    }
    space(&mut frames)?;
    Ok(Keyframes::new(frames, unreachable))
}
