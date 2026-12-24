/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
use std::path::PathBuf;
use std::str::FromStr;

use embedder_traits::{EmbedderControlRequest, FilePickerRequest, FilterPattern, SelectedFile};
use html5ever::{local_name, ns};
use js::context::JSContext;
use markup5ever::QualName;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::CharacterDataBinding::CharacterDataMethods;
use script_bindings::codegen::GenericBindings::FileListBinding::FileListMethods;
use script_bindings::codegen::GenericBindings::HTMLButtonElementBinding::HTMLButtonElementMethods;
use script_bindings::codegen::GenericBindings::HTMLElementBinding::HTMLElementMethods;
use script_bindings::codegen::GenericBindings::HTMLInputElementBinding::HTMLInputElementMethods;
use script_bindings::codegen::GenericBindings::NodeBinding::NodeMethods;
use script_bindings::domstring::DOMString;
use script_bindings::inheritance::Castable;
use script_bindings::root::Dom;
use script_bindings::script_runtime::CanGc;
use style::selector_parser::PseudoElement;
use style::str::split_commas;

use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::characterdata::CharacterData;
use crate::dom::document_embedder_controls::ControlElement;
use crate::dom::element::{CustomElementCreationMode, Element, ElementCreator};
use crate::dom::event::{Event, EventBubbles, EventCancelable, EventComposed};
use crate::dom::eventtarget::EventTarget;
use crate::dom::file::File;
use crate::dom::filelist::FileList;
use crate::dom::htmlbuttonelement::HTMLButtonElement;
use crate::dom::htmlelement::HTMLElement;
use crate::dom::input_element::HTMLInputElement;
use crate::dom::input_element::input_type::{SpecificInputActivationType, SpecificInputType};
use crate::dom::node::{Node, NodeTraits};
use crate::dom::text::Text;

const DEFAULT_FILE_INPUT_VALUE: &str = "No file chosen";
const DEFAULT_FILE_INPUT_MULTIPLE_VALUE: &str = "No files chosen";
const SELECTOR_BUTTON_TEXT: &str = "Choose file";
const SELECTOR_BUTTON_MULTIPLE_TEXT: &str = "Choose files";

#[derive(Default, JSTraceable, MallocSizeOf, PartialEq)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct FileInputType {
    filelist: MutNullableDom<FileList>,
    shadow_tree: DomRefCell<Option<FileInputShadowTree>>,
}

#[derive(Clone, Copy)]
pub(crate) struct FileInputActivation;

impl FileInputType {
    pub(crate) fn handle_file_picker_response(
        &self,
        cx: &mut js::context::JSContext,
        input: &HTMLInputElement,
        response: Option<Vec<SelectedFile>>,
    ) {
        let mut files = Vec::new();

        if let Some(pending_webdriver_reponse) =
            input.pending_webdriver_response.borrow_mut().take()
        {
            // From: <https://w3c.github.io/webdriver/#dfn-dispatch-actions-for-a-string>
            // "Complete implementation specific steps equivalent to setting the selected
            // files on the input element. If multiple is true files are be appended to
            // element's selected files."
            //
            // Note: This is annoying.
            if input.Multiple() &&
                let Some(filelist) = self.get_files()
            {
                files = filelist.rooted_files();
            }

            let number_files_selected = response.as_ref().map(Vec::len).unwrap_or_default();
            pending_webdriver_reponse.finish(number_files_selected);
        }

        let Some(response_files) = response else {
            return;
        };

        let window = input.owner_window();
        files.extend(
            response_files
                .into_iter()
                .map(|file| File::new_from_selected(&window, file, CanGc::from_cx(cx))),
        );

        // Only use the last file if this isn't a multi-select file input. This could
        // happen if the attribute changed after the file dialog was initiated.
        if !input.Multiple() {
            files = files
                .pop()
                .map(|last_file| vec![last_file])
                .unwrap_or_default();
        }

        self.set_files(&FileList::new(&window, files, CanGc::from_cx(cx)));
        input.value_changed(cx);

        let target = input.upcast::<EventTarget>();
        target.fire_event_with_params(
            cx,
            atom!("input"),
            EventBubbles::Bubbles,
            EventCancelable::NotCancelable,
            EventComposed::Composed,
        );
        target.fire_bubbling_event(cx, atom!("change"));
    }
}

impl SpecificInputType for FileInputType {
    /// <https://html.spec.whatwg.org/multipage/#file-upload-state-(type=file):suffering-from-being-missing>
    fn suffers_from_being_missing(&self, input: &HTMLInputElement, _value: &DOMString) -> bool {
        input.Required() && self.filelist.get().is_none_or(|files| files.Length() == 0)
    }

    fn value_for_shadow_dom(&self, input: &HTMLInputElement) -> DOMString {
        let Some(filelist) = self.filelist.get() else {
            if input.Multiple() {
                return DEFAULT_FILE_INPUT_MULTIPLE_VALUE.into();
            }
            return DEFAULT_FILE_INPUT_VALUE.into();
        };
        let length = filelist.Length();
        if length > 1 {
            return format!("{length} files").into();
        }

        let Some(first_item) = filelist.Item(0) else {
            if input.Multiple() {
                return DEFAULT_FILE_INPUT_MULTIPLE_VALUE.into();
            }
            return DEFAULT_FILE_INPUT_VALUE.into();
        };
        first_item.name().clone()
    }

    fn show_the_picker_if_applicable(&self, input: &HTMLInputElement) {
        self.select_files(input, None)
    }

