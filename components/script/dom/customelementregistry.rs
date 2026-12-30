/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::collections::VecDeque;
use std::ffi::CStr;
use std::ptr::NonNull;
use std::rc::Rc;
use std::{mem, ptr};

use dom_struct::dom_struct;
use html5ever::{LocalName, Namespace, Prefix, ns};
use js::context::{JSContext, NoGC};
use js::conversions::FromJSValConvertible;
use js::glue::UnwrapObjectStatic;
use js::jsapi::{HandleValueArray, Heap, IsCallable, IsConstructor, JSObject};
use js::jsval::{BooleanValue, JSVal, NullValue, ObjectValue, UndefinedValue};
use js::realm::{AutoRealm, CurrentRealm};
use js::rust::wrappers2::{Construct1, JS_GetProperty, SameValue};
use js::rust::{HandleObject, MutableHandleValue};
use rustc_hash::{FxBuildHasher, FxHashMap};
use script_bindings::cell::DomRefCell;
use script_bindings::conversions::SafeToJSValConvertible;
use script_bindings::reflector::{DomObject, Reflector, reflect_dom_object_with_proto_and_cx};
use script_bindings::settings_stack::{run_a_callback, run_a_script};
use style::attr::AttrValue;

use super::bindings::trace::HashMapTracedValues;
use crate::DomTypeHolder;
use crate::dom::bindings::callback::{CallbackContainer, ExceptionHandling};
use crate::dom::bindings::codegen::Bindings::CustomElementRegistryBinding::{
    CustomElementConstructor, CustomElementRegistryMethods, ElementDefinitionOptions,
};
use crate::dom::bindings::codegen::Bindings::ElementBinding::ElementMethods;
use crate::dom::bindings::codegen::Bindings::FunctionBinding::Function;
use crate::dom::bindings::codegen::Bindings::WindowBinding::Window_Binding::WindowMethods;
use crate::dom::bindings::conversions::{ConversionResult, StringificationBehavior, get_property};
use crate::dom::bindings::domname::is_valid_element_local_name;
use crate::dom::bindings::error::{
    Error, ErrorResult, Fallible, report_pending_exception, throw_dom_exception,
};
use crate::dom::bindings::inheritance::{Castable, DocumentFragmentTypeId, NodeTypeId};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{AsHandleValue, Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::weakref::WeakRef;
use crate::dom::document::Document;
use crate::dom::domexception::{DOMErrorName, DOMException};
use crate::dom::element::Element;
use crate::dom::globalscope::GlobalScope;
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::html::htmlformelement::{FormControl, HTMLFormElement};
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::{Node, NodeFlags, NodeTraits};
use crate::dom::promise::Promise;
use crate::dom::shadowroot::ShadowRoot;
use crate::dom::window::Window;
use crate::microtask::Microtask;
use crate::realms::enter_auto_realm;
use crate::script_thread::ScriptThread;

/// <https://dom.spec.whatwg.org/#concept-element-custom-element-state>
#[derive(Clone, Copy, Default, Eq, JSTraceable, MallocSizeOf, PartialEq)]
pub(crate) enum CustomElementState {
    Undefined,
    Failed,
    #[default]
    Uncustomized,
    Precustomized,
    Custom,
}

/// <https://html.spec.whatwg.org/multipage/#customelementregistry>
#[dom_struct]
pub(crate) struct CustomElementRegistry {
    reflector_: Reflector,

    window: Dom<Window>,

    #[conditional_malloc_size_of]
    /// It is safe to use FxBuildHasher here as `LocalName` is an `Atom` in the string_cache.
    /// These get a u32 hashed instead of a string.
    /// <https://html.spec.whatwg.org/multipage/#when-defined-promise-map>
    when_defined: DomRefCell<HashMapTracedValues<LocalName, Rc<Promise>, FxBuildHasher>>,

    /// <https://html.spec.whatwg.org/multipage/#element-definition-is-running>
    element_definition_is_running: Cell<bool>,

    /// <https://html.spec.whatwg.org/multipage/#is-scoped>
    is_scoped: Cell<bool>,

    #[conditional_malloc_size_of]
    /// <https://html.spec.whatwg.org/multipage/#custom-element-definition-set>
    definitions:
        DomRefCell<HashMapTracedValues<LocalName, Rc<CustomElementDefinition>, FxBuildHasher>>,

    // Definitions root their callbacks. These are stable bridge handles, not moving V8 addresses.
    #[no_trace]
    constructor_names: DomRefCell<FxHashMap<usize, LocalName>>,
    scoped_documents: DomRefCell<Vec<WeakRef<Document>>>,
}

impl CustomElementRegistry {
    fn new_inherited(window: &Window) -> CustomElementRegistry {
        CustomElementRegistry {
            reflector_: Reflector::new(),
            window: Dom::from_ref(window),
            when_defined: DomRefCell::new(HashMapTracedValues::new_fx()),
            element_definition_is_running: Cell::new(false),
            is_scoped: Cell::new(false),
            definitions: DomRefCell::new(HashMapTracedValues::new_fx()),
            constructor_names: DomRefCell::new(FxHashMap::default()),
            scoped_documents: Default::default(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, window: &Window) -> DomRoot<CustomElementRegistry> {
        CustomElementRegistry::new_with_proto(cx, window, None)
    }

    fn new_with_proto(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<CustomElementRegistry> {
        reflect_dom_object_with_proto_and_cx(
            Box::new(CustomElementRegistry::new_inherited(window)),
            window,
            proto,
            cx,
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#is-scoped>
    pub(crate) fn is_scoped(&self) -> bool {
        self.is_scoped.get()
    }

    fn track_document(&self, document: &Document) {
        let mut documents = self.scoped_documents.borrow_mut();
        if !documents.iter().any(|entry| entry == document) {
            documents.retain(WeakRef::is_alive);
            documents.push(WeakRef::new(document));
        }
    }

    /// Cleans up any active promises
    /// <https://github.com/servo/servo/issues/15318>
    pub(crate) fn teardown(&self) {
        self.when_defined.borrow_mut().0.clear()
    }

    /// <https://html.spec.whatwg.org/multipage/#look-up-a-custom-element-definition>
    pub(crate) fn lookup_definition(
        &self,
        local_name: &LocalName,
        is: Option<&LocalName>,
    ) -> Option<Rc<CustomElementDefinition>> {
        let definitions = self.definitions.borrow();
        // An autonomous definition takes precedence over the `is` option.
        if let Some(definition) = definitions.get(local_name) &&
            definition.is_autonomous()
        {
            return Some(definition.clone());
        }
        definitions
            .get(is?)
            .filter(|definition| definition.local_name == *local_name)
            .cloned()
    }

    pub(crate) fn lookup_definition_by_constructor(
        &self,
        constructor: HandleObject,
    ) -> Option<Rc<CustomElementDefinition>> {
        let names = self.constructor_names.borrow();
        let name = names.get(&(constructor.get() as usize))?;
        self.definitions.borrow().get(name).cloned()
    }

    /// <https://html.spec.whatwg.org/multipage/#look-up-a-custom-element-registry>
    pub(crate) fn lookup_a_custom_element_registry(
        node: &Node,
    ) -> Option<DomRoot<CustomElementRegistry>> {
        match node.type_id() {
            // Step 1. If node is an Element object, then return node's custom element registry.
            NodeTypeId::Element(_) => node
                .downcast::<Element>()
                .expect("Nodes with element type must be an element")
                .custom_element_registry(),
            // Step 2. If node is a ShadowRoot object, then return node's custom element registry.
            NodeTypeId::DocumentFragment(DocumentFragmentTypeId::ShadowRoot) => node
                .downcast::<ShadowRoot>()
                .expect("Nodes with ShadowRoot type must be a ShadowRoot")
                .custom_element_registry(),
            // Step 3. If node is a Document object, then return node's custom element registry.
            NodeTypeId::Document(_) => node
                .downcast::<Document>()
                .expect("Nodes with document type must be a document")
                .custom_element_registry(),
            // Step 4. Return null.
            _ => None,
        }
    }

    /// <https://dom.spec.whatwg.org/#is-a-global-custom-element-registry>
    pub(crate) fn is_a_global_element_registry(registry: Option<&CustomElementRegistry>) -> bool {
        // Null or a CustomElementRegistry object registry is a global custom element registry
        // if registry is non-null and registry's is scoped is false.
        registry.is_some_and(|r| !r.is_scoped())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-customelementregistry-define>
    /// Steps 10.1, 10.2
    #[expect(unsafe_code)]
    fn check_prototype(
        &self,
        cx: &mut JSContext,
        constructor: HandleObject,
        mut prototype: MutableHandleValue,
    ) -> ErrorResult {
        unsafe {
            // Step 10.1
            if !JS_GetProperty(cx, constructor, c"prototype".as_ptr(), prototype.reborrow()) {
                return Err(Error::JSFailed);
            }

            // Step 10.2
            if !prototype.is_object() {
                return Err(Error::Type(
                    c"constructor.prototype is not an object".to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-customelementregistry-define>
    /// This function includes both steps 14.3 and 14.4 which add the callbacks to a map and
    /// process them.
    fn get_callbacks(
        &self,
        cx: &mut JSContext,
        prototype: HandleObject,
    ) -> Fallible<LifecycleCallbacks> {
        // Step 4
        Ok(LifecycleCallbacks {
            connected_callback: get_callback(cx, prototype, c"connectedCallback")?,
            disconnected_callback: get_callback(cx, prototype, c"disconnectedCallback")?,
            connected_move_callback: get_callback(cx, prototype, c"connectedMoveCallback")?,
            adopted_callback: get_callback(cx, prototype, c"adoptedCallback")?,
            attribute_changed_callback: get_callback(cx, prototype, c"attributeChangedCallback")?,

            form_associated_callback: None,
            form_disabled_callback: None,
            form_reset_callback: None,
            form_state_restore_callback: None,
        })
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-customelementregistry-define>
    /// Step 14.13: Add form associated callbacks to LifecycleCallbacks
    #[expect(unsafe_code)]
    unsafe fn add_form_associated_callbacks(
        &self,
        cx: &mut JSContext,
        prototype: HandleObject,
        callbacks: &mut LifecycleCallbacks,
    ) -> ErrorResult {
        callbacks.form_associated_callback =
            get_callback(cx, prototype, c"formAssociatedCallback")?;
        callbacks.form_reset_callback = get_callback(cx, prototype, c"formResetCallback")?;
        callbacks.form_disabled_callback = get_callback(cx, prototype, c"formDisabledCallback")?;
        callbacks.form_state_restore_callback =
            get_callback(cx, prototype, c"formStateRestoreCallback")?;

        Ok(())
    }
}

/// <https://html.spec.whatwg.org/multipage/#dom-customelementregistry-define>
/// Step 14.4: Get `callbackValue` for all `callbackName` in `lifecycleCallbacks`.
#[expect(unsafe_code)]
fn get_callback(
    cx: &mut JSContext,
    prototype: HandleObject,
    name: &CStr,
) -> Fallible<Option<Rc<Function>>> {
    rooted!(&in(cx) let mut callback = UndefinedValue());
    unsafe {
        // Step 10.4.1
        if !JS_GetProperty(cx, prototype, name.as_ptr(), callback.handle_mut()) {
            return Err(Error::JSFailed);
        }

        // Step 10.4.2
        if !callback.is_undefined() {
            if !callback.is_object() || !IsCallable(callback.to_object()) {
                return Err(Error::Type(
                    c"Lifecycle callback is not callable".to_owned(),
                ));
            }
            Ok(Some(Function::new(cx, callback.to_object())))
        } else {
            Ok(None)
        }
    }
}

impl CustomElementRegistryMethods<crate::DomTypeHolder> for CustomElementRegistry {
    /// <https://html.spec.whatwg.org/multipage/#dom-customelementregistry>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<CustomElementRegistry> {
        let registry = CustomElementRegistry::new_with_proto(cx, window, proto);

        // Step 1: Set this's is scoped to true.
        registry.is_scoped.set(true);
        registry
    }

    #[expect(unsafe_code)]
    /// <https://html.spec.whatwg.org/multipage/#dom-customelementregistry-define>
    fn Define(
        &self,
        cx: &mut JSContext,
        name: DOMString,
        constructor_: Rc<CustomElementConstructor>,
        options: &ElementDefinitionOptions,
    ) -> ErrorResult {
        rooted!(&in(cx) let constructor = constructor_.callback());
        let name = LocalName::from(name);

        // Step 1. If IsConstructor(constructor) is false, then throw a TypeError.
        // We must unwrap the constructor as all wrappers are constructable if they are callable.
        rooted!(&in(cx) let unwrapped_constructor = unsafe { UnwrapObjectStatic(constructor.get()) });

        if unwrapped_constructor.is_null() {
            // We do not have permission to access the unwrapped constructor.
            return Err(Error::Security(None));
        }

        if unsafe { !IsConstructor(unwrapped_constructor.get()) } {
            return Err(Error::Type(
                c"Second argument of CustomElementRegistry.define is not a constructor".to_owned(),
            ));
        }

        // Step 2. If name is not a valid custom element name, then throw a "SyntaxError" DOMException.
        if !is_valid_custom_element_name(&name) {
            return Err(Error::Syntax(Some(format!(
                "{} name is not a valid custom element name",
                name
            ))));
        }

        // Step 3. If this's custom element definition set contains an item with name name,
        // then throw a "NotSupportedError" DOMException.
        if self.definitions.borrow().contains_key(&name) {
            return Err(Error::NotSupported(Some(format!(
                "{} has already been defined as a custom element",
                name
            ))));
        }

        // Step 4. If this's custom element definition set contains an
        // item with constructor constructor, then throw a "NotSupportedError" DOMException.
        if self
            .constructor_names
            .borrow()
            .contains_key(&(constructor.get() as usize))
        {
            return Err(Error::NotSupported(None));
        }

        // Step 6. Let extends be options["extends"] if it exists; otherwise null.
        let extends = &options.extends;

        // Steps 5, 7
        let local_name = if let Some(ref extended_name) = *extends {
            // Step 7.1 If this's is scoped is true, then throw a "NotSupportedError" DOMException.
            if self.is_scoped.get() {
                return Err(Error::NotSupported(Some(
                    "Scoped custom element registries cannot define customized built-in elements"
                        .to_owned(),
                )));
            }

            // Step 7.2 If extends is a valid custom element name, then throw a "NotSupportedError" DOMException.
            if is_valid_custom_element_name(&extended_name.str()) {
                return Err(Error::NotSupported(None));
            }

            // Step 7.3 If the element interface for extends and the HTML namespace is HTMLUnknownElement
            // (e.g., if extends does not indicate an element definition in this specification)
            // then throw a "NotSupportedError" DOMException.
            if !is_extendable_element_interface(&extended_name.str()) {
                return Err(Error::NotSupported(None));
            }

            // Step 7.4 Set localName to extends.
            LocalName::from(extended_name)
        } else {
            // Step 5. Let localName be name.
            name.clone()
        };

        // Step 8
        if self.element_definition_is_running.get() {
            return Err(Error::NotSupported(None));
        }

        // Step 9
        self.element_definition_is_running.set(true);

        // Steps 10-13: Initialize `formAssociated`, `disableInternals`, `disableShadow`, and
        // `observedAttributes` with default values, but this is done later.

        // Steps 14.1 - 14.2: Get the value of the prototype.
        rooted!(&in(cx) let mut prototype = UndefinedValue());
        {
            let mut realm = unsafe { AutoRealm::new_from_handle(&mut *cx, constructor.handle()) };
            if let Err(error) =
                self.check_prototype(&mut realm, constructor.handle(), prototype.handle_mut())
            {
                self.element_definition_is_running.set(false);
                return Err(error);
            }
        };

        // Steps 10.3 - 10.4
        // It would be easier to get all the callbacks in one pass after
        // we know whether this definition is going to be form-associated,
        // but the order of operations is specified and it's observable
        // if one of the callback getters throws an exception.
        rooted!(&in(cx) let proto_object = prototype.to_object());
        let mut callbacks = {
            let mut realm = unsafe { AutoRealm::new_from_handle(&mut *cx, proto_object.handle()) };
            match self.get_callbacks(&mut realm, proto_object.handle()) {
                Ok(callbacks) => callbacks,
                Err(error) => {
                    self.element_definition_is_running.set(false);
                    return Err(error);
                },
            }
        };

        // Step 14.5: Handle the case where with `attributeChangedCallback` on `lifecycleCallbacks`
        // is not null.
        let observed_attributes: Vec<DOMString> = if callbacks.attribute_changed_callback.is_some()
        {
            let mut realm = unsafe { AutoRealm::new_from_handle(&mut *cx, constructor.handle()) };
            match get_property(
                &mut realm,
                constructor.handle(),
                c"observedAttributes",
                StringificationBehavior::Default,
            ) {
                Ok(attributes) => attributes.unwrap_or_default(),
                Err(error) => {
                    self.element_definition_is_running.set(false);
                    return Err(error);
                },
            }
        } else {
            Vec::new()
        };

        // Steps 14.6 - 14.10: Handle `disabledFeatures`.
        let (disable_internals, disable_shadow) = {
            let mut realm = unsafe { AutoRealm::new_from_handle(&mut *cx, constructor.handle()) };
            match get_property::<Vec<DOMString>>(
                &mut realm,
                constructor.handle(),
                c"disabledFeatures",
                StringificationBehavior::Default,
            ) {
                Ok(sequence) => {
                    let sequence = sequence.unwrap_or_default();
                    (
                        sequence.iter().any(|s| *s == "internals"),
                        sequence.iter().any(|s| *s == "shadow"),
                    )
                },
                Err(error) => {
                    self.element_definition_is_running.set(false);
                    return Err(error);
                },
            }
        };

        // Step 14.11 - 14.12: Handle `formAssociated`.
        let form_associated: bool = {
            let mut realm = unsafe { AutoRealm::new_from_handle(&mut *cx, constructor.handle()) };
            match get_property(&mut realm, constructor.handle(), c"formAssociated", ()) {
                Ok(flag) => flag.unwrap_or_default(),
                Err(error) => {
                    self.element_definition_is_running.set(false);
                    return Err(error);
                },
            }
        };

        // Steps 14.13: Add the `formAssociated` callbacks.
        if form_associated {
            let mut realm = unsafe { AutoRealm::new_from_handle(&mut *cx, proto_object.handle()) };
            unsafe {
                if let Err(error) = self.add_form_associated_callbacks(
                    &mut realm,
                    proto_object.handle(),
                    &mut callbacks,
                ) {
                    self.element_definition_is_running.set(false);
                    return Err(error);
                }
            }
        }

        self.element_definition_is_running.set(false);

        // Step 15: Let definition be a new custom element definition with name name,
        // local name localName, constructor constructor, observed attributes
        // observedAttributes, lifecycle callbacks lifecycleCallbacks,
        // form-associated formAssociated, disable internals disableInternals,
        // and disable shadow disableShadow.
        let definition = Rc::new(CustomElementDefinition::new(
            name.clone(),
            local_name,
            constructor_,
            observed_attributes,
            callbacks,
            form_associated,
            disable_internals,
            disable_shadow,
        ));

        // Step 16: Append definition to this's custom element definition set.
        self.constructor_names
            .borrow_mut()
            .insert(constructor.get() as usize, name.clone());
        self.definitions
            .borrow_mut()
            .insert(name.clone(), definition.clone());

        // Steps 17-18. Only visit documents associated with this registry.
        if self.is_scoped.get() {
            for document in self.scoped_documents.borrow().iter().filter_map(WeakRef::root) {
                document.enqueue_custom_element_upgrades(self, &definition);
            }
        } else {
            self.window.Document().enqueue_custom_element_upgrades(self, &definition);
        }

        // Step 19: If this's when-defined promise map[name] exists:
        // Step 19.2: Remove this's when-defined promise map[name].
        let promise = self.when_defined.borrow_mut().remove(&name);
        if let Some(promise) = promise {
            rooted!(&in(cx) let mut constructor = UndefinedValue());
            definition
                .constructor
                .safe_to_jsval(cx, constructor.handle_mut());
            // Step 19.1: Resolve this's when-defined promise map[name] with constructor.
            promise.resolve_native(cx, &constructor.get());
        }
        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-customelementregistry-get>
    fn Get(&self, cx: &mut JSContext, name: DOMString, mut retval: MutableHandleValue) {
        match self.definitions.borrow().get(&LocalName::from(name)) {
            Some(definition) => definition.constructor.safe_to_jsval(cx, retval),
            None => retval.set(UndefinedValue()),
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-customelementregistry-getname>
    fn GetName(&self, constructor: Rc<CustomElementConstructor>) -> Option<DOMString> {
        self.constructor_names
            .borrow()
            .get(&(constructor.callback() as usize))
            .map(|name| DOMString::from(name.to_string()))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-customelementregistry-whendefined>
    fn WhenDefined(&self, realm: &mut CurrentRealm, name: DOMString) -> Rc<Promise> {
        let name = LocalName::from(name);

        // Step 1
        if !is_valid_custom_element_name(&name) {
            let promise = Promise::new_in_realm(realm);
            let error = DOMException::new(
                realm,
                self.window.as_global_scope(),
                DOMErrorName::SyntaxError,
            );
            promise.reject_native(realm, &error);
            return promise;
        }

        // Step 2
        if let Some(definition) = self.definitions.borrow().get(&LocalName::from(&*name)) {
            rooted!(&in(*realm) let mut constructor = UndefinedValue());
            definition
                .constructor
                .safe_to_jsval(realm, constructor.handle_mut());
            let promise = Promise::new_in_realm(realm);
            promise.resolve_native(realm, &constructor.get());
            return promise;
        }

        // Steps 3, 4, 5, 6
        let existing_promise = self.when_defined.borrow().get(&name).cloned();
        existing_promise.unwrap_or_else(|| {
            let promise = Promise::new_in_realm(realm);
            self.when_defined.borrow_mut().insert(name, promise.clone());
            promise
        })
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-customelementregistry-upgrade>
    fn Upgrade(&self, no_gc: &NoGC, node: &Node) {
        // Step 1. For each shadow-including inclusive descendant candidate of
        // root, in shadow-including tree order:
        for node in node.traverse_preorder_non_rooting(no_gc, ShadowIncluding::Yes) {
            // Step 1.1. If candidate is not an Element node, then continue.
            let Some(element) = node.downcast::<Element>() else {
                continue;
            };
            // Step 1.2. If candidate's custom element registry is not this,
            // then continue.
            if element
                .custom_element_registry()
                .is_none_or(|registry| *registry != *self)
            {
                continue;
            }
            // Step 1.3. Try to upgrade candidate.
            try_upgrade_element(element);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-customelementregistry-initialize>
    fn Initialize(&self, root: &Node) -> ErrorResult {
        // Step 1. If this's is scoped is false and either root is a Document node
        // or root's node document's custom element registry is not this, then
        // throw a "NotSupportedError" DOMException.
        if !self.is_scoped.get() {
            let is_document = root.is::<Document>();
            let registry_mismatch = root
                .owner_doc()
                .custom_element_registry()
                .is_none_or(|registry| *registry != *self);
            if is_document || registry_mismatch {
                return Err(Error::NotSupported(Some(
                    "Initialize is not allowed on a non-scoped registry for this root".to_owned(),
                )));
            }
        }

        // Step 2. If root is a Document node whose custom element registry is null,
        // then set root's custom element registry to this.
        if let Some(document) = root.downcast::<Document>() {
            if document.custom_element_registry().is_none() {
                document.set_custom_element_registry(self);
            }
        }
        // Step 3. Otherwise, if root is a ShadowRoot node whose custom element registry
        // is null, then set root's custom element registry to this.
        else if let Some(shadow_root) = root.downcast::<ShadowRoot>() &&
            shadow_root.custom_element_registry().is_none()
        {
            shadow_root.set_custom_element_registry(self);
            root.set_flag(NodeFlags::KEEP_CUSTOM_ELEMENT_REGISTRY_NULL, false);
        }

        // Step 4. For each inclusive descendant inclusiveDescendant of root, in tree order:
        for node in root.traverse_preorder(ShadowIncluding::No) {
            // Step 4.1. If inclusiveDescendant is not an Element node, then continue.
            let Some(element) = node.downcast::<Element>() else {
                continue;
            };

            // Step 4.2. If inclusiveDescendant's custom element registry is null:
            if element.custom_element_registry().is_none() {
                // Step 4.2.1. Set inclusiveDescendant's custom element registry to this.
                element.set_custom_element_registry(Some(self));
                node.set_flag(NodeFlags::KEEP_CUSTOM_ELEMENT_REGISTRY_NULL, false);

                // Step 4.2.2. If this's is scoped is true, then append
                // inclusiveDescendant's node document to this's scoped document set.
                if self.is_scoped.get() {
                    self.track_document(&element.owner_document());
                }
            // Step 4.3. If inclusiveDescendant's custom element registry is not this, then continue.
            } else if element
                .custom_element_registry()
                .is_none_or(|registry| *registry != *self)
            {
                continue;
            }

            // Step 4.4. Try to upgrade inclusiveDescendant.
            try_upgrade_element(element);
        }
        Ok(())
    }
}

#[derive(Clone, JSTraceable, MallocSizeOf)]
pub(crate) struct LifecycleCallbacks {
    #[conditional_malloc_size_of]
    connected_callback: Option<Rc<Function>>,

    #[conditional_malloc_size_of]
    connected_move_callback: Option<Rc<Function>>,

    #[conditional_malloc_size_of]
    disconnected_callback: Option<Rc<Function>>,

    #[conditional_malloc_size_of]
    adopted_callback: Option<Rc<Function>>,

    #[conditional_malloc_size_of]
    attribute_changed_callback: Option<Rc<Function>>,

    #[conditional_malloc_size_of]
    form_associated_callback: Option<Rc<Function>>,

    #[conditional_malloc_size_of]
    form_reset_callback: Option<Rc<Function>>,

    #[conditional_malloc_size_of]
    form_disabled_callback: Option<Rc<Function>>,

    #[conditional_malloc_size_of]
    form_state_restore_callback: Option<Rc<Function>>,
}

#[derive(Clone, JSTraceable, MallocSizeOf)]
pub(crate) enum ConstructionStackEntry {
    Element(DomRoot<Element>),
    AlreadyConstructedMarker,
}

/// <https://html.spec.whatwg.org/multipage/#custom-element-definition>
#[derive(Clone, JSTraceable, MallocSizeOf)]
pub(crate) struct CustomElementDefinition {
    /// <https://html.spec.whatwg.org/multipage/#concept-custom-element-definition-name>
    #[no_trace]
    pub(crate) name: LocalName,

    /// <https://html.spec.whatwg.org/multipage/#concept-custom-element-definition-local-name>
    #[no_trace]
    pub(crate) local_name: LocalName,

    /// <https://html.spec.whatwg.org/multipage/#concept-custom-element-definition-constructor>
    #[conditional_malloc_size_of]
    pub(crate) constructor: Rc<CustomElementConstructor>,

    /// <https://html.spec.whatwg.org/multipage/#concept-custom-element-definition-observed-attributes>
    pub(crate) observed_attributes: Vec<DOMString>,

    /// <https://html.spec.whatwg.org/multipage/#concept-custom-element-definition-lifecycle-callbacks>
    pub(crate) callbacks: LifecycleCallbacks,

    /// <https://html.spec.whatwg.org/multipage/#concept-custom-element-definition-construction-stack>
    pub(crate) construction_stack: DomRefCell<Vec<ConstructionStackEntry>>,

    /// <https://html.spec.whatwg.org/multipage/#concept-custom-element-definition-form-associated>
    pub(crate) form_associated: bool,

    /// <https://html.spec.whatwg.org/multipage/#concept-custom-element-definition-disable-internals>
    pub(crate) disable_internals: bool,

    /// <https://html.spec.whatwg.org/multipage/#concept-custom-element-definition-disable-shadow>
    pub(crate) disable_shadow: bool,
}

impl CustomElementDefinition {
    #[expect(clippy::too_many_arguments)]
    fn new(
        name: LocalName,
        local_name: LocalName,
        constructor: Rc<CustomElementConstructor>,
        observed_attributes: Vec<DOMString>,
        callbacks: LifecycleCallbacks,
        form_associated: bool,
        disable_internals: bool,
        disable_shadow: bool,
    ) -> CustomElementDefinition {
        CustomElementDefinition {
            name,
            local_name,
            constructor,
            observed_attributes,
            callbacks,
            construction_stack: Default::default(),
            form_associated,
            disable_internals,
            disable_shadow,
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#autonomous-custom-element>
    pub(crate) fn is_autonomous(&self) -> bool {
        self.name == self.local_name
    }

    pub(crate) fn report_constructor_error(&self, cx: &mut JSContext, error: Error) {
        // The registry, constructor and thrown value can all belong to different windows.
        let mut realm = AutoRealm::new(cx, NonNull::new(self.constructor.callback()).unwrap());
        let cx = &mut realm.current_realm();
        let global = GlobalScope::from_current_realm(cx);
        throw_dom_exception(cx, &global, error);
        report_pending_exception(cx);
    }

    /// <https://dom.spec.whatwg.org/#concept-create-element> Step 5.1
    #[expect(unsafe_code)]
    pub(crate) fn create_element(
        &self,
        cx: &mut JSContext,
        document: &Document,
        prefix: Option<Prefix>,
        registry: Option<&CustomElementRegistry>,
    ) -> Fallible<DomRoot<Element>> {
        let window = document.window();

        // Step 5.1.1. Let C be definition’s constructor.
        rooted!(&in(cx) let constructor = ObjectValue(self.constructor.callback()));
        rooted!(&in(cx) let mut element = ptr::null_mut::<JSObject>());
        {
            // Go into the constructor's realm
            let mut realm = AutoRealm::new(&mut *cx, NonNull::new(self.constructor.callback()).unwrap());
            let cx = &mut realm;

            // Step 5.3.1. Set result to the result of constructing C, with no arguments.
            // https://webidl.spec.whatwg.org/#construct-a-callback-function
            run_a_script::<DomTypeHolder, _, _>(cx, window.upcast(), |cx| {
                run_a_callback::<DomTypeHolder, _>(window.upcast(), || {
                    let args = HandleValueArray::empty();
                    let stack = document.custom_element_reaction_stack();
                    if !stack.with_constructor(self, registry, || unsafe {
                        Construct1(cx, constructor.handle(), &args, element.handle_mut())
                    })
                    {
                        Err(Error::JSFailed)
                    } else {
                        Ok(())
                    }
                })
            })?;
        }

        rooted!(&in(cx) let element_val = ObjectValue(element.get()));
        let element: DomRoot<HTMLElement> =
            match FromJSValConvertible::safe_from_jsval(cx, element_val.handle(), ()) {
                Ok(ConversionResult::Success(element)) => element,
                Ok(ConversionResult::Failure(..)) => {
                    return Err(Error::Type(
                        c"Constructor did not return an HTMLElement".to_owned(),
                    ));
                },
                _ => return Err(Error::JSFailed),
            };

        let element = DomRoot::upcast::<Element>(element);

        // Step 5.1.3.4. If result’s attribute list is not empty, then throw a "NotSupportedError" DOMException.
        // Step 5.1.3.5. If result has children, then throw a "NotSupportedError" DOMException.
        // Step 5.1.3.6. If result’s parent is not null, then throw a "NotSupportedError" DOMException.
        // Step 5.1.3.7. If result’s node document is not document, then throw a "NotSupportedError" DOMException.
        // Step 5.1.3.8. If result’s local name is not equal to localName then throw a "NotSupportedError" DOMException.
        if element.HasAttributes() ||
            element.upcast::<Node>().children_count() > 0 ||
            element.upcast::<Node>().has_parent() ||
            &*element.upcast::<Node>().owner_doc() != document ||
            *element.namespace() != ns!(html) ||
            *element.local_name() != self.local_name
        {
            return Err(Error::NotSupported(None));
        }

        // Step 5.1.3.9. Set result’s namespace prefix to prefix.
        element.set_prefix(prefix);

        // Step 5.1.3.10. Set result’s is value to null.
        // Element's `is` is None by default

        // Step 5.1.3.11. Set result’s custom element registry to registry.
        element.set_custom_element_registry(registry);

        Ok(element)
    }

    pub(crate) fn has_attribute_changed_callback(&self) -> bool {
        self.callbacks.attribute_changed_callback.is_some()
    }
}

/// <https://html.spec.whatwg.org/multipage/#concept-upgrade-an-element>
pub(crate) fn upgrade_element(
    cx: &mut JSContext,
    definition: Rc<CustomElementDefinition>,
    element: &Element,
) {
    // Step 1. If element's custom element state is not "undefined" or "uncustomized", then return.
    let state = element.get_custom_element_state();
    if state != CustomElementState::Undefined && state != CustomElementState::Uncustomized {
        return;
    }

    // Step 2. Set element's custom element definition to definition.
    element.set_custom_element_definition(Rc::clone(&definition));

    // Step 3. Set element's custom element state to "failed".
    element.set_custom_element_state(CustomElementState::Failed);

    // Step 4. For each attribute in element's attribute list, in order, enqueue a custom element callback reaction
    // with element, callback name "attributeChangedCallback", and « attribute's local name, null, attribute's value,
    // attribute's namespace ».
    let custom_element_reaction_stack = ScriptThread::custom_element_reaction_stack();
    for attr in element.attrs().borrow().iter() {
        let local_name = attr.local_name().clone();
        let namespace = attr.namespace().clone();
        let units = attr.as_attr().and_then(|attr| attr.original_units());
        custom_element_reaction_stack.enqueue_callback_reaction(
            cx,
            element,
            CallbackReaction::AttributeChanged(
                local_name, None, Some((&*attr.value(), units.as_deref())), namespace,
            ),
            Some(definition.clone()),
        );
    }

    // Step 5. If element is connected, then enqueue a custom element callback reaction with element,
    // callback name "connectedCallback", and « ».
    if element.is_connected() {
        custom_element_reaction_stack.enqueue_callback_reaction(
            cx,
            element,
            CallbackReaction::Connected,
            Some(definition.clone()),
        );
    }

    // Step 6. Add element to the end of definition's construction stack.
    definition
        .construction_stack
        .borrow_mut()
        .push(ConstructionStackEntry::Element(DomRoot::from_ref(element)));

    // Steps 7-8, successful case
    let result = run_upgrade_constructor(cx, &definition, element);

    // "regardless of whether the above steps threw an exception" step
    definition.construction_stack.borrow_mut().pop();

    // Step 8 exception handling
    if let Err(error) = result {
        element.set_custom_element_state(CustomElementState::Failed);
        // Step 8.exception.1
        element.clear_custom_element_definition();

        // Step 8.exception.2
        element.clear_reaction_queue();

        // Step 8.exception.3
        definition.report_constructor_error(cx, error);
        return;
    }

    // Step 9: handle with form-associated custom element
    if let Some(html_element) = element.downcast::<HTMLElement>() &&
        html_element.is_form_associated_custom_element()
    {
        // We know this element is is form-associated, so we can use the implementation of
        // `FormControl` for HTMLElement, which makes that assumption.
        // Step 9.1: Reset the form owner of element
        // A connected element bound before upgrade was not yet a form control.
        html_element.register_if_necessary();
        html_element.reset_form_owner(cx);
        // Upgrade changes ancestor fieldset membership without a tree mutation.
        element.upcast::<Node>().rev_version();
        if let Some(form) = html_element.form_owner() {
            // Even though the tree hasn't structurally mutated,
            // HTMLCollections need to be invalidated.
            form.upcast::<Node>().rev_version();
            // The spec tells us specifically to enqueue a formAssociated reaction
            // here, but it also says to do that for resetting form owner in general,
            // and we don't need two reactions.
        }

        // Either enabled_state or disabled_state needs to be set,
        // and the possibility of a disabled fieldset ancestor needs
        // to be accounted for. (In the spec, being disabled is
        // a fact that's true or false about a node at a given time,
        // not a flag that belongs to the node and is updated,
        // so it doesn't describe this check as an action.)
        element.check_disabled_attribute();
        element.check_ancestors_disabled_state_for_form_control();

        // Step 9.2: If element is disabled, then enqueue a custom element callback reaction
        // with element.
        if element.disabled_state() {
            custom_element_reaction_stack.enqueue_callback_reaction(
                cx,
                element,
                CallbackReaction::FormDisabled(true),
                Some(definition),
            )
        }
    }

    // Step 10
    element.set_custom_element_state(CustomElementState::Custom);
}

/// <https://html.spec.whatwg.org/multipage/#concept-upgrade-an-element>
/// Steps 9.1-9.4
#[expect(unsafe_code)]
fn run_upgrade_constructor(
    cx: &mut JSContext,
    definition: &CustomElementDefinition,
    element: &Element,
) -> ErrorResult {
    let constructor = &definition.constructor;
    let window = element.owner_window();
    rooted!(&in(cx) let constructor_val = ObjectValue(constructor.callback()));
    rooted!(&in(cx) let mut element_val = UndefinedValue());
    element.safe_to_jsval(cx, element_val.handle_mut());
    rooted!(&in(cx) let mut construct_result = ptr::null_mut::<JSObject>());
    {
        // Step 9.1. If definition's disable shadow is true and element's shadow root is non-null,
        // then throw a "NotSupportedError" DOMException.
        if definition.disable_shadow && element.is_shadow_host() {
            return Err(Error::NotSupported(None));
        }

        // Go into the constructor's realm
        let mut realm = AutoRealm::new(cx, NonNull::new(constructor.callback()).unwrap());
        let cx = &mut *realm;

        let args = HandleValueArray::empty();
        // Step 8.2. Set element's custom element state to "precustomized".
        element.set_custom_element_state(CustomElementState::Precustomized);

        // Step 9.3. Let constructResult be the result of constructing C, with no arguments.
        // https://webidl.spec.whatwg.org/#construct-a-callback-function
        run_a_script::<DomTypeHolder, _, _>(cx, window.upcast(), |cx| {
            run_a_callback::<DomTypeHolder, _>(window.upcast(), || {
                let stack = element.owner_document().custom_element_reaction_stack();
                let registry = element.custom_element_registry();
                if !stack.with_constructor(definition, registry.as_deref(), || unsafe {
                    Construct1(
                        cx,
                        constructor_val.handle(),
                        &args,
                        construct_result.handle_mut(),
                    )
                }) {
                    Err(Error::JSFailed)
                } else {
                    Ok(())
                }
            })
        })?;

        let mut same = false;
        rooted!(&in(cx) let construct_result_val = ObjectValue(construct_result.get()));

        // Step 9.4. If SameValue(constructResult, element) is false, then throw a TypeError.
        if unsafe {
            !SameValue(
                cx,
                construct_result_val.handle(),
                element_val.handle(),
                &mut same,
            )
        } {
            return Err(Error::JSFailed);
        }
        if !same {
            return Err(Error::Type(
                c"Returned element is not SameValue as the upgraded element".to_owned(),
            ));
        }
    }
    Ok(())
}

/// <https://html.spec.whatwg.org/multipage/#concept-try-upgrade>
pub(crate) fn try_upgrade_element(element: &Element) {
    if element.get_custom_element_state() != CustomElementState::Undefined {
        return;
    }
    let Some(registry) = element.custom_element_registry() else {
        return;
    };
    if registry.is_scoped() {
        registry.track_document(&element.owner_document());
    }
    if let Some(definition) = registry.lookup_definition(element.local_name(), element.get_is().as_ref()) {
        // Step 2. If definition is not null, then enqueue a custom element upgrade reaction given
        // element and definition.
        ScriptThread::enqueue_upgrade_reaction(element, definition);
    }
}

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) enum CustomElementReaction {
    Upgrade(#[conditional_malloc_size_of] Rc<CustomElementDefinition>),
    Callback(
        #[conditional_malloc_size_of] Rc<Function>,
        #[ignore_malloc_size_of = "mozjs"] Box<[Heap<JSVal>]>,
    ),
}

impl CustomElementReaction {
    /// <https://html.spec.whatwg.org/multipage/#invoke-custom-element-reactions>
    pub(crate) fn invoke(&self, cx: &mut JSContext, element: &Element) {
        // Step 2.1
        match *self {
            CustomElementReaction::Upgrade(ref definition) => {
                upgrade_element(cx, definition.clone(), element)
            },
            CustomElementReaction::Callback(ref callback, ref arguments) => {
                // We're rooted, so it's safe to hand out a handle to objects in Heap
                let arguments = arguments.iter().map(|arg| arg.as_handle_value()).collect();
                rooted!(&in(cx) let mut value: JSVal);
                let _ = callback.Call_(
                    cx,
                    element,
                    arguments,
                    value.handle_mut(),
                    ExceptionHandling::Report,
                );
            },
        }
    }
}

pub(crate) enum CallbackReaction<'a> {
    Connected,
    Disconnected,
    Adopted(DomRoot<Document>, DomRoot<Document>),
    AttributeChanged(
        LocalName,
        Option<(&'a AttrValue, Option<&'a DOMString>)>,
        Option<(&'a AttrValue, Option<&'a DOMString>)>,
        Namespace,
    ),
    FormAssociated(Option<DomRoot<HTMLFormElement>>),
    FormDisabled(bool),
    FormReset,
    ConnectedMove,
}

/// <https://html.spec.whatwg.org/multipage/#processing-the-backup-element-queue>
#[derive(Clone, Copy, Eq, JSTraceable, MallocSizeOf, PartialEq)]
enum BackupElementQueueFlag {
    Processing,
    NotProcessing,
}

/// <https://html.spec.whatwg.org/multipage/#custom-element-reactions-stack>
/// # Safety
/// This can be shared inside an Rc because one of those Rc copies lives
/// inside ScriptThread, so the GC can always reach this structure.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::allow_unrooted_in_rc)]
pub(crate) struct CustomElementReactionStack {
    active_constructors: DomRefCell<Vec<(usize, Option<Dom<CustomElementRegistry>>)>>,
    stack: DomRefCell<Vec<ElementQueue>>,
    backup_queue: ElementQueue,
    processing_backup_element_queue: Cell<BackupElementQueueFlag>,
}

impl CustomElementReactionStack {
    pub(crate) fn new() -> CustomElementReactionStack {
        CustomElementReactionStack {
            active_constructors: Default::default(),
            stack: DomRefCell::new(Vec::new()),
            backup_queue: ElementQueue::new(),
            processing_backup_element_queue: Cell::new(BackupElementQueueFlag::NotProcessing),
        }
    }

    // Nested constructions may use the same constructor in two different registries.
    fn with_constructor(
        &self,
        definition: &CustomElementDefinition,
        registry: Option<&CustomElementRegistry>,
        construct: impl FnOnce() -> bool,
    ) -> bool {
        self.active_constructors.borrow_mut().push((
            definition.constructor.callback() as usize,
            registry.map(Dom::from_ref),
        ));
        let result = construct();
        self.active_constructors.borrow_mut().pop();
        result
    }

    pub(crate) fn active_registry(&self, target: HandleObject) -> Option<DomRoot<CustomElementRegistry>> {
        self.active_constructors.borrow().iter().rev()
            .find(|(key, _)| *key == target.get() as usize)
            .and_then(|(_, registry)| registry.as_deref().map(DomRoot::from_ref))
    }

    pub(crate) fn push_new_element_queue(&self) {
        self.stack.borrow_mut().push(ElementQueue::new());
    }

    pub(crate) fn pop_current_element_queue(&self, cx: &mut JSContext) {
        let mut stack: Vec<ElementQueue> = Vec::new();
        mem::swap(&mut stack, &mut *self.stack.borrow_mut());

        if let Some(current_queue) = stack.last() {
            current_queue.invoke_reactions(cx);
        }
        stack.pop();

        mem::swap(&mut *self.stack.borrow_mut(), &mut stack);
        self.stack.borrow_mut().append(&mut stack);
    }

    /// <https://html.spec.whatwg.org/multipage/#enqueue-an-element-on-the-appropriate-element-queue>
    /// Step 4
    pub(crate) fn invoke_backup_element_queue(&self, cx: &mut JSContext) {
        // Step 4.1
        self.backup_queue.invoke_reactions(cx);

        // Step 4.2
        self.processing_backup_element_queue
            .set(BackupElementQueueFlag::NotProcessing);
    }

    /// <https://html.spec.whatwg.org/multipage/#enqueue-an-element-on-the-appropriate-element-queue>
    pub(crate) fn enqueue_element(&self, element: &Element) {
        if let Some(current_queue) = self.stack.borrow().last() {
            // Step 2
            current_queue.append_element(element);
        } else {
            // Step 1.1
            self.backup_queue.append_element(element);

            // Step 1.2
            if self.processing_backup_element_queue.get() == BackupElementQueueFlag::Processing {
                return;
            }

            // Step 1.3
            self.processing_backup_element_queue
                .set(BackupElementQueueFlag::Processing);

            // Step 4
            ScriptThread::enqueue_microtask(Microtask::CustomElementReaction);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#enqueue-a-custom-element-callback-reaction>
    #[cfg_attr(crown, expect(crown::unrooted_must_root))]
    pub(crate) fn enqueue_callback_reaction(
        &self,
        cx: &mut JSContext,
        element: &Element,
        reaction: CallbackReaction,
        definition: Option<Rc<CustomElementDefinition>>,
    ) {
        // Step 1. Let definition be element's custom element definition.
        let definition = match definition.or_else(|| element.get_custom_element_definition()) {
            Some(definition) => definition,
            None => return,
        };

        // Step 2. Let callback be the value of the entry in definition's lifecycle callbacks with
        // key callbackName.
        let (callback, args) = match reaction {
            CallbackReaction::Connected => {
                (definition.callbacks.connected_callback.clone(), Vec::new())
            },
            CallbackReaction::Disconnected => (
                definition.callbacks.disconnected_callback.clone(),
                Vec::new(),
            ),
            CallbackReaction::Adopted(ref old_doc, ref new_doc) => {
                let args = vec![Heap::default(), Heap::default()];
                args[0].set(ObjectValue(old_doc.reflector().get_jsobject().get()));
                args[1].set(ObjectValue(new_doc.reflector().get_jsobject().get()));
                (definition.callbacks.adopted_callback.clone(), args)
            },
            CallbackReaction::AttributeChanged(local_name, old_val, val, namespace) => {
                // Step 5.
                if !definition
                    .observed_attributes
                    .iter()
                    .any(|attr| attr.matches_attribute_name(&local_name))
                {
                    return;
                }

                // We might be here during HTML parsing, rather than
                // during Javscript execution, and so we typically aren't
                // already in a realm here.
                let mut realm = enter_auto_realm(cx, &*element.global());
                let cx = &mut realm;

                let local_name = DOMString::from(&*local_name);
                rooted!(&in(cx) let mut name_value = UndefinedValue());
                local_name.safe_to_jsval(cx, name_value.handle_mut());

                rooted!(&in(cx) let mut old_value = NullValue());
                if let Some((old_val, units)) = old_val {
                    if let Some(units) = units {
                        units.safe_to_jsval(cx, old_value.handle_mut());
                    } else {
                        DOMString::from(&**old_val).safe_to_jsval(cx, old_value.handle_mut());
                    }
                }

                rooted!(&in(cx) let mut value = NullValue());
                if let Some((val, units)) = val {
                    if let Some(units) = units {
                        units.safe_to_jsval(cx, value.handle_mut());
                    } else {
                        DOMString::from(&**val).safe_to_jsval(cx, value.handle_mut());
                    }
                }

                rooted!(&in(cx) let mut namespace_value = NullValue());
                if namespace != ns!() {
                    let namespace = DOMString::from(&*namespace);
                    namespace.safe_to_jsval(cx, namespace_value.handle_mut());
                }

                let args = vec![
                    Heap::default(),
                    Heap::default(),
                    Heap::default(),
                    Heap::default(),
                ];
                args[0].set(name_value.get());
                args[1].set(old_value.get());
                args[2].set(value.get());
                args[3].set(namespace_value.get());

                (
                    definition.callbacks.attribute_changed_callback.clone(),
                    args,
                )
            },
            CallbackReaction::FormAssociated(form) => {
                let args = vec![Heap::default()];
                if let Some(form) = form {
                    args[0].set(ObjectValue(form.reflector().get_jsobject().get()));
                } else {
                    args[0].set(NullValue());
                }
                (definition.callbacks.form_associated_callback.clone(), args)
            },
            CallbackReaction::FormDisabled(disabled) => {
                rooted!(&in(cx) let disabled_value = BooleanValue(disabled));
                let args = vec![Heap::default()];
                args[0].set(disabled_value.get());
                (definition.callbacks.form_disabled_callback.clone(), args)
            },
            CallbackReaction::FormReset => {
                (definition.callbacks.form_reset_callback.clone(), Vec::new())
            },
            CallbackReaction::ConnectedMove => {
                let callback = definition.callbacks.connected_move_callback.clone();
                // Step 3. If callbackName is "connectedMoveCallback" and callback is null:
                if callback.is_none() {
                    // Step 3.1. Let disconnectedCallback be the value of the entry in
                    // definition's lifecycle callbacks with key "disconnectedCallback".
                    let disconnected_callback = definition.callbacks.disconnected_callback.clone();

                    // Step 3.2. Let connectedCallback be the value of the entry in
                    // definition's lifecycle callbacks with key "connectedCallback".
                    let connected_callback = definition.callbacks.connected_callback.clone();

                    // Step 3.3. If connectedCallback and disconnectedCallback are null,
                    // then return.
                    if disconnected_callback.is_none() && connected_callback.is_none() {
                        return;
                    }

                    // Step 3.4. Set callback to the following steps:
                    // Step 3.4.1. If disconnectedCallback is not null, then call
                    // disconnectedCallback with no arguments.
                    if let Some(disconnected_callback) = disconnected_callback {
                        element.push_callback_reaction(disconnected_callback, Box::new([]));
                    }
                    // Step 3.4.2. If connectedCallback is not null, then call
                    // connectedCallback with no arguments.
                    if let Some(connected_callback) = connected_callback {
                        element.push_callback_reaction(connected_callback, Box::new([]));
                    }

                    self.enqueue_element(element);
                    return;
                }

                (callback, Vec::new())
            },
        };

        // Step 4. If callback is null, then return.
        let callback = match callback {
            Some(callback) => callback,
            None => return,
        };

        // Step 6. Add a new callback reaction to element's custom element reaction queue, with
        // callback function callback and arguments args.
        element.push_callback_reaction(callback, args.into_boxed_slice());

        // Step 7. Enqueue an element on the appropriate element queue given element.
        self.enqueue_element(element);
    }

    /// <https://html.spec.whatwg.org/multipage/#enqueue-a-custom-element-upgrade-reaction>
    pub(crate) fn enqueue_upgrade_reaction(
        &self,
        element: &Element,
        definition: Rc<CustomElementDefinition>,
    ) {
        // Step 1. Add a new upgrade reaction to element's custom element reaction queue,
        // with custom element definition definition.
        element.push_upgrade_reaction(definition);

        // Step 2. Enqueue an element on the appropriate element queue given element.
        self.enqueue_element(element);
    }
}

/// <https://html.spec.whatwg.org/multipage/#element-queue>
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct ElementQueue {
    queue: DomRefCell<VecDeque<Dom<Element>>>,
}

impl ElementQueue {
    fn new() -> ElementQueue {
        ElementQueue {
            queue: Default::default(),
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#invoke-custom-element-reactions>
    fn invoke_reactions(&self, cx: &mut JSContext) {
        // Steps 1-2
        while let Some(element) = self.next_element() {
            element.invoke_reactions(cx)
        }
        self.queue.borrow_mut().clear();
    }

    fn next_element(&self) -> Option<DomRoot<Element>> {
        self.queue
            .borrow_mut()
            .pop_front()
            .as_deref()
            .map(DomRoot::from_ref)
    }

    fn append_element(&self, element: &Element) {
        self.queue.borrow_mut().push_back(Dom::from_ref(element));
    }
}

/// <https://html.spec.whatwg.org/multipage/#valid-custom-element-name>
pub(crate) fn is_valid_custom_element_name(name: &str) -> bool {
    if !name.as_bytes().first().is_some_and(u8::is_ascii_lowercase) ||
        !name.contains('-') ||
        name.bytes().any(|b| b.is_ascii_uppercase()) ||
        !is_valid_element_local_name(name)
    {
        return false;
    }

    if name == "annotation-xml" ||
        name == "color-profile" ||
        name == "font-face" ||
        name == "font-face-src" ||
        name == "font-face-uri" ||
        name == "font-face-format" ||
        name == "font-face-name" ||
        name == "missing-glyph"
    {
        return false;
    }

    true
}

fn is_extendable_element_interface(element: &str) -> bool {
    element == "a" ||
        element == "abbr" ||
        element == "acronym" ||
        element == "address" ||
        element == "area" ||
        element == "article" ||
        element == "aside" ||
        element == "audio" ||
        element == "b" ||
        element == "base" ||
        element == "bdi" ||
        element == "bdo" ||
        element == "big" ||
        element == "blockquote" ||
        element == "body" ||
        element == "br" ||
        element == "button" ||
        element == "canvas" ||
        element == "caption" ||
        element == "center" ||
        element == "cite" ||
        element == "code" ||
        element == "col" ||
        element == "colgroup" ||
        element == "data" ||
        element == "datalist" ||
        element == "dd" ||
        element == "del" ||
        element == "details" ||
        element == "dfn" ||
        element == "dialog" ||
        element == "dir" ||
        element == "div" ||
        element == "dl" ||
        element == "dt" ||
        element == "em" ||
        element == "embed" ||
        element == "fieldset" ||
        element == "figcaption" ||
        element == "figure" ||
        element == "font" ||
        element == "footer" ||
        element == "form" ||
        element == "frame" ||
        element == "frameset" ||
        element == "h1" ||
        element == "h2" ||
        element == "h3" ||
        element == "h4" ||
        element == "h5" ||
        element == "h6" ||
        element == "head" ||
        element == "header" ||
        element == "hgroup" ||
        element == "hr" ||
        element == "html" ||
        element == "i" ||
        element == "iframe" ||
        element == "img" ||
        element == "input" ||
        element == "ins" ||
        element == "kbd" ||
        element == "label" ||
        element == "legend" ||
        element == "li" ||
        element == "link" ||
        element == "listing" ||
        element == "main" ||
        element == "map" ||
        element == "mark" ||
        element == "marquee" ||
        element == "menu" ||
        element == "meta" ||
        element == "meter" ||
        element == "nav" ||
        element == "nobr" ||
        element == "noframes" ||
        element == "noscript" ||
        element == "object" ||
        element == "ol" ||
        element == "optgroup" ||
        element == "option" ||
        element == "output" ||
        element == "p" ||
        element == "param" ||
        element == "picture" ||
        element == "plaintext" ||
        element == "pre" ||
        element == "progress" ||
        element == "q" ||
        element == "rp" ||
        element == "rt" ||
        element == "ruby" ||
        element == "s" ||
        element == "samp" ||
        element == "script" ||
        element == "section" ||
        element == "select" ||
        element == "slot" ||
        element == "small" ||
        element == "source" ||
        element == "span" ||
        element == "strike" ||
        element == "strong" ||
        element == "style" ||
        element == "sub" ||
        element == "summary" ||
        element == "sup" ||
        element == "table" ||
        element == "tbody" ||
        element == "td" ||
        element == "template" ||
        element == "textarea" ||
        element == "tfoot" ||
        element == "th" ||
        element == "thead" ||
        element == "time" ||
        element == "title" ||
        element == "tr" ||
        element == "tt" ||
        element == "track" ||
        element == "u" ||
        element == "ul" ||
        element == "var" ||
        element == "video" ||
        element == "wbr" ||
        element == "xmp"
}
