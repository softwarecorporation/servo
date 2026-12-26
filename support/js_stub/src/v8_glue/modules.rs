/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use super::{CURRENT_REALM, set_pending_exception, with_scope};
use crate::bindings_bridge::{jsval_to_v8, v8_to_jsval};
use crate::jsapi::ModuleType;
use rusty_v8 as v8;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::OnceLock;

type ScriptOrigin = (String, Option<String>);
type DynamicImport =
    fn(&mut crate::context::JSContext, Option<ScriptOrigin>, String, ModuleType, ImportResolver);
static DYNAMIC_IMPORT: OnceLock<DynamicImport> = OnceLock::new();

pub fn set_dynamic_import_handler(handler: DynamicImport) {
    let _ = DYNAMIC_IMPORT.set(handler);
}

static MODULE_ERROR_REPORTER: OnceLock<fn(&mut crate::context::JSContext)> = OnceLock::new();

pub fn set_module_error_reporter(handler: fn(&mut crate::context::JSContext)) {
    let _ = MODULE_ERROR_REPORTER.set(handler);
}

fn report_module_rejection(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    let _realm = super::enter_binding_realm(scope);
    if let Some(report) = MODULE_ERROR_REPORTER.get()
        && let Some(mut cx) = super::thread_js_context()
    {
        set_pending_exception(v8_to_jsval(scope, args.get(0)));
        super::in_caller_scope(scope, || report(&mut cx));
    }
}

// V8 retains these primitives with the script, even when only a function survives.
// Keep the original base independent of sourceURL comments and display names.
pub(super) fn import_options<'s>(
    scope: &v8::PinScope<'s, '_>,
    base: v8::Local<'s, v8::String>,
    options: Option<&str>,
) -> Option<v8::Local<'s, v8::Data>> {
    if base.length() == 0 {
        return None;
    }
    let data = v8::PrimitiveArray::new(scope, 1 + usize::from(options.is_some()));
    data.set(scope, 0, base.into());
    if let Some(options) = options {
        data.set(scope, 1, v8::String::new(scope, options)?.into());
    }
    Some(data.into())
}

fn string_field(scope: &v8::PinScope, data: &v8::FixedArray, index: usize) -> Option<String> {
    let value = v8::Local::<v8::String>::try_from(data.get(scope, index)?).ok()?;
    Some(value.to_rust_string_lossy(scope))
}

fn script_origin(scope: &v8::PinScope, options: v8::Local<v8::Data>) -> Option<ScriptOrigin> {
    let data = v8::Local::<v8::FixedArray>::try_from(options).ok()?;
    Some((
        string_field(scope, &data, 0)?,
        string_field(scope, &data, 1),
    ))
}

pub fn current_script_origin() -> Option<ScriptOrigin> {
    with_scope(|scope| script_origin(scope, scope.get_current_host_defined_options()?))
}

type ImportMetaResolver = fn(&mut crate::context::JSContext, String, String) -> Option<String>;
static IMPORT_META_RESOLVER: OnceLock<ImportMetaResolver> = OnceLock::new();

pub fn set_import_meta_resolver(handler: ImportMetaResolver) {
    let _ = IMPORT_META_RESOLVER.set(handler);
}

pub(super) extern "C" fn initialize_import_meta(
    context: v8::Local<v8::Context>,
    _: v8::Local<v8::Module>,
    meta: v8::Local<v8::Object>,
) {
    // SAFETY: V8 calls this synchronously on the module's first import.meta access.
    v8::callback_scope!(unsafe scope, context);
    // The module is on the stack now, but a detached resolve can run from any
    // script later. Capture the original base, not the writable meta.url.
    let Some(options) = scope.get_current_host_defined_options() else {
        return;
    };
    let Ok(options) = v8::Local::<v8::FixedArray>::try_from(options) else {
        return;
    };
    let Some(base) = options
        .get(scope, 0)
        .and_then(|item| v8::Local::<v8::String>::try_from(item).ok())
    else {
        return;
    };
    let Some(resolve) = v8::Function::builder(import_meta_resolve)
        .data(base.into())
        .length(1)
        .constructor_behavior(v8::ConstructorBehavior::Throw)
        .build(scope)
    else {
        return;
    };
    let (Some(name), Some(url)) = (
        v8::String::new(scope, "resolve"),
        v8::String::new(scope, "url"),
    ) else {
        return;
    };
    resolve.set_name(name);
    meta.create_data_property(scope, url.into(), base.into());
    meta.create_data_property(scope, name.into(), resolve.into());
}

