/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! An implementation of ecma262's [LoadRequestedModules](https://tc39.es/ecma262/#sec-LoadRequestedModules)
//! Partly inspired by mozjs implementation: <https://searchfox.org/firefox-main/source/js/src/vm/Modules.cpp#1450>

#![expect(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use js::context::JSContext;
use js::jsapi::ModuleType;
use js::realm::CurrentRealm;
use js::rust::wrappers2::JS_IsExceptionPending;
use js::v8_glue::ImportResolver;
use net_traits::request::{Destination, Referrer};
use script_bindings::settings_stack::run_a_script;
use servo_url::ServoUrl;

use crate::DomTypeHolder;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::globalscope::GlobalScope;
use crate::dom::window::Window;
use crate::realms::enter_auto_realm;
use crate::script_module::{
    ModuleFetchClient, ModuleHandler, ModuleScript, ModuleStatus, ModuleTree, RethrowError, ScriptFetchOptions,
    fetch_a_single_module_script, fetch_the_descendants_and_link_module_script, gen_type_error,
};

pub(crate) enum Payload {
    GraphRecord {
        state: Rc<GraphLoadingState>,
        referrer: Rc<ModuleTree>,
        request_index: usize,
    },
    PromiseRecord(ImportResolver),
}

#[derive(JSTraceable)]
pub(crate) enum ModuleFailure {
    Fetch,
    Rethrow(RethrowError),
}

#[derive(JSTraceable)]
pub(crate) struct LoadState {
    pub(crate) failure: RefCell<Option<ModuleFailure>>,
    #[no_trace]
    pub(crate) destination: Destination,
    #[no_trace]
    pub(crate) fetch_client: ModuleFetchClient,
}

/// <https://tc39.es/ecma262/#graphloadingstate-record>
pub(crate) struct GraphLoadingState {
    /// Taking the only completion ends loading, even with outstanding fetches.
    completion: RefCell<Option<ModuleHandler>>,
    /// [[PendingModulesCount]]
    pending_modules_count: Cell<u32>,
    /// [[Visited]]
    visited: RefCell<HashSet<*const ModuleTree>>,
    /// [[HostDefined]]
    load_state: Rc<LoadState>,
}

/// <https://tc39.es/ecma262/#sec-LoadRequestedModules>
pub(crate) fn load_requested_modules(
    cx: &mut CurrentRealm,
    module: Rc<ModuleTree>,
    load_state: Rc<LoadState>,
    completion: ModuleHandler,
) {
    // Step 3. Let state be the GraphLoadingState Record
    // { [[IsLoading]]: true, [[PendingModulesCount]]: 1, [[Visited]]: « », [[PromiseCapability]]: pc, [[HostDefined]]: hostDefined }.
    let state = GraphLoadingState {
        completion: RefCell::new(Some(completion)),
        pending_modules_count: Cell::new(1),
        visited: RefCell::new(HashSet::new()),
        load_state,
    };

    // Step 4. Perform InnerModuleLoading(state, module).
    inner_module_loading(cx, &Rc::new(state), module);
}

