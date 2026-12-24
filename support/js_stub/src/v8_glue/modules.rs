/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use super::{CURRENT_REALM, set_pending_exception, with_scope};
use crate::bindings_bridge::v8_to_jsval;
use rusty_v8 as v8;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

/// Servo's module map owns the records. Import cycles must not keep them alive.
pub struct BoundModule {
    module: v8::Global<v8::Module>,
    realm: usize,
    requests: Vec<String>,
    dependencies: RefCell<HashMap<String, Weak<BoundModule>>>,
}

type Graph = HashMap<i32, Rc<BoundModule>>;

fn resolve<'s>(
    context: v8::Local<'s, v8::Context>,
    specifier: v8::Local<'s, v8::String>,
    _: v8::Local<'s, v8::FixedArray>,
    referrer: v8::Local<'s, v8::Module>,
) -> Option<v8::Local<'s, v8::Module>> {
    // SAFETY: V8 invokes this callback synchronously during instantiation.
    v8::callback_scope!(unsafe scope, context);
    let name = specifier.to_rust_string_lossy(scope);
    let dependency = context.get_slot::<Graph>().and_then(|graph| {
        graph
            .get(&referrer.script_id()?)?
            .dependencies
            .borrow()
            .get(&name)?
            .upgrade()
    });
    if let Some(record) = dependency {
        return Some(v8::Local::new(scope, &record.module));
    }
    let error = v8::Exception::type_error(scope, specifier);
    scope.throw_exception(error);
    None
}

impl BoundModule {
    pub fn compile(source: &str, filename: &str, line: u32) -> Option<Rc<Self>> {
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
                None,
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
                if request.get_import_attributes().length() != 0
                    || request.get_phase() != v8::ModuleImportPhase::kEvaluation
                {
                    let msg =
                        v8::String::new(scope, "Unsupported module import attributes or phase")?;
                    let error = v8::Exception::type_error(scope, msg);
                    set_pending_exception(v8_to_jsval(scope, error));
                    return None;
                }
                requests.push(request.get_specifier().to_rust_string_lossy(scope));
            }
            Some(Rc::new(Self {
                module: v8::Global::new(scope, module),
                realm,
                requests,
                dependencies: RefCell::default(),
            }))
        })
    }

    pub fn requests(&self) -> &[String] {
        &self.requests
    }

    pub fn bind(&self, name: &str, dependency: &Rc<Self>) {
        if dependency.realm == self.realm {
            self.dependencies
                .borrow_mut()
                .insert(name.to_owned(), Rc::downgrade(dependency));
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
                let local = v8::Local::new(scope, &record.module);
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
            if let Some(error) = scope.exception() {
                set_pending_exception(v8_to_jsval(scope, error));
            }
            linked == Some(true)
        })
    }

    pub fn evaluate(&self) -> bool {
        let _realm = crate::realms::AutoRealm::new((), self.realm as *mut crate::jsapi::JSObject);
        with_scope(|hs| {
            v8::tc_scope!(scope, hs);
            let module = v8::Local::new(scope, &self.module);
            let result = module.evaluate(scope);
            if scope.has_terminated() {
                return false;
            }
            if let Some(error) = scope.exception() {
                set_pending_exception(v8_to_jsval(scope, error));
                return false;
            }
            if module.get_status() == v8::ModuleStatus::Errored {
                set_pending_exception(v8_to_jsval(scope, module.get_exception()));
                return false;
            }
            result.is_some()
        })
    }
}