fn import_meta_resolve(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut result: v8::ReturnValue,
) {
    let _realm = super::enter_binding_realm(scope);
    let Some(specifier) = args.get(0).to_string(scope) else {
        return; // Preserve the exception from ToString.
    };
    if let Some(handler) = IMPORT_META_RESOLVER.get()
        && let Some(mut cx) = super::thread_js_context()
    {
        let base = args.data().to_rust_string_lossy(scope);
        let specifier = specifier.to_rust_string_lossy(scope);
        if let Some(url) = super::in_caller_scope(scope, || handler(&mut cx, base, specifier))
            && let Some(url) = v8::String::new(scope, &url)
        {
            result.set(url.into());
            return;
        }
    }
    if let Some(message) = v8::String::new(scope, "Could not resolve module specifier") {
        let error = v8::Exception::type_error(scope, message);
        scope.throw_exception(error);
    }
}

enum AttributeError {
    UnsupportedKey,
    UnsupportedType,
}

// Static attributes include a source offset after each pair; dynamic ones do not.
fn import_type(
    scope: &v8::PinScope,
    attributes: v8::Local<v8::FixedArray>,
    entry_length: usize,
) -> Result<ModuleType, AttributeError> {
    if attributes.length() == 0 {
        return Ok(ModuleType::JavaScript);
    }
    if attributes.length() != entry_length
        || string_field(scope, &attributes, 0).as_deref() != Some("type")
    {
        return Err(AttributeError::UnsupportedKey);
    }
    match string_field(scope, &attributes, 1).as_deref() {
        Some("json") => Ok(ModuleType::JSON),
        Some("css") => Ok(ModuleType::CSS),
        _ => Err(AttributeError::UnsupportedType),
    }
}

pub(super) fn dynamic_import<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    options: v8::Local<'s, v8::Data>,
    _: v8::Local<'s, v8::Value>,
    specifier: v8::Local<'s, v8::String>,
    attributes: v8::Local<'s, v8::FixedArray>,
) -> Option<v8::Local<'s, v8::Promise>> {
    let _realm = super::enter_binding_realm(scope);
    let resolver = v8::PromiseResolver::new(scope)?;
    let promise = resolver.get_promise(scope);
    if let Some(handler) = DYNAMIC_IMPORT.get()
        && let Ok(module_type) = import_type(scope, attributes, 2)
        && let Some(mut cx) = super::thread_js_context()
    {
        let origin = script_origin(scope, options);
        let specifier = specifier.to_rust_string_lossy(scope);
        let capability = ImportResolver(v8::Global::new(scope, resolver));
        super::in_caller_scope(scope, || {
            handler(&mut cx, origin, specifier, module_type, capability)
        });
        return Some(promise);
    }
    let message = v8::String::new(scope, "Unsupported module import")?;
    let error = v8::Exception::type_error(scope, message);
    resolver.reject(scope, error)?;
    Some(promise)
}

/// The loader owns the capability until evaluation installs V8 reactions.
pub struct ImportResolver(pub(super) v8::Global<v8::PromiseResolver>);

impl ImportResolver {
    pub fn reject(self, reason: crate::jsapi::JSVal) {
        super::promises::enqueue(|scope| {
            let resolver = v8::Local::new(scope, self.0);
            resolver.reject(scope, jsval_to_v8(scope, reason)?)
        });
    }
}

fn finish_import<const REJECT: bool>(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    let Ok(data) = v8::Local::<v8::Array>::try_from(args.data()) else {
        return;
    };
    let Some(value) = data.get_index(scope, 0) else {
        return;
    };
    // SAFETY: evaluate_import creates this private array with the resolver
    // in slot zero. Neither the array nor its elements are read from page code.
    let resolver: v8::Local<v8::PromiseResolver> = unsafe { v8::Local::cast_unchecked(value) };
    if REJECT {
        resolver.reject(scope, args.get(0));
    } else if let Some(namespace) = data.get_index(scope, 1) {
        resolver.resolve(scope, namespace);
    }
}

/// Servo's module map owns the records. Import cycles must not keep them alive.
pub struct BoundModule {
    module: v8::Global<v8::Module>,
    realm: usize,
    requests: Vec<(String, ModuleType)>,
    dependencies: RefCell<HashMap<(String, ModuleType), Weak<BoundModule>>>,
}

type Graph = HashMap<i32, Rc<BoundModule>>;

fn resolve<'s>(
    context: v8::Local<'s, v8::Context>,
    specifier: v8::Local<'s, v8::String>,
    attributes: v8::Local<'s, v8::FixedArray>,
    referrer: v8::Local<'s, v8::Module>,
) -> Option<v8::Local<'s, v8::Module>> {
    // SAFETY: V8 invokes this callback synchronously during instantiation.
    v8::callback_scope!(unsafe scope, context);
    let name = specifier.to_rust_string_lossy(scope);
    let dependency = context.get_slot::<Graph>().and_then(|graph| {
        let module_type = import_type(scope, attributes, 3).ok()?;
        graph
            .get(&referrer.script_id()?)?
            .dependencies
            .borrow()
            .get(&(name, module_type))?
            .upgrade()
    });
    if let Some(record) = dependency {
        return Some(v8::Local::new(scope, &record.module));
    }
    let error = v8::Exception::type_error(scope, specifier);
    scope.throw_exception(error);
    None
}

