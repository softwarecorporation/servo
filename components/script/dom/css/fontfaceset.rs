/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use cssparser::{Parser, ParserInput};
use dom_struct::dom_struct;
use fonts::{FontMatchDistanceMethod, LowercaseFontFamilyName};
use js::context::JSContext;
use layout_api::QueryMsg;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::FontFaceBinding::{
    FontFaceLoadStatus, FontFaceMethods,
};
use script_bindings::like::Setlike;
use script_bindings::reflector::reflect_dom_object_with_proto_and_cx;
use servo_arc::Arc;
use smallvec::SmallVec;
use style::properties::CSSWideKeyword;
use style::properties::font_face::Descriptors;
use style::properties::shorthands::font;
use style::shared_lock::Locked;
use style::stylesheets::FontFaceRule;
use style::stylesheets::{CssRuleType, UrlExtraData};
use style::values::computed::font::{
    FontFamilyNameSyntax, FontStretch, FontStyle, FontWeight, SingleFontFamily,
};
use style::values::specified::font::{self as specified, FontFamily, SpecifiedFontStyle};
use style_traits::ParsingMode;

use crate::css::parser_context_for_anonymous_content;
use crate::dom::bindings::codegen::Bindings::FontFaceSetBinding::{
    FontFaceSetLoadStatus, FontFaceSetMethods,
};
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::event::Event;
use crate::dom::eventtarget::EventTarget;
use crate::dom::fontface::{FontFace, FontText};
use crate::dom::fontfacesetloadevent::FontFaceSetLoadEvent;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, wait_for_all_promise};
use crate::dom::window::Window;
use crate::realms::enter_auto_realm;

struct FontQuery {
    families: SmallVec<[LowercaseFontFamilyName; 1]>,
    stretch: FontStretch,
    style: FontStyle,
    weight: FontWeight,
}

/// <https://drafts.csswg.org/css-font-loading/#FontFaceSet-interface>
#[dom_struct]
pub(crate) struct FontFaceSet {
    target: EventTarget,

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-readypromise-slot>
    #[conditional_malloc_size_of]
    promise: RefCell<Rc<Promise>>,

    status: Cell<FontFaceSetLoadStatus>,
    loading_batch: DomRefCell<Vec<Dom<FontFace>>>,
    set_entries: DomRefCell<Vec<Dom<FontFace>>>,
    document: Option<Dom<Document>>,
    rules_dirty: Cell<bool>,
    selection_dirty: Cell<bool>,
    /// Each effective rule owns the corresponding entry in the CSS prefix.
    #[no_trace]
    #[ignore_malloc_size_of = "Stylo"]
    rules: RefCell<Vec<(Arc<Locked<FontFaceRule>>, Descriptors)>>,
    #[no_trace = "Only family names and positions in set_entries"]
    families: RefCell<Option<HashMap<LowercaseFontFamilyName, SmallVec<[usize; 1]>>>>,
    #[no_trace = "Shorthand and winning positions in set_entries, never DOM references"]
    last_query: RefCell<Option<Box<(String, SmallVec<[usize; 1]>)>>>,
}

