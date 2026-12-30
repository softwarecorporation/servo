/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, Ref, RefCell};
use std::rc::Rc;

use cssparser::{Parser, ParserInput};
use dom_struct::dom_struct;
use fonts::{
    CSSFontFaceDescriptors, FontContext, FontContextWebFontMethods, FontTemplate,
    FontTemplateDescriptor, LowercaseFontFamilyName,
};
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::cell::DomRefCell;
use script_bindings::domstring::StringView;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto};
use style::font_face::{DescriptorId, SourceList};
use style::properties::font_face::Descriptors;
use style::stylesheets::{CssRuleType, UrlExtraData};
use style::values::computed::font::{FamilyName, FontFamilyNameSyntax};
use style_traits::{ParsingMode, ToCss};

use crate::css::{parser_context_for_anonymous_content, parser_context_for_document};
use crate::dom::bindings::codegen::Bindings::FontFaceBinding::{
    FontFaceDescriptors, FontFaceLoadStatus, FontFaceMethods,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::codegen::UnionTypes;
use crate::dom::bindings::codegen::UnionTypes::StringOrArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::css::fontfaceset::FontFaceSet;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::Promise;
use crate::dom::window::Window;
use crate::script_runtime::CanGc;

/// Borrow the query text once for all matching variants. Keep lone surrogates intact.
pub(super) enum FontText<'a> {
    Wide(Ref<'a, [u16]>),
    Utf8(StringView<'a>),
}

impl<'a> FontText<'a> {
    pub(super) fn new(text: &'a DOMString) -> Self {
        match text.wide_units() {
            Some(units) => Self::Wide(units),
            None => Self::Utf8(text.str()),
        }
    }
}

/// <https://drafts.csswg.org/css-font-loading/#fontface-interface>
#[dom_struct]
pub struct FontFace {
    reflector: Reflector,
    status: Cell<FontFaceLoadStatus>,
    family_name: DomRefCell<DOMString>,
    descriptors: DomRefCell<FontFaceDescriptors>,
    #[no_trace = "Parsed font descriptors contain no managed objects"]
    parsed: RefCell<Option<CSSFontFaceDescriptors>>,

    /// Same-origin documents can register the same face in more than one set.
    font_face_sets: DomRefCell<Vec<Dom<FontFaceSet>>>,

    /// This holds the [`FontTemplate`] resulting from loading this `FontFace`, to be used when the
    /// `FontFace` is added to the global `FontFaceSet` and thus the `[FontContext]`.
    //
    // TODO: This could potentially share the `FontTemplateRef` created by `FontContext`, rather
    // than having its own copy of the template.
    #[no_trace = "Does not contain managed objects"]
    template: RefCell<Option<(LowercaseFontFamilyName, FontTemplate)>>,

    #[no_trace = "Does not contain managed objects"]
    /// <https://drafts.csswg.org/css-font-loading/#m-fontface-urls-slot>
    urls: DomRefCell<Option<SourceList>>,

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-fontstatuspromise-slot>
    #[conditional_malloc_size_of]
    font_status_promise: Rc<Promise>,
}

/// Parse each WebIDL value independently so it cannot introduce another declaration.
fn parse_font_face_descriptors(
    global: &GlobalScope,
    family_name: &DOMString,
    sources: Option<&DOMString>,
    input_descriptors: &FontFaceDescriptors,
) -> Fallible<Descriptors> {
    let url_data = UrlExtraData(global.api_base_url().get_arc());
    let document = global.downcast::<Window>().map(WindowMethods::Document);
    let parser_context = if let Some(document) = document.as_ref() {
        parser_context_for_document(
            document,
            CssRuleType::FontFace,
            ParsingMode::DEFAULT,
            &url_data,
        )
    } else {
        parser_context_for_anonymous_content(CssRuleType::FontFace, ParsingMode::DEFAULT, &url_data)
    };

    let FontFaceDescriptors {
        ascentOverride,
        descentOverride,
        display,
        featureSettings,
        lineGapOverride,
        stretch,
        style,
        unicodeRange,
        variationSettings,
        weight,
    } = input_descriptors;

    let mut parsed = Descriptors::default();
    let mut set = |id, value: &DOMString| {
        let value = value.str();
        let mut input = ParserInput::new(&value);
        parsed
            .set(id, &parser_context, &mut Parser::new(&mut input))
            .map_err(|_| Error::Syntax(None))
    };
    for (id, value) in [
        (DescriptorId::AscentOverride, ascentOverride),
        (DescriptorId::DescentOverride, descentOverride),
        (DescriptorId::FontDisplay, display),
        (DescriptorId::FontFeatureSettings, featureSettings),
        (DescriptorId::FontStretch, stretch),
        (DescriptorId::FontStyle, style),
        (DescriptorId::FontVariationSettings, variationSettings),
        (DescriptorId::FontWeight, weight),
        (DescriptorId::LineGapOverride, lineGapOverride),
        (DescriptorId::UnicodeRange, unicodeRange),
    ] {
        set(id, value)?;
    }
    if let Some(source) = sources {
        set(DescriptorId::Src, source)?;
    }
    // Treat invalid names, generics and significant whitespace as literal names.
    let name = family_name.str();
    if set(DescriptorId::FontFamily, family_name).is_err() ||
        parsed.font_family.as_ref().is_some_and(|family| {
            family.syntax == FontFamilyNameSyntax::Identifiers &&
                (name.trim() != name.as_ref() ||
                    name.contains("  ") ||
                    name.contains(['\t', '\r', '\n', '\x0c']))
        })
    {
        parsed.font_family = Some(FamilyName {
            name: name.as_ref().into(),
            syntax: FontFamilyNameSyntax::Quoted,
        });
    }
    if let Some(sources) = &mut parsed.src {
        sources
            .0
            .retain(|source| FontContext::is_supported_web_font_source(&source));
        if sources.0.is_empty() {
            return Err(Error::Syntax(None));
        }
    }
    Ok(parsed)
}

fn serialize_parsed_descriptors(descriptors: &Descriptors) -> FontFaceDescriptors {
    // Stylesheet rules can omit descriptors that the JS constructor supplies by default.
    fn css<T: ToCss>(value: &Option<T>, default: &str) -> DOMString {
        value
            .as_ref()
            .map_or_else(|| default.into(), |value| value.to_css_string().into())
    }
    FontFaceDescriptors {
        ascentOverride: css(&descriptors.ascent_override, "normal"),
        descentOverride: css(&descriptors.descent_override, "normal"),
        display: css(&descriptors.font_display, "auto"),
        featureSettings: css(&descriptors.font_feature_settings, "normal"),
        lineGapOverride: css(&descriptors.line_gap_override, "normal"),
        stretch: css(&descriptors.font_stretch, "normal"),
        style: css(&descriptors.font_style, "normal"),
        unicodeRange: css(&descriptors.unicode_range, "U+0-10FFFF"),
        variationSettings: css(&descriptors.font_variation_settings, "normal"),
        weight: css(&descriptors.font_weight, "normal"),
    }
}

impl FontFace {
    /// Construct a [`FontFace`] to be used in the case of failure in parsing the
    /// font face descriptors.
    fn new_failed_font_face(cx: &mut JSContext, global: &GlobalScope) -> Self {
        let font_status_promise = Promise::new(cx, global);
        // If any of them fail to parse correctly, reject font face’s [[FontStatusPromise]] with a
        // DOMException named "SyntaxError"
        font_status_promise.reject_error(cx, Error::Syntax(None));

        // set font face’s corresponding attributes to the empty string, and set font face’s status
        // attribute to "error"
        Self {
            reflector: Reflector::new(),
            font_face_sets: Default::default(),
            font_status_promise,
            family_name: DomRefCell::default(),
            parsed: RefCell::default(),
            urls: Default::default(),
            descriptors: DomRefCell::new(FontFaceDescriptors {
                ascentOverride: DOMString::new(),
                descentOverride: DOMString::new(),
                display: DOMString::new(),
                featureSettings: DOMString::new(),
                lineGapOverride: DOMString::new(),
                stretch: DOMString::new(),
                style: DOMString::new(),
                unicodeRange: DOMString::new(),
                variationSettings: DOMString::new(),
                weight: DOMString::new(),
            }),
            status: Cell::new(FontFaceLoadStatus::Error),
            template: RefCell::default(),
        }
    }

    /// <https://drafts.csswg.org/css-font-loading/#font-face-constructor>
    ///
    /// If `source` is none then the `FontFace` is being constructed from an `ArrayBuffer`.
    /// The `ArrayBuffer` itself is not relevant for this function.
    fn new_inherited(
        cx: &mut JSContext,
        global: &GlobalScope,
        family_name: DOMString,
        source: Option<&DOMString>,
        descriptors: &FontFaceDescriptors,
    ) -> Self {
        // Step 1. Parse the family argument, and the members of the descriptors argument,
        // according to the grammars of the corresponding descriptors of the CSS @font-face rule If
        // the source argument is a CSSOMString, parse it according to the grammar of the CSS src
        // descriptor of the @font-face rule.
        let parse_result = parse_font_face_descriptors(global, &family_name, source, descriptors);

        let Ok(parsed) = parse_result else {
            // If any of them fail to parse correctly, reject font face’s
            // [[FontStatusPromise]] with a DOMException named "SyntaxError", set font face’s
            // corresponding attributes to the empty string, and set font face’s status attribute
            // to "error".
            return Self::new_failed_font_face(cx, global);
        };
        Self::from_descriptors(cx, global, parsed)
    }

    pub(super) fn from_stylesheet(
        cx: &mut JSContext,
        global: &GlobalScope,
        descriptors: Descriptors,
    ) -> DomRoot<Self> {
        let face = Self::from_descriptors(cx, global, descriptors);
        face.font_status_promise.set_promise_is_handled(cx);
        reflect_dom_object_with_proto(Box::new(face), global, None, CanGc::from_cx(cx))
    }

    fn from_descriptors(cx: &mut JSContext, global: &GlobalScope, mut parsed: Descriptors) -> Self {
        // Set its internal [[FontStatusPromise]] slot to a fresh pending Promise object.
        let font_status_promise = Promise::new(cx, global);

        let sources = parsed.src.take();

        // Let font face be a fresh FontFace object.
        Self {
            reflector: Reflector::new(),

            // Set font face’s status attribute to "unloaded".
            status: Cell::new(FontFaceLoadStatus::Unloaded),

            // Set font face’s corresponding attributes to the serialization of the parsed values.
            descriptors: DomRefCell::new(serialize_parsed_descriptors(&parsed)),

            font_face_sets: Default::default(),
            family_name: DomRefCell::new(parsed.font_family.to_css_string().into()),
            parsed: RefCell::new(Some((&parsed).into())),
            urls: DomRefCell::new(sources),
            template: RefCell::default(),
            font_status_promise,
        }
    }

    /// <https://drafts.csswg.org/css-font-loading/#font-face-constructor>
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        font_family: DOMString,
        source: StringOrArrayBufferViewOrArrayBuffer,
        descriptors: &FontFaceDescriptors,
    ) -> DomRoot<Self> {
        let url_source = if let StringOrArrayBufferViewOrArrayBuffer::String(source) = &source {
            Some(source)
        } else {
            None
        };

        // Step 1: Let font face be a fresh FontFace object. Set font face’s status attribute to
        // "unloaded", Set its internal [[FontStatusPromise]] slot to a fresh pending Promise
        // object.
        //
        // Parse the family argument, and the members of the descriptors argument, according to
        // the grammars of the corresponding descriptors of the CSS @font-face rule. If the
        // source argument is a CSSOMString, parse it according to the grammar of the CSS src
        // descriptor of the @font-face rule. If any of them fail to parse correctly, reject
        // font face’s [[FontStatusPromise]] with a DOMException named "SyntaxError", set font
        // face’s corresponding attributes to the empty string, and set font face’s status
        // attribute to "error". Otherwise, set font face’s corresponding attributes to the
        // serialization of the parsed values.
        //
        // Return font face. If font face’s status is "error", terminate this algorithm;
        // otherwise, complete the rest of these steps asynchronously.
        //
        // TODO: The rest of the algorithm is run synchronously currently.
        let font_face = reflect_dom_object_with_proto(
            Box::new(Self::new_inherited(
                cx,
                global,
                font_family,
                url_source,
                descriptors,
            )),
            global,
            proto,
            CanGc::from_cx(cx),
        );

        if font_face.Status() == FontFaceLoadStatus::Error {
            return font_face;
        }

        // Step 2. If the source argument was a BufferSource, set font face’s internal
        // [[Data]] slot to the passed argument.
        // Step 3. If font face’s [[Data]] slot is not null, queue a task to run the following steps
        // synchronously:
        let font_face_bytes = match source {
            StringOrArrayBufferViewOrArrayBuffer::String(_) => {
                return font_face;
            },
            StringOrArrayBufferViewOrArrayBuffer::ArrayBufferView(view) => view.to_vec(),
            StringOrArrayBufferViewOrArrayBuffer::ArrayBuffer(buffer) => buffer.to_vec(),
        };

        let trusted_font_face = Trusted::new(&*font_face);
        let trusted_global = Trusted::new(global);
        global
            .task_manager()
            .font_loading_task_source()
            .queue(task!(
                load_font_from_arraybuffer: move |cx| {
                    let font_face = trusted_font_face.root();
                    let global = trusted_global.root();

                    font_face.load_from_data(cx, &global, font_face_bytes);
                }
            ));

        font_face
    }

    /// Step 3 of <https://drafts.csswg.org/css-font-loading/#font-face-constructor>
    fn load_from_data(&self, cx: &mut JSContext, global: &GlobalScope, data: Vec<u8>) {
        // Step 3.1 Set font face’s status attribute to "loading".
        self.status.set(FontFaceLoadStatus::Loading);

        // Step 3.2 For each FontFaceSet font face is in:
        self.notify_sets(cx);

        // Asynchronously, attempt to parse the data in it as a font. When this is completed,
        // successfully or not, queue a task to run the following steps synchronously:
        // FIXME: This is not asynchronous.
        let result = self.parsed.borrow().as_ref().and_then(|descriptors| {
            global
                .font_context()?
                .construct_web_font_from_data(&data, descriptors.clone())
        });

        if let Some(template) = result {
            // Step 1. If the load was successful, font face now represents the parsed font; fulfill font face’s
            // [[FontStatusPromise]] with font face, and set its status attribute to "loaded".
            self.font_status_promise.resolve_native(cx, &self);
            self.status.set(FontFaceLoadStatus::Loaded);
            *self.template.borrow_mut() = Some(template);
        } else {
            // Step 2. Otherwise, reject font face’s [[FontStatusPromise]] with a DOMException named "SyntaxError"
            // and set font face’s status attribute to "error".
            self.font_status_promise
                .reject_error(cx, Error::Syntax(None));
            self.status.set(FontFaceLoadStatus::Error);
        }
        self.notify_sets(cx);
    }

    fn notify_sets(&self, cx: &mut JSContext) {
        for set in self.font_face_sets.borrow().iter() {
            set.handle_font_face_status_changed(cx, self);
        }
    }

    pub(super) fn is_css_connected(&self) -> bool {
        // Refreshing a source set can detach this face, so release the membership borrow first.
        let sets: Vec<_> = self
            .font_face_sets
            .borrow()
            .iter()
            .map(|set| set.as_rooted())
            .collect();
        sets.iter().any(|set| set.contains_css_face(self))
    }

    pub(super) fn attach(&self, set: &FontFaceSet) {
        self.font_face_sets.borrow_mut().push(Dom::from_ref(set));
    }

    pub(super) fn template(&self) -> Option<(LowercaseFontFamilyName, FontTemplate)> {
        self.template.borrow().clone()
    }

    pub(super) fn template_id(&self) -> Option<uuid::Uuid> {
        self.template.borrow().as_ref()?.1.script_face_id
    }

    pub(super) fn detach(&self, set: &FontFaceSet, context: Option<&FontContext>) {
        self.font_face_sets
            .borrow_mut()
            .retain(|member| &**member != set);
        if let Some(context) = context &&
            let Some((family, template)) = self.template.borrow().as_ref()
        {
            context.remove_template_from_font_context(family, template);
        }
    }

    fn update_registration(&self, parsed: CSSFontFaceDescriptors) {
        let renamed = self.family_key().as_ref() != Some(&parsed.family_name);
        let family = parsed.family_name.clone();
        self.parsed.replace(Some(parsed));
        let mut loaded = self.template.borrow_mut();
        if let Some((old_family, template)) = loaded.as_mut() {
            let descriptor = self.layout_descriptor();
            if !renamed && descriptor == template.descriptor {
                return;
            }
            template.descriptor = descriptor;
            for set in self.font_face_sets.borrow().iter() {
                if let Some(context) = set.global().font_context() {
                    context.remove_template_from_font_context(old_family, template);
                    context.add_template_to_font_context(family.clone(), template.clone());
                }
            }
            *old_family = family;
        }
        for set in self.font_face_sets.borrow().iter() {
            if renamed {
                set.invalidate_families();
            } else {
                set.invalidate_selection();
            }
        }
    }

    /// Implements the body of the setter for the descriptor attributes of the [`FontFace`] interface.
    ///
    /// <https://drafts.csswg.org/css-font-loading/#fontface-interface>:
    /// On setting, parse the string according to the grammar for the corresponding @font-face
    /// descriptor. If it does not match the grammar, throw a SyntaxError; otherwise, set the attribute
    /// to the serialization of the parsed value.
    fn validate_and_set_descriptors(&self, new_descriptors: FontFaceDescriptors) -> ErrorResult {
        let global = self.global();
        let parsed_font_face_rule = parse_font_face_descriptors(
            &global,
            &self.family_name.borrow(),
            None,
            &new_descriptors,
        )?;

        *self.descriptors.borrow_mut() = serialize_parsed_descriptors(&parsed_font_face_rule);
        self.update_registration((&parsed_font_face_rule).into());
        Ok(())
    }

    pub(super) fn family_key(&self) -> Option<LowercaseFontFamilyName> {
        self.parsed
            .borrow()
            .as_ref()
            .map(|face| face.family_name.clone())
    }

    pub(super) fn matching_descriptor(&self) -> FontTemplateDescriptor {
        let parsed = self.parsed.borrow();
        let face = parsed
            .as_ref()
            .expect("Only parsed faces enter the family index");
        let mut descriptor = FontTemplateDescriptor::default();
        descriptor.override_matching_descriptors(face);
        descriptor
    }

    pub(super) fn layout_descriptor(&self) -> FontTemplateDescriptor {
        let mut descriptor = self.matching_descriptor();
        descriptor.unicode_range = self
            .parsed
            .borrow()
            .as_ref()
            .and_then(|face| face.unicode_range.clone());
        descriptor
    }

    pub(super) fn covers_text(&self, text: &FontText<'_>) -> bool {
        let parsed = self.parsed.borrow();
        let Some(ranges) = parsed.as_ref().and_then(|face| face.unicode_range.as_ref()) else {
            return true;
        };
        let covers = |codepoint| ranges.iter().any(|range| range.contains(&codepoint));
        match text {
            FontText::Wide(units) => char::decode_utf16(units.iter().copied()).any(|ch| {
                covers(
                    ch.map(u32::from)
                        .unwrap_or_else(|err| u32::from(err.unpaired_surrogate())),
                )
            }),
            FontText::Utf8(text) => text.chars().map(u32::from).any(covers),
        }
    }
}

impl FontFaceMethods<crate::DomTypeHolder> for FontFace {
    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-family>
    fn Family(&self) -> DOMString {
        self.family_name.borrow().clone()
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-family>
    fn SetFamily(&self, family_name: DOMString) -> ErrorResult {
        let descriptors = self.descriptors.borrow();
        let global = self.global();
        let rule = parse_font_face_descriptors(&global, &family_name, None, &descriptors)?;
        let parsed = CSSFontFaceDescriptors::from(&rule);
        if self.family_key().as_ref() != Some(&parsed.family_name) {
            self.update_registration(parsed);
        }
        *self.family_name.borrow_mut() = rule.font_family.to_css_string().into();
        Ok(())
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-style>
    fn Style(&self) -> DOMString {
        self.descriptors.borrow().style.clone()
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-style>
    fn SetStyle(&self, value: DOMString) -> ErrorResult {
        let mut new_descriptors = self.descriptors.borrow().clone();
        new_descriptors.style = value;
        self.validate_and_set_descriptors(new_descriptors)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-weight>
    fn Weight(&self) -> DOMString {
        self.descriptors.borrow().weight.clone()
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-weight>
    fn SetWeight(&self, value: DOMString) -> ErrorResult {
        let mut new_descriptors = self.descriptors.borrow().clone();
        new_descriptors.weight = value;
        self.validate_and_set_descriptors(new_descriptors)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-stretch>
    fn Stretch(&self) -> DOMString {
        self.descriptors.borrow().stretch.clone()
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-stretch>
    fn SetStretch(&self, value: DOMString) -> ErrorResult {
        let mut new_descriptors = self.descriptors.borrow().clone();
        new_descriptors.stretch = value;
        self.validate_and_set_descriptors(new_descriptors)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-unicoderange>
    fn UnicodeRange(&self) -> DOMString {
        self.descriptors.borrow().unicodeRange.clone()
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-unicoderange>
    fn SetUnicodeRange(&self, value: DOMString) -> ErrorResult {
        let mut new_descriptors = self.descriptors.borrow().clone();
        new_descriptors.unicodeRange = value;
        self.validate_and_set_descriptors(new_descriptors)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-featuresettings>
    fn FeatureSettings(&self) -> DOMString {
        self.descriptors.borrow().featureSettings.clone()
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-featuresettings>
    fn SetFeatureSettings(&self, value: DOMString) -> ErrorResult {
        let mut new_descriptors = self.descriptors.borrow().clone();
        new_descriptors.featureSettings = value;
        self.validate_and_set_descriptors(new_descriptors)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-variationsettings>
    fn VariationSettings(&self) -> DOMString {
        self.descriptors.borrow().variationSettings.clone()
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-variationsettings>
    fn SetVariationSettings(&self, value: DOMString) -> ErrorResult {
        let mut new_descriptors = self.descriptors.borrow().clone();
        new_descriptors.variationSettings = value;
        self.validate_and_set_descriptors(new_descriptors)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-display>
    fn Display(&self) -> DOMString {
        self.descriptors.borrow().display.clone()
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-display>
    fn SetDisplay(&self, value: DOMString) -> ErrorResult {
        let mut new_descriptors = self.descriptors.borrow().clone();
        new_descriptors.display = value;
        self.validate_and_set_descriptors(new_descriptors)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-ascentoverride>
    fn AscentOverride(&self) -> DOMString {
        self.descriptors.borrow().ascentOverride.clone()
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-ascentoverride>
    fn SetAscentOverride(&self, value: DOMString) -> ErrorResult {
        let mut new_descriptors = self.descriptors.borrow().clone();
        new_descriptors.ascentOverride = value;
        self.validate_and_set_descriptors(new_descriptors)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-descentoverride>
    fn DescentOverride(&self) -> DOMString {
        self.descriptors.borrow().descentOverride.clone()
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-descentoverride>
    fn SetDescentOverride(&self, value: DOMString) -> ErrorResult {
        let mut new_descriptors = self.descriptors.borrow().clone();
        new_descriptors.descentOverride = value;
        self.validate_and_set_descriptors(new_descriptors)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-linegapoverride>
    fn LineGapOverride(&self) -> DOMString {
        self.descriptors.borrow().lineGapOverride.clone()
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-linegapoverride>
    fn SetLineGapOverride(&self, value: DOMString) -> ErrorResult {
        let mut new_descriptors = self.descriptors.borrow().clone();
        new_descriptors.lineGapOverride = value;
        self.validate_and_set_descriptors(new_descriptors)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-status>
    fn Status(&self) -> FontFaceLoadStatus {
        self.status.get()
    }

    /// The load() method of FontFace forces a url-based font face to request its font data and
    /// load. For fonts constructed from a buffer source, or fonts that are already loading or
    /// loaded, it does nothing.
    /// <https://drafts.csswg.org/css-font-loading/#font-face-load>
    fn Load(&self, cx: &mut JSContext) -> Rc<Promise> {
        let Some(sources) = self.urls.borrow_mut().take() else {
            // Step 2. If font face’s [[Urls]] slot is null, or its status attribute is anything
            // other than "unloaded", return font face’s [[FontStatusPromise]] and abort these
            // steps.
            return self.font_status_promise.clone();
        };

        // FontFace must not be loaded at this point as `self.urls` is not None, implying `Load`
        // wasn't called already. In our implementation, `urls` is set after parsing, so it
        // cannot be `Some` if the status is `Error`.
        debug_assert_eq!(self.status.get(), FontFaceLoadStatus::Unloaded);

        let global = self.global();
        let trusted = Trusted::new(self);
        let task_source = global
            .task_manager()
            .font_loading_task_source()
            .to_sendable();

        let finished_callback = Box::new(
            move |_: LowercaseFontFamilyName, load_result: Option<FontTemplate>| {
                let trusted = trusted.clone();

                // Step 5. When the load operation completes, successfully or not, queue a task to
                // run the following steps synchronously:
                task_source.queue(task!(resolve_font_face_load_task: move |cx| {
                    let font_face = trusted.root();

                    match load_result {
                        None => {
                            // Step 5.1. If the attempt to load fails, reject font face’s
                            // [[FontStatusPromise]] with a DOMException whose name is "NetworkError"
                            // and set font face’s status attribute to "error".
                            font_face.status.set(FontFaceLoadStatus::Error);
                            font_face.font_status_promise.reject_error(cx, Error::Network(None));
                        }
                        Some(mut template) => {
                            // Step 5.2. Otherwise, font face now represents the loaded font;
                            // fulfill font face’s [[FontStatusPromise]] with font face and set
                            // font face’s status attribute to "loaded".
                            font_face.status.set(FontFaceLoadStatus::Loaded);
                            // Descriptors may have changed while the request was in flight.
                            let family_name = font_face.family_key().expect("A URL face has a family");
                            template.descriptor = font_face.layout_descriptor();
                            let old_template = font_face.template.borrow_mut().replace((family_name, template));
                            debug_assert!(old_template.is_none(), "FontFace's template must be intialized only once");
                            font_face.font_status_promise.resolve_native(cx, &font_face);
                        }
                    }

                    font_face.notify_sets(cx);
                }));
            },
        );

        let Some(context) = global.font_context() else {
            self.status.set(FontFaceLoadStatus::Error);
            self.font_status_promise
                .reject_error(cx, Error::Network(None));
            self.notify_sets(cx);
            return self.font_status_promise.clone();
        };
        let document_context = global.web_font_context();

        // Step 4. Using the value of font face’s [[Urls]] slot, attempt to load a font as defined
        // in [CSS-FONTS-3], as if it was the value of a @font-face rule’s src descriptor.
        context.load_web_font_for_script(
            global.webview_id(),
            sources,
            self.parsed
                .borrow()
                .clone()
                .expect("URL sources require a parsed face"),
            finished_callback,
            &document_context,
        );

        // Step 3. Set font face’s status attribute to "loading", return font face’s
        // [[FontStatusPromise]], and continue executing the rest of this algorithm asynchronously.
        self.status.set(FontFaceLoadStatus::Loading);

        // See <https://github.com/w3c/csswg-drafts/issues/13235>:
        // All browsers switch the FontFaceSet to loading, but this is currently missing
        // from the specification.
        self.notify_sets(cx);

        self.font_status_promise.clone()
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontface-loaded>
    fn Loaded(&self) -> Rc<Promise> {
        self.font_status_promise.clone()
    }

    /// <https://drafts.csswg.org/css-font-loading/#font-face-constructor>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        family: DOMString,
        source: UnionTypes::StringOrArrayBufferViewOrArrayBuffer,
        descriptors: &FontFaceDescriptors,
    ) -> DomRoot<FontFace> {
        FontFace::new(cx, global, proto, family, source, descriptors)
    }
}
