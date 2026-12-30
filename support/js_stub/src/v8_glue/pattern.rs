/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{OnceCell, RefCell};

use rusty_v8 as v8;

/// HTML pattern checks must neither call page code nor change RegExp.$1 and friends.
/// Create one private context per script agent only when a pattern needs testing.
pub fn pattern_mismatch<'a>(pattern: &str, values: impl Iterator<Item = &'a str>) -> bool {
    thread_local! {
        static CONTEXT: OnceCell<v8::Global<v8::Context>> = const { OnceCell::new() };
        static LAST: RefCell<Option<(String, v8::Global<v8::RegExp>)>> = const { RefCell::new(None) };
    }
    super::with_scope(|hs| {
        let context = CONTEXT.with(|slot| {
            let context = slot.get_or_init(|| {
                let local = v8::Context::new(hs, Default::default());
                v8::Global::new(hs, local)
            });
            v8::Local::new(hs, context)
        });
        let scope = &mut v8::ContextScope::new(hs, context);
        v8::tc_scope!(scope, scope);
        // Keystrokes usually reuse the same constraint. No global or sticky flag
        // means the match never depends on the previous subject's lastIndex.
        let cached = LAST.with_borrow(|entry| {
            let (source, regex) = entry.as_ref()?;
            (source == pattern).then(|| v8::Local::new(scope, regex))
        });
        let regex = if let Some(regex) = cached {
            regex
        } else {
            let flags = v8::RegExpCreationFlags::UNICODE_SETS;
            // A malformed pattern such as `a)(b` can become valid inside the anchors.
            let source = v8::String::new(scope, pattern)?;
            v8::RegExp::new(scope, source, flags)?;
            let anchored = v8::String::new(scope, &format!("^(?:{pattern})$"))?;
            let regex = v8::RegExp::new(scope, anchored, flags)?;
            if pattern.len() <= 1024 {
                LAST.set(Some((pattern.to_owned(), v8::Global::new(scope, regex))));
            }
            regex
        };
        let scope: &mut v8::PinScope = scope;
        for value in values {
            v8::scope!(item, scope);
            let subject = v8::String::new(item, value)?;
            if regex.exec(item, subject)?.is_null() {
                return Some(true);
            }
        }
        Some(false)
    })
    .unwrap_or(false)
}