/// <https://tc39.es/ecma262/#sec-InnerModuleLoading>
fn inner_module_loading(
    cx: &mut CurrentRealm,
    state: &Rc<GraphLoadingState>,
    module: Rc<ModuleTree>,
) {
    // Step 1. Assert: state.[[IsLoading]] is true.
    assert!(state.completion.borrow().is_some());

    // Inline modules can share a base URL without sharing a record.
    let first_visit = state.visited.borrow_mut().insert(Rc::as_ptr(&module));
    if let Some(record) = &module.record
        && first_visit
        // A linked dependency already has its whole graph. Evaluation, including
        // top-level await, still belongs to V8 when the new root executes.
        && !record.requests().is_empty()
        && !record.is_linked()
    {
        let requested_modules_count = record.requests().len() as u32;

        // c. Set state.[[PendingModulesCount]] to state.[[PendingModulesCount]] + requestedModulesCount.
        let pending_modules_count = state.pending_modules_count.get();
        state
            .pending_modules_count
            .set(pending_modules_count + requested_modules_count);

        // d. For each ModuleRequest Record request of module.[[RequestedModules]], do
        for (request_index, (specifier, module_type)) in record.requests().iter().enumerate() {
            let realm = CurrentRealm::assert(&mut *cx);
            let global = GlobalScope::from_current_realm(&realm);

            // ii. Else if module.[[LoadedModules]] contains a LoadedModuleRequest Record record
            // such that ModuleRequestsEqual(record, request) is true, then
            let loaded_module =
                module.find_descendant_inside_module_map(&global, request_index, *module_type);

            match loaded_module {
                // 1. Perform InnerModuleLoading(state, record.[[Module]]).
                Some(module) => inner_module_loading(cx, state, module),
                // iii. Else,
                None => {
                    // 1. Perform HostLoadImportedModule(module, request, state.[[HostDefined]], state).
                    host_load_imported_module(
                        cx,
                        module.metadata.as_ref(),
                        specifier,
                        *module_type,
                        Payload::GraphRecord {
                            state: state.clone(),
                            referrer: module.clone(),
                            request_index,
                        },
                    );
                },
            }
            // iv. If state.[[IsLoading]] is false, return unused.
            if state.completion.borrow().is_none() {
                return;
            }
        }
    }

    // Step 3. Assert: state.[[PendingModulesCount]] ≥ 1.
    assert!(state.pending_modules_count.get() >= 1);

    // Step 4. Set state.[[PendingModulesCount]] to state.[[PendingModulesCount]] - 1.
    let pending_modules_count = state.pending_modules_count.get();
    state.pending_modules_count.set(pending_modules_count - 1);

    // Step 5. If state.[[PendingModulesCount]] = 0, then
    if state.pending_modules_count.get() == 0 {
        let completion = state.completion.take().unwrap();
        let global = GlobalScope::from_current_realm(cx);
        completion.enqueue(cx, &global);
    }

    // Step 6. Return unused.
}

/// <https://tc39.es/ecma262/#sec-ContinueModuleLoading>
fn continue_module_loading(
    cx: &mut CurrentRealm,
    state: &Rc<GraphLoadingState>,
    module_completion: Result<Rc<ModuleTree>, ModuleFailure>,
) {
    // Step 1. If state.[[IsLoading]] is false, return unused.
    if state.completion.borrow().is_none() {
        return;
    }

    match module_completion {
        // Step 2. If moduleCompletion is a normal completion, then
        // a. Perform InnerModuleLoading(state, moduleCompletion.[[Value]]).
        Ok(module) => inner_module_loading(cx, state, module),

        // Step 3. Else,
        Err(failure) => {
            let completion = state.completion.take().unwrap();
            state.load_state.failure.replace(Some(failure));
            let global = GlobalScope::from_current_realm(cx);
            completion.enqueue(cx, &global);
        },
    }

    // Step 4. Return unused.
}

/// <https://tc39.es/ecma262/#sec-FinishLoadingImportedModule>
fn finish_loading_imported_module(
    cx: &mut CurrentRealm,
    payload: Payload,
    result: Result<Rc<ModuleTree>, ModuleFailure>,
) {
    match payload {
        // Step 2. If payload is a GraphLoadingState Record, then
        Payload::GraphRecord {
            state,
            referrer,
            request_index,
        } => {
            // Step 1. If result is a normal completion, then
            if let Ok(ref module) = result {
                referrer.insert_module_dependency(module, request_index);
            }

            // a. Perform ContinueModuleLoading(payload, result).
            continue_module_loading(cx, &state, result);
        },

        // Step 3. Else,
        // a. Perform ContinueDynamicImport(payload, result).
        Payload::PromiseRecord(promise) => continue_dynamic_import(cx, promise, result),
    }

    // 4. Return unused.
}