    /// Select files by invoking UI or by passed in argument.
    ///
    /// <https://html.spec.whatwg.org/multipage/#file-upload-state-(type=file)>
    fn select_files(&self, input: &HTMLInputElement, test_paths: Option<Vec<DOMString>>) {
        let current_paths = match &test_paths {
            Some(test_paths) => test_paths
                .iter()
                .filter_map(|path_str| PathBuf::from_str(&path_str.str()).ok())
                .collect(),
            // TODO: This should get the pathnames of the current files, but we currently don't have
            // that information in Script. It should be passed through here.
            None => Default::default(),
        };

        let accept_current_paths_for_testing = test_paths.is_some();
        input
            .owner_document()
            .embedder_controls()
            .show_embedder_control(
                ControlElement::FileInput(DomRoot::from_ref(input)),
                EmbedderControlRequest::FilePicker(FilePickerRequest {
                    origin: input.owner_window().origin().immutable().clone(),
                    current_paths,
                    filter_patterns: filter_from_accept(&input.Accept()),
                    allow_select_multiple: input.Multiple(),
                    accept_current_paths_for_testing,
                }),
                None,
            );
    }

    fn get_files(&self) -> Option<DomRoot<FileList>> {
        self.filelist.get()
    }

    fn set_files(&self, filelist: &FileList) {
        self.filelist.set(Some(filelist))
    }

    fn update_shadow_tree(&self, cx: &mut JSContext, input: &HTMLInputElement) {
        // bind_to_tree calls value_changed with the current files and multiple flag.
        // Keep updating existing widgets, but defer the first build until connected.
        if !input.upcast::<Node>().is_connected() && !input.upcast::<Element>().is_shadow_host() {
            return;
        }

        let label = if input.Multiple() {
            SELECTOR_BUTTON_MULTIPLE_TEXT
        } else {
            SELECTOR_BUTTON_TEXT
        };
        let value = self.value_for_shadow_dom(input);
        if let Some(tree) = self.shadow_tree.borrow().as_ref() {
            tree.update(cx, label, value);
            return;
        }

        let element = input.upcast::<Element>();
        let root = element
            .shadow_root()
            .unwrap_or_else(|| element.attach_ua_shadow_root(cx, true));
        *self.shadow_tree.borrow_mut() = Some(FileInputShadowTree::new(cx, root.upcast(), label, value));
    }
}

impl SpecificInputActivationType for FileInputActivation {
    /// <https://html.spec.whatwg.org/multipage/#file-upload-state-(type=file):input-activation-behavior>
    fn activation_behavior(
        &self,
        _cx: &mut js::context::JSContext,
        input: &HTMLInputElement,
        _event: &Event,
        _target: &EventTarget,
    ) {
        input.show_the_picker_if_applicable();
    }
}

/// <https://html.spec.whatwg.org/multipage/#attr-input-accept>
fn filter_from_accept(s: &DOMString) -> Vec<FilterPattern> {
    let mut filter = vec![];
    for p in split_commas(&s.str()) {
        let p = p.trim();
        if let Some('.') = p.chars().next() {
            filter.push(FilterPattern(p[1..].to_string()));
        } else if let Some(exts) = mime_guess::get_mime_extensions_str(p) {
            for ext in exts {
                filter.push(FilterPattern(ext.to_string()));
            }
        }
    }

    filter
}

#[derive(Clone, JSTraceable, MallocSizeOf, PartialEq)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
/// Contains references to the elements in the shadow tree for `<input type=file>`.
///
/// The shadow tree consists of the file selector button and a span for the chosen files text.
pub(crate) struct FileInputShadowTree {
    label: Dom<Text>,
    value: Dom<Text>,
}

impl FileInputShadowTree {
    fn new(cx: &mut JSContext, shadow_root: &Node, label: &str, value: DOMString) -> Self {
        let selector_button = Element::create(
            cx,
            QualName::new(None, ns!(html), local_name!("button")),
            None,
            &shadow_root.owner_document(),
            ElementCreator::ScriptCreated,
            CustomElementCreationMode::Asynchronous,
            None,
        );

        selector_button
            .downcast::<HTMLButtonElement>()
            .expect("This should be guaranteed by the element type used above")
            .SetType(cx, DOMString::from("button"));

        selector_button
            .downcast::<HTMLElement>()
            .expect("This should be guaranteed by the element type used above")
            .SetTabIndex(cx, -1);

        let label = Text::new(cx, label.into(), &shadow_root.owner_document());
        let _ = selector_button.upcast::<Node>().AppendChild(cx, label.upcast());
        // A type change can leave another control's contents in the same UA root.
        Node::replace_all(cx, Some(selector_button.upcast()), shadow_root);

        selector_button
            .upcast::<Node>()
            .set_implemented_pseudo_element(PseudoElement::FileSelectorButton);

        let value_container = Element::create(
            cx,
            QualName::new(None, ns!(html), local_name!("span")),
            None,
            &shadow_root.owner_document(),
            ElementCreator::ScriptCreated,
            CustomElementCreationMode::Asynchronous,
            None,
        );

        let value = Text::new(cx, value, &shadow_root.owner_document());
        let _ = value_container.upcast::<Node>().AppendChild(cx, value.upcast());
        let _ = shadow_root.AppendChild(cx, value_container.upcast());

        Self {
            label: label.as_traced(),
            value: value.as_traced(),
        }
    }

    fn update(&self, cx: &mut JSContext, label: &str, value: DOMString) {
        let button = self.label.upcast::<CharacterData>();
        if button.data().as_str() != label {
            button.SetData(cx, label.into());
        }
        let filename = self.value.upcast::<CharacterData>();
        if *filename.data() != value {
            filename.SetData(cx, value);
        }
    }
}
