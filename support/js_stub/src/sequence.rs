//! WebIDL sequence conversion: https://webidl.spec.whatwg.org/#es-sequence

use crate::bindings_bridge::{jsval_to_v8, owned_bytes, owned_string, v8_to_jsval};
use crate::conversions::{ConversionResult, FromJSValConvertible};
use crate::rust::conversions::NestedSequence;
use crate::v8_glue::CallbackString;
use crate::{jsapi, v8, v8_glue};

enum Item<T: FromJSValConvertible> {
    Value(jsapi::JSVal),
    Nested(v8::Global<v8::Object>, NestedSequence<T, T::Config>),
    Number(f64, fn(f64) -> T),
    String(CallbackString, fn(CallbackString) -> T),
    Bytes(Option<Vec<u8>>, fn(Vec<u8>) -> T),
}

// Keep only the iterator record alive between steps. Element conversion can
// itself enter V8 (including for nested sequences), so release the scope first.
struct IteratorRecord {
    iterator: v8::Global<v8::Object>,
    next: v8::Global<v8::Object>,
}

fn checked<R>(operation: impl FnOnce(&v8::PinScope) -> Option<R>) -> Result<Option<R>, ()> {
    v8_glue::with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let result = operation(scope);
        if let Some(exception) = scope.exception() {
            v8_glue::set_pending_exception(v8_to_jsval(scope, exception));
            return Err(());
        }
        Ok(result)
    })
}

impl IteratorRecord {
    fn open(scope: &v8::PinScope, object: v8::Local<v8::Object>) -> Option<Option<Self>> {
        let method = object.get(scope, v8::Symbol::get_iterator(scope).into())?;
        // Only a missing method permits a union to try its record member.
        if method.is_null_or_undefined() {
            return Some(None);
        }
        let method = v8::Local::<v8::Object>::try_from(method).ok()?;
        if !method.is_callable() {
            return None;
        }
        let iterator = method.call_as_function(scope, object.into(), &[])?;
        let iterator = v8::Local::<v8::Object>::try_from(iterator).ok()?;
        let next = iterator.get(scope, v8::String::new(scope, "next")?.into())?;
        let next = v8::Local::<v8::Object>::try_from(next).ok()?;
        if !next.is_callable() {
            return None;
        }
        Some(Some(Self {
            iterator: v8::Global::new(scope, iterator),
            next: v8::Global::new(scope, next),
        }))
    }

    fn step<T: FromJSValConvertible>(&self, scope: &v8::PinScope) -> Option<Option<Item<T>>> {
        let iterator = v8::Local::new(scope, &self.iterator);
        let next = v8::Local::new(scope, &self.next);
        let result = next.call_as_function(scope, iterator.into(), &[])?;
        let result = v8::Local::<v8::Object>::try_from(result).ok()?;
        let get = |name: &[u8]| {
            let key = v8::String::new_from_one_byte(scope, name, v8::NewStringType::Internalized)?;
            result.get(scope, key.into())
        };
        if get(b"done")?.boolean_value(scope) {
            return Some(None);
        }
        let value = get(b"value")?;
        // Convert before the compatibility layer interns strings or roots objects.
        if let Some(convert) = T::FROM_SEQUENCE_ITERABLE
            && let Ok(object) = v8::Local::<v8::Object>::try_from(value)
        {
            return Some(Some(Item::Nested(v8::Global::new(scope, object), convert)));
        }
        if let Some(convert) = T::FROM_SEQUENCE_NUMBER {
            return Some(Some(Item::Number(value.number_value(scope)?, convert)));
        }
        if let Some(convert) = T::FROM_SEQUENCE_BYTES {
            let s = value.to_string(scope)?;
            return Some(Some(Item::Bytes(owned_bytes(scope, s), convert)));
        }
        // Coerce objects while checked() can catch exceptions, before v8_to_jsval
        // roots the object and the normal string conversion interns its result.
        if let Some(convert) = T::FROM_SEQUENCE_STRING {
            if let Ok(s) = v8::Local::<v8::String>::try_from(value) {
                return Some(Some(Item::String(owned_string(scope, s), convert)));
            }
            if value.is_object() {
                let s = value.to_string(scope)?;
                return Some(Some(Item::String(owned_string(scope, s), convert)));
            }
        }
        Some(Some(Item::Value(v8_to_jsval(scope, value))))
    }
}