pub enum SyntheticModule<'a> {
    Json(&'a str),
    StyleSheet(*mut crate::jsapi::JSObject),
}

fn evaluate_synthetic<'s>(
    context: v8::Local<'s, v8::Context>,
    _: v8::Local<'s, v8::Module>,
) -> Option<v8::Local<'s, v8::Value>> {
    // SAFETY: V8 invokes this callback synchronously during synthetic evaluation.
    v8::callback_scope!(unsafe scope, context);
    let resolver = v8::PromiseResolver::new(scope)?;
    resolver.resolve(scope, v8::undefined(scope).into())?;
    Some(resolver.get_promise(scope).into())
}

impl BoundModule {
    pub fn compile_synthetic(source: SyntheticModule<'_>, filename: &str) -> Option<Rc<Self>> {
        let realm = CURRENT_REALM.with(|current| *current.borrow())?;
        with_scope(|hs| {
            v8::tc_scope!(scope, hs);
            let value = match source {
                SyntheticModule::Json(text) => {
                    let text = v8::String::new(scope, text)?;
                    v8::json::parse(scope, text)
                }
                SyntheticModule::StyleSheet(sheet) => {
                    super::object_local(scope, sheet).map(Into::into)
                }
            };
            let Some(value) = value else {
                if let Some(error) = scope.exception() {
                    set_pending_exception(v8_to_jsval(scope, error));
                }
                return None;
            };
            let name = v8::String::new(scope, filename)?;
            let default = v8::String::new(scope, "default")?;
            let module =
                v8::Module::create_synthetic_module(scope, name, &[default], evaluate_synthetic);
            // These modules have no dependencies. The export cell owns the value.
            if module.instantiate_module(scope, resolve) != Some(true)
                || module.set_synthetic_module_export(scope, default, value) != Some(true)
            {
                if let Some(error) = scope.exception() {
                    set_pending_exception(v8_to_jsval(scope, error));
                }
                return None;
            }
            Some(Rc::new(Self {
                module: v8::Global::new(scope, module),
                realm,
                requests: Vec::new(),
                dependencies: RefCell::default(),
            }))
        })
    }

    pub fn compile(
        source: &str,
        filename: &str,
        line: u32,
        options: Option<&str>,
    ) -> Option<Rc<Self>> {
        let realm = CURRENT_REALM.with(|current| *current.borrow())?;
        with_scope(|hs| {
            v8::tc_scope!(scope, hs);
            let text = v8::String::new(scope, source)?;
            let name = v8::String::new(scope, filename)?;
            let origin = v8::ScriptOrigin::new(
                scope,
                name.into(),
                line.saturating_sub(1) as i32,
                0,
                false,
                -1,
                None,
                false,
                false,
                true,
                import_options(scope, name, options),
            );
            let mut source = v8::script_compiler::Source::new(text, Some(&origin));
            let Some(module) = v8::script_compiler::compile_module(scope, &mut source) else {
                if let Some(error) = scope.exception() {
                    set_pending_exception(v8_to_jsval(scope, error));
                }
                return None;
            };
            let imports = module.get_module_requests();
            let mut requests = Vec::with_capacity(imports.length());
            for index in 0..imports.length() {
                let request =
                    v8::Local::<v8::ModuleRequest>::try_from(imports.get(scope, index)?).ok()?;
                let module_type = match import_type(scope, request.get_import_attributes(), 3) {
                    Ok(kind) if request.get_phase() == v8::ModuleImportPhase::kEvaluation => kind,
                    Err(AttributeError::UnsupportedKey) => {
                        let msg = v8::String::new(scope, "Unsupported import attribute key")?;
                        let error = v8::Exception::syntax_error(scope, msg);
                        set_pending_exception(v8_to_jsval(scope, error));
                        return None;
                    }
                    _ => {
                        let msg = v8::String::new(scope, "Unsupported module type or phase")?;
                        let error = v8::Exception::type_error(scope, msg);
                        set_pending_exception(v8_to_jsval(scope, error));
                        return None;
                    }
                };
                requests.push((
                    request.get_specifier().to_rust_string_lossy(scope),
                    module_type,
                ));
            }
            Some(Rc::new(Self {
                module: v8::Global::new(scope, module),
                realm,
                requests,
                dependencies: RefCell::default(),
            }))
        })
    }

    pub fn requests(&self) -> &[(String, ModuleType)] {
        &self.requests
    }