/// <https://tc39.es/ecma262/#sec-ContinueDynamicImport>
fn continue_dynamic_import(
    cx: &mut CurrentRealm,
    promise: ImportResolver,
    module_completion: Result<Rc<ModuleTree>, ModuleFailure>,
) {
    let global = GlobalScope::from_current_realm(cx);
    let module = match module_completion {
        Ok(module) => module,
        Err(ModuleFailure::Rethrow(exception)) => return promise.reject(exception.handle().get()),
        Err(ModuleFailure::Fetch) => {
            let error = gen_type_error(cx, &global, Error::Type(c"Module fetching failed".to_owned()));
            return promise.reject(error.handle().get());
        },
    };
    let global_scope = global.clone();
    fetch_the_descendants_and_link_module_script(
        cx,
        &global,
        module,
        ModuleFetchClient::from_global_scope(&global),
        Destination::Script,
        move |cx, module| {
            let mut realm = enter_auto_realm(cx, &*global_scope);
            let cx = &mut realm.current_realm();
            let Some(module) = module else {
                let error = gen_type_error(cx, &global_scope, Error::Type(c"Module fetching failed".to_owned()));
                return promise.reject(error.handle().get());
            };
            if let Some(error) = module.get_rethrow_error().borrow().as_ref() {
                return promise.reject(error.handle().get());
            }
            let Some(record) = &module.record else {
                let error = gen_type_error(cx, &global_scope, Error::Type(c"Unsupported module type".to_owned()));
                return promise.reject(error.handle().get());
            };

            run_a_script::<DomTypeHolder, _, _>(cx, &global_scope, |cx| {
                // Termination can interrupt evaluation without a catchable exception.
                if !record.evaluate_import(&promise) && unsafe { JS_IsExceptionPending(cx) } {
                    let error = RethrowError::from_pending_exception(cx);
                    promise.reject(error.handle().get());
                }
            });
        },
    );
}