impl<T: FromJSValConvertible> FromJSValConvertible for Vec<T>
where
    T::Config: Clone,
{
    type Config = T::Config;
    const FROM_SEQUENCE_ITERABLE: Option<NestedSequence<Self, Self::Config>> =
        Some(|cx, object, option| {
            let record =
                checked(|scope| IteratorRecord::open(scope, v8::Local::new(scope, object)))?;
            // SAFETY: the enclosing sequence forwards its live conversion context.
            unsafe { IteratorRecord::convert::<T>(cx, record, option) }
        });

    unsafe fn from_jsval(
        cx: *mut jsapi::JSContext,
        val: jsapi::HandleValue,
        option: Self::Config,
    ) -> Result<ConversionResult<Self>, ()> {
        if !val.get().is_object() {
            return Ok(ConversionResult::Failure(c"Expected an object".into()));
        }
        let record = checked(|scope| {
            let object = v8::Local::<v8::Object>::try_from(jsval_to_v8(scope, val.get())?).ok()?;
            IteratorRecord::open(scope, object)
        })?;
        unsafe { IteratorRecord::convert::<T>(cx, record, option) }
    }
}

impl IteratorRecord {
    unsafe fn convert<T: FromJSValConvertible>(
        cx: *mut jsapi::JSContext,
        record: Option<Option<Self>>,
        option: T::Config,
    ) -> Result<ConversionResult<Vec<T>>, ()>
    where
        T::Config: Clone,
    {
        let Some(record) = record else {
            crate::error::throw_type_error(cx, c"Invalid iterator");
            return Err(());
        };
        let Some(record) = record else {
            return Ok(ConversionResult::Failure(
                c"Expected an iterable object".into(),
            ));
        };
        let mut values = Vec::new();
        loop {
            let Some(item) = checked(|scope| record.step::<T>(scope))? else {
                crate::error::throw_type_error(cx, c"Expected an iterator result object");
                return Err(());
            };
            let converted = match item {
                None => return Ok(ConversionResult::Success(values)),
                Some(Item::Number(number, convert)) => {
                    values.push(convert(number));
                    continue;
                },
                Some(Item::String(string, convert)) => {
                    values.push(convert(string));
                    continue;
                },
                Some(Item::Bytes(bytes, convert)) => {
                    let Some(bytes) = bytes else {
                        crate::error::throw_type_error(cx, c"Invalid ByteString");
                        return Err(());
                    };
                    values.push(convert(bytes));
                    continue;
                },
                Some(Item::Nested(object, convert)) => unsafe {
                    convert(cx, object, option.clone())
                },
                Some(Item::Value(value)) => {
                    let handle = unsafe { jsapi::HandleValue::from_marked_location(&value) };
                    unsafe { T::from_jsval(cx, handle, option.clone()) }
                },
            };
            match converted? {
                ConversionResult::Success(value) => values.push(value),
                ConversionResult::Failure(message) => {
                    crate::error::throw_type_error(cx, message);
                    return Err(());
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ptr::null_mut;

    use super::*;
    use crate::conversions::ConversionBehavior;

    fn convert<T: FromJSValConvertible>(
        source: &str,
        option: T::Config,
    ) -> Result<ConversionResult<Vec<T>>, ()>
    where
        T::Config: Clone,
    {
        let value = v8_glue::evaluate_script_value(source).unwrap();
        unsafe {
            let handle = jsapi::HandleValue::from_marked_location(&value);
            Vec::<T>::from_jsval(null_mut(), handle, option)
        }
    }

    #[test]
    fn converts_attribute_filters_and_nested_iterables_in_order() {
        v8_glue::create_dom_global(null_mut(), null_mut(), null_mut());
        let names = convert::<String>("['id', 'class', 'id']", ()).unwrap();
        assert_eq!(names.get_success_value().unwrap(), ["id", "class", "id"]);
        let nullable =
            convert::<Option<String>>("[null, undefined, 'null', 'undefined']", ()).unwrap();
        assert_eq!(
            nullable.get_success_value().unwrap(),
            [None, None, Some("null".into()), Some("undefined".into())]
        );
        let nested =
            convert::<Vec<u8>>("[new Set([300, -1]), []]", ConversionBehavior::Clamp).unwrap();
        assert_eq!(nested.get_success_value().unwrap(), [vec![255, 0], vec![]]);
    }

    #[test]
    fn nested_conversion_releases_the_input_after_the_page_drops_it() {
        v8_glue::create_dom_global(null_mut(), null_mut(), null_mut());
        let rows = v8_glue::evaluate_script_value("globalThis.rows = [[17]]").unwrap();
        let weak = v8_glue::with_scope(|scope| {
            let rows = v8_glue::object_local(scope, rows.to_object()).unwrap();
            let row = v8::Local::<v8::Object>::try_from(rows.get_index(scope, 0).unwrap()).unwrap();
            v8::Weak::new(scope, row)
        });
        let values = convert::<Vec<i32>>("rows", ConversionBehavior::Default).unwrap();
        v8_glue::evaluate_script_value("rows.length = 0").unwrap();
        v8_glue::collect_garbage();
        assert!(weak.is_empty());
        assert_eq!(values.get_success_value().unwrap(), [vec![17]]);
    }

    #[test]
    fn caches_next_and_stops_before_reading_completed_value() {
        v8_glue::create_dom_global(null_mut(), null_mut(), null_mut());
        let input = r#"({ [Symbol.iterator]() {
            return { i: 0, next() {
                this.next = null;
                if (++this.i <= 2) return {value: this.i};
                return {done: 'yes', get value() {throw 42}};
            }};
        }})"#;
        let result = convert::<i32>(input, ConversionBehavior::Default).unwrap();
        assert_eq!(result.get_success_value().unwrap(), [1, 2]);
    }

    #[test]
    fn reads_proxy_results_in_order_and_propagates_traps() {
        v8_glue::create_dom_global(null_mut(), null_mut(), null_mut());
        let input = r#"({ [Symbol.iterator]() {
            const expected = ['done', 'value', 'done'];
            return { next() { return new Proxy({}, {get(target, key) {
                if (key !== expected.shift()) throw 99;
                return key === 'value' ? 17 : !expected.length;
            }}); }};
        }})"#;
        let result = convert::<i32>(input, ConversionBehavior::Default).unwrap();
        assert_eq!(result.get_success_value().unwrap(), [17]);
    }

    #[test]
    fn rejects_invalid_sequences_and_stops_on_element_failure() {
        v8_glue::create_dom_global(null_mut(), null_mut(), null_mut());
        for input in [
            "null",
            "'abc'",
            "({length: 0})",
            "({[Symbol.iterator]: null})",
        ] {
            assert!(
                matches!(
                    convert::<String>(input, ()),
                    Ok(ConversionResult::Failure(_))
                ),
                "{input}"
            );
        }
        assert!(v8_glue::take_pending_exception().is_none());
        for input in [
            "({[Symbol.iterator]: 1})",
            "({[Symbol.iterator]() {return 1}})",
            "({[Symbol.iterator]() {return {next: () => 1}}})",
            "(function*(){ yield []; yield null; throw 42 })()",
        ] {
            assert!(convert::<Vec<String>>(input, ()).is_err(), "{input}");
            assert!(v8_glue::take_pending_exception().unwrap().is_object(), "{input}");
        }
    }

    #[test]
    fn preserves_exceptions_from_iterator_access_calls_and_results() {
        v8_glue::create_dom_global(null_mut(), null_mut(), null_mut());
        for input in [
            "({get [Symbol.iterator]() {throw 42}})",
            "({[Symbol.iterator]() {throw 42}})",
            "(function*(){ yield 1; throw 42 })()",
            "({[Symbol.iterator]() {return {next: () => new Proxy({}, {get(){throw 42}})}}})",
            "({[Symbol.iterator]() {return {next: () => ({get done(){throw 42}})}}})",
            "({[Symbol.iterator]() {return {next: () => ({get value(){throw 42}})}}})",
        ] {
            assert!(convert::<jsapi::JSVal>(input, ()).is_err(), "{input}");
            assert_eq!(v8_glue::take_pending_exception().unwrap().to_int32(), 42);
        }
    }
}