    pub fn is_linked(&self) -> bool {
        with_scope(|scope| {
            matches!(
                v8::Local::new(scope, &self.module).get_status(),
                v8::ModuleStatus::Instantiated
                    | v8::ModuleStatus::Evaluating
                    | v8::ModuleStatus::Evaluated
            )
        })
    }

    pub fn bind(&self, name: &str, module_type: ModuleType, dependency: &Rc<Self>) {
        if dependency.realm == self.realm {
            self.dependencies
                .borrow_mut()
                .insert((name.to_owned(), module_type), Rc::downgrade(dependency));
        }
    }

    pub fn link(self: &Rc<Self>) -> bool {
        let _realm = crate::realms::AutoRealm::new((), self.realm as *mut crate::jsapi::JSObject);
        with_scope(|hs| {
            v8::tc_scope!(scope, hs);
            let module = v8::Local::new(scope, &self.module);
            if module.get_status() != v8::ModuleStatus::Uninstantiated {
                return true;
            }
            let mut graph = Graph::new();
            let mut pending = vec![self.clone()];
            while let Some(record) = pending.pop() {
                // Only modules with unresolved imports can be referrers in resolve().
                if record.requests.is_empty() {
                    continue;
                }
                let local = v8::Local::new(scope, &record.module);
                if local.get_status() != v8::ModuleStatus::Uninstantiated {
                    continue;
                }
                if let Some(id) = local.script_id() {
                    if graph.insert(id, record.clone()).is_none() {
                        pending.extend(
                            record
                                .dependencies
                                .borrow()
                                .values()
                                .filter_map(Weak::upgrade),
                        );
                    }
                }
            }
            let context = scope.get_current_context();
            context.set_slot(Rc::new(graph));
            let linked = module.instantiate_module(scope, resolve);
            context.remove_slot::<Graph>();
            if scope.has_terminated() {
                return false;
            }
            if let Some(error) = scope.exception() {
                set_pending_exception(v8_to_jsval(scope, error));
            }
            linked == Some(true)
        })
    }

    fn with_evaluation<T>(
        &self,
        finish: impl FnOnce(&mut v8::PinScope, v8::Local<v8::Module>, v8::Local<v8::Value>) -> Option<T>,
    ) -> Option<T> {
        let _realm = crate::realms::AutoRealm::new((), self.realm as *mut crate::jsapi::JSObject);
        with_scope(|hs| {
            v8::tc_scope!(scope, hs);
            let module = v8::Local::new(scope, &self.module);
            // V8 reuses the cycle root's promise, including pending TLA and rejections.
            if !matches!(
                module.get_status(),
                v8::ModuleStatus::Instantiated
                    | v8::ModuleStatus::Evaluated
                    | v8::ModuleStatus::Errored
            ) {
                return None;
            }
            let result = module.evaluate(scope);
            if scope.has_terminated() {
                return None;
            }
            if let Some(error) = scope.exception() {
                set_pending_exception(v8_to_jsval(scope, error));
                return None;
            }
            finish(scope, module, result?)
        })
    }

    pub fn evaluate(&self) -> bool {
        self.with_evaluation(|scope, module, result| {
            if module.get_status() == v8::ModuleStatus::Errored {
                set_pending_exception(v8_to_jsval(scope, module.get_exception()));
                return None;
            }
            // Each script element must report a later rejection, even when
            // several elements share the same pending top-level evaluation.
            let promise = v8::Local::<v8::Promise>::try_from(result).ok()?;
            if promise.state() == v8::PromiseState::Pending {
                let report = v8::Function::new(scope, report_module_rejection)?;
                promise.catch(scope, report)?;
            }
            Some(())
        })
        .is_some()
    }

    pub fn evaluate_import(&self, capability: &ImportResolver) -> bool {
        self.with_evaluation(|scope, module, result| {
            let promise = v8::Local::<v8::Promise>::try_from(result).ok()?;
            let resolver = v8::Local::new(scope, &capability.0);
            let data = v8::Array::new_with_elements(
                scope,
                &[resolver.into(), module.get_module_namespace()],
            );
            let fulfill = v8::Function::builder(finish_import::<false>)
                .constructor_behavior(v8::ConstructorBehavior::Throw)
                .data(data.into())
                .build(scope)?;
            if promise.state() == v8::PromiseState::Fulfilled {
                // Preserve the reaction's FIFO position without a throwaway chained promise.
                scope.enqueue_microtask(fulfill);
            } else {
                let reject = v8::Function::builder(finish_import::<true>)
                    .constructor_behavior(v8::ConstructorBehavior::Throw)
                    .data(data.into())
                    .build(scope)?;
                promise.then2(scope, fulfill, reject)?;
            }
            // A worker may have no further script entry after its fetch task.
            super::promises::request_checkpoint();
            Some(())
        })
        .is_some()
    }
}