/// <https://html.spec.whatwg.org/multipage/#hostloadimportedmodule>
pub(crate) fn host_load_imported_module(
    cx: &mut CurrentRealm,
    referencing_script: Option<&ModuleScript>,
    specifier: &str,
    module_type: ModuleType,
    payload: Payload,
) {
    // Step 1. Let settingsObject be the current settings object.
    let realm = CurrentRealm::assert(&mut *cx);
    let mut global_scope = GlobalScope::from_current_realm(&realm);

    // TODO Step 2. If settingsObject's global object implements WorkletGlobalScope or ServiceWorkerGlobalScope and loadState is undefined, then:

    // Step 6. If referrer is a Script Record or a Cyclic Module Record, then:
    let (original_fetch_options, fetch_referrer) = match referencing_script {
        Some(module) => (
            // Step 6.4. Set originalFetchOptions to referencingScript's fetch options.
            module.options.clone(),
            // Step 6.3. Set fetchReferrer to referencingScript's base URL.
            Referrer::ReferrerUrl(module.base_url.clone()),
        ),
        None => (
            // Step 4. Let originalFetchOptions be the default script fetch options.
            ScriptFetchOptions::default_classic_script(),
            // Step 5. Let fetchReferrer be "client".
            global_scope.get_referrer(),
        ),
    };

    // TODO: investigate providing a `ModuleOwner` to classic scripts.
    let script_owner = referencing_script.and_then(|script| script.owner.clone());

    // Step 6.2. Set settingsObject to referencingScript's settings object.
    if let Some(ref owner) = script_owner {
        global_scope = owner.root();
    }

    let global = &global_scope.clone();

    // Step 8 Let url be the result of resolving a module specifier given referencingScript and moduleRequest.[[Specifier]],
    // catching any exceptions. If they throw an exception, let resolutionError be the thrown exception.
    let url = ModuleTree::resolve_module_specifier(global, referencing_script, specifier);

    // Step 9 If the previous step threw an exception, then:
    if let Err(error) = url {
        let resolution_error = gen_type_error(cx, &global_scope, error);

        finish_loading_imported_module(cx, payload, Err(ModuleFailure::Rethrow(resolution_error)));

        // Step 9.3. Return.
        return;
    };

    let url = url.unwrap();

    // A successful dynamic import can reuse the typed module map entry before
    // constructing fetch options or snapshotting the client's policy container.
    if matches!(payload, Payload::PromiseRecord(_)) &&
        let Some(ModuleStatus::Loaded(Some(module))) = global.get_module_map_entry(&(url.clone(), module_type)) &&
        module.get_parse_error().is_none()
    {
        return finish_loading_imported_module(cx, payload, Ok(module));
    }

    // Step 10. Let fetchOptions be the result of getting the descendant script fetch options given
    // originalFetchOptions, url, and settingsObject.
    let fetch_options = original_fetch_options.descendant_fetch_options(&url, &global_scope);

    // Step 13. If loadState is not undefined, then:
    // Note: loadState is undefined only in dynamic imports
    let (destination, fetch_client) = match &payload {
        // Step 13.1. Set destination to loadState.[[Destination]].
        // Step 13.2. Set fetchClient to loadState.[[FetchClient]].
        Payload::GraphRecord { state, .. } => (
            state.load_state.destination,
            state.load_state.fetch_client.clone(),
        ),
        Payload::PromiseRecord(_) => (
            // Step 11. Let destination be "script".
            Destination::Script,
            // Step 12. Let fetchClient be settingsObject.
            ModuleFetchClient::from_global_scope(&global_scope),
        ),
    };

    let on_single_fetch_complete =
        move |cx: &mut JSContext, module_tree: Option<Rc<ModuleTree>>| {
            let mut realm = CurrentRealm::assert(&mut *cx);
            let cx = &mut realm;

            // Step 1. Let completion be null.
            let completion = match module_tree {
                // Step 2. If moduleScript is null, then set completion to ThrowCompletion(a new TypeError).
                None => Err(ModuleFailure::Fetch),
                Some(module_tree) => {
                    // Step 3. Otherwise, if moduleScript's parse error is not null, then:
                    // Step 3.1 Let parseError be moduleScript's parse error.
                    if let Some(parse_error) = module_tree.get_parse_error() {
                        // Step 3.2 Set completion to ThrowCompletion(parseError).
                        Err(ModuleFailure::Rethrow(parse_error.clone()))
                    } else {
                        // Step 4. Otherwise, set completion to NormalCompletion(moduleScript's record).
                        Ok(module_tree)
                    }
                },
            };

            // Step 5. Perform FinishLoadingImportedModule(referrer, moduleRequest, payload, completion).
            finish_loading_imported_module(cx, payload, completion);
        };

    // Step 14 Fetch a single imported module script given url, fetchClient, destination, fetchOptions, settingsObject,
    // fetchReferrer, moduleRequest, and onSingleFetchComplete as defined below.
    // If loadState is not undefined and loadState.[[PerformFetch]] is not null, pass loadState.[[PerformFetch]] along as well.
    fetch_a_single_imported_module_script(
        cx,
        url,
        fetch_client,
        global,
        destination,
        fetch_options,
        fetch_referrer,
        module_type,
        on_single_fetch_complete,
    );
}

/// <https://html.spec.whatwg.org/multipage/#fetch-a-single-imported-module-script>
#[expect(clippy::too_many_arguments)]
fn fetch_a_single_imported_module_script(
    cx: &mut JSContext,
    url: ServoUrl,
    fetch_client: ModuleFetchClient,
    global: &GlobalScope,
    destination: Destination,
    options: ScriptFetchOptions,
    referrer: Referrer,
    module_type: ModuleType,
    on_complete: impl FnOnce(&mut JSContext, Option<Rc<ModuleTree>>) + 'static,
) {
    // Step 3. If the result of running the module type allowed steps given moduleType and settingsObject is false,
    // then run onComplete given null, and return.
    match module_type {
        ModuleType::Unknown => return on_complete(cx, None),
        ModuleType::CSS if !global.is::<Window>() => return on_complete(cx, None),
        ModuleType::JavaScript | ModuleType::JSON | ModuleType::CSS => (),
    }

    // Step 4. Fetch a single module script given url, fetchClient, destination, options, settingsObject, referrer,
    // moduleRequest, false, and onComplete. If performFetch was given, pass it along as well.
    fetch_a_single_module_script(
        cx,
        url,
        fetch_client,
        global,
        destination,
        options,
        referrer,
        Some(module_type),
        false,
        on_complete,
    );
}