impl FontFaceSet {
    fn new_inherited(
        cx: &mut JSContext,
        global: &GlobalScope,
        document: Option<&Document>,
    ) -> Self {
        FontFaceSet {
            target: EventTarget::new_inherited(),
            promise: Promise::new(cx, global).into(),
            status: Cell::new(FontFaceSetLoadStatus::Loaded),
            loading_batch: Default::default(),
            set_entries: Default::default(),
            document: document.map(Dom::from_ref),
            rules_dirty: Cell::new(document.is_some()),
            selection_dirty: Cell::new(false),
            rules: Default::default(),
            families: Default::default(),
            last_query: Default::default(),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        document: Option<&Document>,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto_and_cx(
            Box::new(FontFaceSet::new_inherited(cx, global, document)),
            global,
            None,
            cx,
        )
    }

    pub(crate) fn invalidate_rules(&self) {
        self.rules_dirty.set(true);
    }

    #[expect(unsafe_code)]
    fn ensure_current(&self) {
        if self.rules_dirty.get() &&
            let Some(document) = &self.document
        {
            // Setlike iteration has no context parameter, even when a new face needs reflection.
            let mut cx = unsafe { script_bindings::script_runtime::temp_cx() };
            self.refresh_rules(&mut cx, document);
        }
    }

    pub(crate) fn refresh_rules(&self, cx: &mut JSContext, document: &Document) {
        if !self.rules_dirty.replace(false) {
            return;
        }
        let current = document.effective_font_rules();
        {
            // Unrelated stylesheet edits must not invalidate cached font groups or reshape text.
            let old = self.rules.borrow();
            if old.len() == current.len() {
                let guard = document.style_shared_author_lock().read();
                if old.iter().zip(&current).all(|((rule, descriptors), next)| {
                    Arc::ptr_eq(rule, next) && *descriptors == next.read_with(&guard).descriptors
                }) {
                    return;
                }
            }
        }
        let old = self.rules.take();
        let global = self.global();
        let count = old.len();
        let mut previous: HashMap<_, _> = old
            .iter()
            .zip(self.set_entries.borrow().iter())
            .map(|((rule, descriptors), face)| {
                (std::ptr::from_ref(&**rule), (descriptors, face.as_rooted()))
            })
            .collect();
        let mut rules = Vec::with_capacity(current.len());
        let mut prefix = Vec::with_capacity(current.len());
        for rule in current {
            let key = std::ptr::from_ref(&*rule);
            let descriptors = rule
                .read_with(&document.style_shared_author_lock().read())
                .descriptors
                .clone();
            let face = if let std::collections::hash_map::Entry::Occupied(entry) =
                previous.entry(key) &&
                *entry.get().0 == descriptors
            {
                entry.remove().1
            } else {
                let face = FontFace::from_stylesheet(cx, &global, descriptors.clone());
                face.attach(self);
                face
            };
            rules.push((rule, descriptors));
            prefix.push(face);
        }
        for (_, face) in previous.into_values() {
            self.loading_batch
                .borrow_mut()
                .retain(|entry| &**entry != &*face);
            face.detach(self, global.font_context().map(AsRef::as_ref));
        }
        self.set_entries
            .borrow_mut()
            .splice(..count, prefix.iter().map(|face| Dom::from_ref(&**face)));
        self.rules.replace(rules);
        self.invalidate_families();
    }

    pub(super) fn invalidate_selection(&self) {
        self.last_query.take();
        if let Some(document) = &self.document &&
            !self.selection_dirty.replace(true)
        {
            // A family previously resolved to fallback may now have a better match.
            document.dirty_all_nodes();
        }
    }

    pub(crate) fn prepare_for_layout(&self, context: &fonts::FontContext) {
        if !self.selection_dirty.replace(false) {
            return;
        }
        let entries = self.set_entries.borrow();
        let mut loaded = HashMap::new();
        let pending = entries
            .iter()
            .enumerate()
            .filter_map(|(index, face)| {
                if let Some(id) = face.template_id() {
                    loaded.insert(id, index as u64);
                    return None;
                }
                if !matches!(
                    face.Status(),
                    FontFaceLoadStatus::Unloaded | FontFaceLoadStatus::Loading
                ) {
                    return None;
                }
                Some((index as u64, face.family_key()?, face.layout_descriptor()))
            })
            .collect();
        context.replace_pending_script_fonts(pending, loaded);
    }

    pub(crate) fn load_requested_faces(&self, cx: &mut JSContext, context: &fonts::FontContext) {
        // Layout runs synchronously. Resolve its indices before script can mutate the set.
        for index in context.drain_pending_script_font_demands() {
            let face = self.set_entries.borrow()[index as usize].as_rooted();
            if face.Status() == FontFaceLoadStatus::Unloaded {
                face.Load(cx);
            }
        }
    }

    pub(super) fn handle_font_face_status_changed(&self, cx: &mut JSContext, font_face: &FontFace) {
        match font_face.Status() {
            FontFaceLoadStatus::Loading => {
                self.loading_batch
                    .borrow_mut()
                    .push(Dom::from_ref(font_face));
                self.switch_to_loading(cx);
            },
            FontFaceLoadStatus::Loaded => {
                let global = self.global();
                let Some(context) = global.font_context() else {
                    return;
                };

                let (family_name, template) = font_face
                    .template()
                    .expect("A loaded web font should have a template");
                context.add_template_to_font_context(family_name, template);
                self.invalidate_selection();
            },
            FontFaceLoadStatus::Unloaded | FontFaceLoadStatus::Error => self.invalidate_selection(),
        }
        // Workers have no document rendering step to settle the ready promise.
        if !self.global().is::<Window>() {
            self.fulfill_ready_promise_if_needed(cx);
        }
    }

    fn has_loading_faces(&self) -> bool {
        self.loading_batch
            .borrow()
            .iter()
            .any(|face| face.Status() == FontFaceLoadStatus::Loading)
    }

    pub(crate) fn needs_final_layout(&self) -> bool {
        self.selection_dirty.get() &&
            self.status.get() == FontFaceSetLoadStatus::Loading &&
            !self.has_loading_faces()
    }

    /// Fulfill the font ready promise, returning true if it was not already fulfilled beforehand.
    pub(crate) fn fulfill_ready_promise_if_needed(&self, cx: &mut JSContext) -> bool {
        let promise = self.promise.borrow().clone();
        if promise.is_fulfilled() || self.has_loading_faces() {
            return false;
        }
        if self.status.replace(FontFaceSetLoadStatus::Loaded) == FontFaceSetLoadStatus::Loading {
            let (loaded, failed): (Vec<_>, Vec<_>) = self
                .loading_batch
                .borrow_mut()
                .drain(..)
                .map(|face| face.as_rooted())
                .partition(|face| face.Status() == FontFaceLoadStatus::Loaded);
            self.queue_event("loadingdone", &loaded);
            if !failed.is_empty() {
                self.queue_event("loadingerror", &failed);
            }
        }
        promise.resolve_native(cx, self);
        true
    }

    fn queue_event(&self, name: &'static str, faces: &[DomRoot<FontFace>]) {
        let set = Trusted::new(self);
        let faces: Vec<_> = faces.iter().map(|face| Trusted::new(&**face)).collect();
        self.global()
            .task_manager()
            .font_loading_task_source()
            .queue(task!(font_face_set_event: move |cx| {
                let set = set.root();
                let faces: Vec<_> = faces.iter().map(Trusted::root).collect();
                let event = FontFaceSetLoadEvent::new(cx, &set.global(), name.into(), &faces);
                event.upcast::<Event>().fire(cx, set.upcast());
            }));
    }

    pub(crate) fn waiting_to_fullfill_promise(&self) -> bool {
        !self.promise.borrow().is_fulfilled()
    }

    fn contains_face(&self, target: &FontFace) -> bool {
        self.ensure_current();
        self.set_entries
            .borrow()
            .iter()
            .any(|face| &**face == target)
    }

    pub(super) fn contains_css_face(&self, target: &FontFace) -> bool {
        self.ensure_current();
        self.set_entries
            .borrow()
            .iter()
            .take(self.rules.borrow().len())
            .any(|face| &**face == target)
    }

    pub(super) fn invalidate_families(&self) {
        self.families.take();
        self.invalidate_selection();
    }

    fn append_face(&self, face: &FontFace) {
        let mut entries = self.set_entries.borrow_mut();
        if let Some(index) = self.families.borrow_mut().as_mut() {
            if let Some(key) = face.family_key() {
                index.entry(key).or_default().push(entries.len());
            }
        }
        entries.push(Dom::from_ref(face));
        face.attach(self);
        self.invalidate_selection();
    }

    fn parse_query(&self, font: &str) -> Fallible<FontQuery> {
        let global = self.global();
        let url_data = UrlExtraData(global.api_base_url().get_arc());
        let context = parser_context_for_anonymous_content(
            CssRuleType::Style,
            ParsingMode::DEFAULT,
            &url_data,
        );
        let mut input = ParserInput::new(font);
        let parsed = Parser::new(&mut input)
            .parse_entirely(|input| font::parse_value(&context, input))
            .map_err(|_| Error::Syntax(None))?;
        let FontFamily::Values(families) = parsed.font_family;
        // Stylo's family parser predates newer CSS-wide keywords such as revert-layer.
        let mut names = SmallVec::new();
        for family in families.iter() {
            let SingleFontFamily::FamilyName(name) = family else {
                continue;
            };
            if name.syntax == FontFamilyNameSyntax::Identifiers &&
                CSSWideKeyword::from_ident(&name.name).is_ok()
            {
                return Err(Error::Syntax(None));
            }
            names.push(LowercaseFontFamilyName::from(name.name.clone()));
        }

        let specified::FontStretch::Keyword(stretch) = parsed.font_stretch else {
            return Err(Error::Syntax(None));
        };
        let stretch = stretch.compute();
        let style = match parsed.font_style {
            specified::FontStyle::Specified(SpecifiedFontStyle::Italic) => FontStyle::ITALIC,
            specified::FontStyle::Specified(SpecifiedFontStyle::Oblique(angle)) => {
                FontStyle::oblique(
                    SpecifiedFontStyle::compute_angle_degrees(&angle).ok_or(Error::Syntax(None))?,
                )
            },
            specified::FontStyle::System(_) => return Err(Error::Syntax(None)),
        };
        let weight = match parsed.font_weight {
            specified::FontWeight::Absolute(value) => value.compute().ok_or(Error::Syntax(None))?,
            specified::FontWeight::Bolder => FontWeight::normal().bolder(),
            specified::FontWeight::Lighter => FontWeight::normal().lighter(),
            specified::FontWeight::System(_) => return Err(Error::Syntax(None)),
        };
        Ok(FontQuery {
            families: names,
            stretch,
            style,
            weight,
        })
    }

    fn with_matching_variants<T>(
        &self,
        font: &DOMString,
        consume: impl FnOnce(&[usize]) -> T,
    ) -> Fallible<T> {
        self.ensure_current();
        let font = font.str();
        let mut cache = self.last_query.borrow_mut();
        if let Some((key, positions)) = cache.as_deref() &&
            key == font.as_ref()
        {
            return Ok(consume(positions));
        }
        let parsed = self.parse_query(&font)?;
        let positions = self.match_query(&parsed);
        let matches = consume(&positions);
        // Exclude functions, escapes and preference-dependent keywords (system-ui, revert-rule).
        if font.len() <= 256 && !font.contains(['(', '\\', '-']) {
            if let Some((key, previous)) = cache.as_deref_mut() {
                font.as_ref().clone_into(key);
                *previous = positions;
            } else {
                *cache = Some(Box::new((font.to_string(), positions)));
            }
        }
        Ok(matches)
    }

    fn match_query(&self, query: &FontQuery) -> SmallVec<[usize; 1]> {
        let entries = self.set_entries.borrow();
        let mut matches = SmallVec::new();
        if entries.is_empty() {
            return matches;
        }
        let mut index = self.families.borrow_mut();
        let index = index.get_or_insert_with(|| {
            let mut by_family = HashMap::<_, SmallVec<[usize; 1]>>::new();
            for (position, face) in entries.iter().enumerate() {
                if let Some(key) = face.family_key() {
                    by_family.entry(key).or_default().push(position);
                }
            }
            by_family
        });
        let mut seen = HashSet::new();
        for requested in &query.families {
            let Some(positions) = index.get(requested) else {
                continue;
            };
            if query.families.len() > 1 && !seen.insert(requested) {
                continue;
            }
            let start = matches.len();
            let mut best = (f32::INFINITY, f32::INFINITY, f32::INFINITY);
            for &position in positions {
                let face = &entries[position];
                let descriptor = face.matching_descriptor();
                // Select the family variant before filtering its unicode ranges.
                let distance = (
                    query.stretch.match_distance(&descriptor.stretch),
                    query.style.match_distance(&descriptor.style),
                    query.weight.match_distance(&descriptor.weight),
                );
                if distance < best {
                    matches.truncate(start);
                    best = distance;
                }
                if distance == best {
                    matches.push(position);
                }
            }
        }
        matches
    }

    /// Removes a face from the set's set entries.
    fn delete_face(&self, target: &FontFace) -> bool {
        self.ensure_current();
        let mut set_entries = self.set_entries.borrow_mut();
        let Some(index) = set_entries.iter().position(|face| &**face == target) else {
            return false;
        };
        if index < self.rules.borrow().len() {
            return false;
        }
        set_entries.remove(index);
        self.invalidate_families();
        self.loading_batch
            .borrow_mut()
            .retain(|face| &**face != target);
        let global = self.global();
        target.detach(self, global.font_context().map(AsRef::as_ref));
        if target.Status() == FontFaceLoadStatus::Loading {
            self.check_worker_ready_after_removal();
        }
        true
    }

    fn check_worker_ready_after_removal(&self) {
        if self.status.get() != FontFaceSetLoadStatus::Loading || self.global().is::<Window>() {
            return;
        }
        let set = Trusted::new(self);
        self.global()
            .task_manager()
            .font_loading_task_source()
            .queue(task!(font_set_removed: move |cx| {
                set.root().fulfill_ready_promise_if_needed(cx);
            }));
    }

    /// <https://drafts.csswg.org/css-font-loading/#switch-the-fontfaceset-to-loading>
    pub(crate) fn switch_to_loading(&self, cx: &mut JSContext) {
        // Step 1. Let font face set be the given FontFaceSet.
        // Note: This is self.

        // Step 2. Set the status attribute of font face set to "loading".
        if self.status.replace(FontFaceSetLoadStatus::Loading) == FontFaceSetLoadStatus::Loading {
            return;
        }

        // Step 3. If font face set’s [[ReadyPromise]] slot currently holds a fulfilled
        // promise, replace it with a fresh pending promise.
        if self.promise.borrow().is_fulfilled() {
            *self.promise.borrow_mut() = Promise::new(cx, &self.global());
        }

        // Step 4. Queue a task to fire a font load event named loading at font face set.
        self.queue_event("loading", &[]);
    }
}

impl FontFaceSetMethods<crate::DomTypeHolder> for FontFaceSet {
    event_handler!(loading, GetOnloading, SetOnloading);
    event_handler!(loadingdone, GetOnloadingdone, SetOnloadingdone);
    event_handler!(loadingerror, GetOnloadingerror, SetOnloadingerror);

    fn Status(&self) -> FontFaceSetLoadStatus {
        self.ensure_current();
        self.status.get()
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-ready>
    fn Ready(&self) -> Rc<Promise> {
        self.ensure_current();
        // Newly inserted text may need a face before the next rendering update.
        // Only a settled promise can be replaced by that layout pass.
        if let Some(document) = &self.document &&
            self.promise.borrow().is_fulfilled() &&
            !self.set_entries.borrow().is_empty() &&
            document.restyle_reason().needs_restyle() &&
            document.is_fully_active()
        {
            document.window().layout_reflow(QueryMsg::FlushForUpdateTheRenderingQuery);
        }
        self.promise.borrow().clone()
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-add>
    fn Add(&self, cx: &mut JSContext, font_face: &FontFace) -> Fallible<DomRoot<FontFaceSet>> {
        // Step 1. If font is already in the FontFaceSet’s set entries,
        // skip to the last step of this algorithm immediately.
        if self.contains_face(font_face) {
            return Ok(DomRoot::from_ref(self));
        }

        // Step 2. Reconcile the source set before testing whether the face is CSS-connected.
        if font_face.is_css_connected() {
            return Err(Error::InvalidModification(None));
        }

        // Step 3. Add the font argument to the FontFaceSet’s set entries.
        self.append_face(font_face);

        // Step 4. If font’s status attribute is "loading":
        // Step 4.1 If the FontFaceSet’s [[LoadingFonts]] list is empty, switch the FontFaceSet to loading.
        // Step 4.2 Append font to the FontFaceSet’s [[LoadingFonts]] list.
        self.handle_font_face_status_changed(cx, font_face);

        // Step 5. Return the FontFaceSet.
        Ok(DomRoot::from_ref(self))
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-delete>
    fn Delete(&self, to_delete: &FontFace) -> bool {
        // Step 2. Let deleted be the result of removing font from the FontFaceSet’s set entries.
        // TODO: Step 3. If font is present in the FontFaceSet’s [[LoadedFonts]], or [[FailedFonts]] lists, remove it.
        // TODO: Step 4. If font is present in the FontFaceSet’s [[LoadingFonts]] list, remove it. If font was the last
        // item in that list (and so the list is now empty), switch the FontFaceSet to loaded.
        // Step 5. Return deleted.
        self.delete_face(to_delete)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-clear>
    fn Clear(&self) {
        // Step 1. Remove all non-CSS-connected items from the FontFaceSet’s set entries,
        // its [[LoadedFonts]] list, and its [[FailedFonts]] list.
        let global = self.global();
        self.ensure_current();
        let count = self.rules.borrow().len();
        let mut entries = self.set_entries.borrow_mut();
        if entries.len() == count {
            return;
        }
        self.invalidate_families();
        self.loading_batch
            .borrow_mut()
            .retain(|face| entries[..count].contains(face));
        for face in entries.drain(count..) {
            face.detach(self, global.font_context().map(AsRef::as_ref));
        }

        self.check_worker_ready_after_removal();
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-load>
    fn Load(&self, cx: &mut JSContext, font: DOMString, text: DOMString) -> Rc<Promise> {
        let global = self.global();
        let faces = self.with_matching_variants(&font, |positions| {
            if positions.is_empty() || text.is_empty() {
                return Vec::new();
            }
            let text = FontText::new(&text);
            let entries = self.set_entries.borrow();
            positions
                .iter()
                .map(|&position| &entries[position])
                .filter(|face| face.covers_text(&text))
                .map(|face| face.as_rooted())
                .collect()
        });
        let faces = match faces {
            Ok(faces) => faces,
            Err(error) => {
                let load_promise = Promise::new(cx, &global);
                load_promise.reject_error(cx, error);
                return load_promise;
            },
        };
        // Browsers expose the loading state before returning. Later set changes
        // must not replace the promises selected by this call.
        let promises = faces.iter().map(|face| face.Load(cx)).collect();
        let mut realm = enter_auto_realm(cx, &*global);
        wait_for_all_promise(&mut realm.current_realm(), &global, promises)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-check>
    fn Check(&self, font: DOMString, text: DOMString) -> Fallible<bool> {
        self.with_matching_variants(&font, |positions| {
            if positions.is_empty() || text.is_empty() {
                return true;
            }
            let text = FontText::new(&text);
            let entries = self.set_entries.borrow();
            positions.iter().all(|&position| {
                let face = &entries[position];
                !face.covers_text(&text) || face.Status() == FontFaceLoadStatus::Loaded
            })
        })
    }

    /// <https://html.spec.whatwg.org/multipage/#customstateset>
    fn Size(&self) -> u32 {
        self.size()
    }
}

impl Setlike for FontFaceSet {
    type Key = DomRoot<FontFace>;

    #[inline(always)]
    fn get_index(&self, index: u32) -> Option<Self::Key> {
        self.ensure_current();
        self.set_entries
            .borrow()
            .get(index as usize)
            .map(|face| face.as_rooted())
    }

    #[inline(always)]
    fn size(&self) -> u32 {
        self.ensure_current();
        self.set_entries.borrow().len() as u32
    }

    #[inline(always)]
    fn add(&self, face: Self::Key) {
        self.append_face(&face);
    }

    #[inline(always)]
    fn has(&self, target: Self::Key) -> bool {
        self.contains_face(&target)
    }

    #[inline(always)]
    fn clear(&self) {
        self.Clear();
    }

    #[inline(always)]
    fn delete(&self, to_delete: Self::Key) -> bool {
        self.delete_face(&to_delete)
    }
}
