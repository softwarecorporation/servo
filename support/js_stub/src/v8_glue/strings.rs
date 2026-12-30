use std::cell::{OnceCell, RefCell};
use std::ptr;

use crate::jsapi::JSString;
use indexmap::{IndexMap, IndexSet};
use rusty_v8 as v8;

// Opaque handles alternate Latin-1 (odd) and UTF-16 (even), starting at 1.
// Never reorder either table. Both character views must survive table growth.
#[derive(Default)]
struct Strings {
    latin: IndexMap<Box<[u8]>, OnceCell<Box<[u16]>>>,
    wide: IndexSet<Box<[u16]>>,
}

enum View<'a> {
    Latin(&'a [u8], &'a OnceCell<Box<[u16]>>),
    Wide(&'a [u16]),
}

thread_local! {
    static STRINGS: RefCell<Strings> = RefCell::new(Strings::default());
}

fn latin(bytes: &[u8]) -> *mut JSString {
    STRINGS.with_borrow_mut(|strings| {
        let table = &mut strings.latin;
        let index = table
            .get_index_of(bytes)
            .unwrap_or_else(|| table.insert_full(bytes.into(), OnceCell::new()).0);
        ptr::without_provenance_mut(index * 2 + 1)
    })
}

fn wide(units: &[u16]) -> *mut JSString {
    STRINGS.with_borrow_mut(|strings| {
        let table = &mut strings.wide;
        let index = table
            .get_index_of(units)
            .unwrap_or_else(|| table.insert_full(units.into()).0);
        ptr::without_provenance_mut(index * 2 + 2)
    })
}

fn with_buffer<T: Default + Copy>(
    len: usize,
    fill: impl FnOnce(&mut [T]) -> *mut JSString,
) -> *mut JSString {
    if len <= 64 {
        fill(&mut [T::default(); 64][..len])
    } else {
        fill(&mut vec![T::default(); len])
    }
}

pub(super) fn from_str(text: &str) -> *mut JSString {
    if text.is_ascii() {
        return latin(text.as_bytes());
    }
    // UTF-8 byte length bounds both encoded lengths. Short getters need no heap scratch.
    if text.chars().all(|c| c <= '\u{ff}') {
        return with_buffer(text.len(), |bytes| {
            let mut len = 0;
            for c in text.chars() {
                bytes[len] = c as u8;
                len += 1;
            }
            latin(&bytes[..len])
        });
    }
    with_buffer(text.len(), |units| {
        let mut len = 0;
        for unit in text.encode_utf16() {
            units[len] = unit;
            len += 1;
        }
        wide(&units[..len])
    })
}

pub fn byte_string(bytes: &[u8]) -> crate::jsapi::JSVal {
    crate::jsapi::JSVal::from_string(latin(bytes))
}

pub fn intern_utf16(units: &[u16]) -> ptr::NonNull<JSString> {
    ptr::NonNull::new(wide(units)).expect("wide handles start at two")
}

pub(crate) fn store_string(scope: &v8::PinScope, value: v8::Local<v8::String>) -> *mut JSString {
    let len = value.length();
    if value.contains_only_onebyte() {
        with_buffer(len, |bytes| {
            value.write_one_byte_v2(scope, 0, bytes, v8::WriteFlags::empty());
            latin(bytes)
        })
    } else {
        with_buffer(len, |units| {
            value.write_v2(scope, 0, units, v8::WriteFlags::empty());
            wide(units)
        })
    }
}

fn read<T>(handle: *mut JSString, f: impl FnOnce(View) -> T) -> Option<T> {
    STRINGS.with_borrow(|strings| {
        let key = handle.addr().checked_sub(1)?;
        Some(f(if key & 1 == 0 {
            let (bytes, units) = strings.latin.get_index(key / 2)?;
            View::Latin(bytes, units)
        } else {
            View::Wide(strings.wide.get_index(key / 2)?)
        }))
    })
}

pub(crate) fn string_value<'s>(
    scope: &v8::PinScope<'s, '_>,
    handle: *mut JSString,
) -> Option<v8::Local<'s, v8::Value>> {
    read(handle, |view| match view {
        View::Latin(bytes, _) => {
            v8::String::new_from_one_byte(scope, bytes, v8::NewStringType::Normal)
        }
        View::Wide(units) => v8::String::new_from_two_byte(scope, units, v8::NewStringType::Normal),
    })?
    .map(Into::into)
}

pub fn string_text(handle: *mut JSString) -> Option<String> {
    read(handle, |view| match view {
        View::Latin(bytes, _) => bytes.iter().copied().map(char::from).collect(),
        View::Wide(units) => String::from_utf16_lossy(units),
    })
}

pub fn string_len(handle: *mut JSString) -> usize {
    read(handle, |view| match view {
        View::Latin(bytes, _) => bytes.len(),
        View::Wide(units) => units.len(),
    })
    .unwrap_or(0)
}

pub fn linear_string_char_at(handle: *mut JSString, index: usize) -> u16 {
    read(handle, |view| match view {
        View::Latin(bytes, _) => bytes.get(index).copied().map(u16::from),
        View::Wide(units) => units.get(index).copied(),
    })
    .flatten()
    .unwrap_or(0)
}

pub fn has_latin1_chars(handle: *mut JSString) -> bool {
    read(handle, |view| matches!(view, View::Latin(..))).unwrap_or(false)
}

fn chars<T>(data: Option<(*const T, usize)>, len: *mut usize) -> *const T {
    let (buffer, size) = data.unwrap_or((ptr::null(), 0));
    if !len.is_null() {
        // SAFETY: JSAPI supplies an optional writable length slot.
        unsafe { *len = size };
    }
    buffer
}

pub fn two_byte_chars_and_len(handle: *mut JSString, len: *mut usize) -> *const u16 {
    chars(
        read(handle, |view| {
            let units = match view {
                View::Latin(bytes, wide) => wide
                    .get_or_init(|| bytes.iter().copied().map(u16::from).collect())
                    .as_ref(),
                View::Wide(units) => units,
            };
            (units.as_ptr(), units.len())
        }),
        len,
    )
}

pub fn latin1_chars_and_len(handle: *mut JSString, len: *mut usize) -> *const u8 {
    let data = read(handle, |view| match view {
        View::Latin(bytes, _) => Some((bytes.as_ptr(), bytes.len())),
        View::Wide(_) => None,
    })
    .flatten();
    chars(data, len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v8_glue::{create_dom_global, evaluate_script_value, with_scope};

    #[test]
    fn embedder_replies_skip_both_string_tables() {
        use crate::v8_glue::{BoundScript, ScriptReply, evaluate_in_host_world_for_embedder};

        let page = create_dom_global(ptr::null_mut(), ptr::null(), ptr::null_mut());
        evaluate_script_value("globalThis.window = globalThis").unwrap();
        crate::rooted!(&in(()) let mut slot = crate::jsapi::JSVal::undefined());
        let counts = || STRINGS.with_borrow(|s| (s.latin.len(), s.wide.len()));
        let before = counts();
        for (source, unit) in [
            (r"'é\0ÿ'.repeat(4096)", "é\0ÿ"),
            (r"'雪😀\ud800'.repeat(4096)", "雪😀�"),
        ] {
            let script = BoundScript::compile(source, "", 1, false).unwrap();
            for host in [false, true] {
                let reply = if host {
                    evaluate_in_host_world_for_embedder(page, source, slot.handle_mut())
                } else {
                    script.run_for_embedder(slot.handle_mut())
                };
                let Some(ScriptReply::String(text)) = reply else {
                    panic!("expected an owned string");
                };
                assert_eq!(text, unit.repeat(4096));
            }
        }
        assert_eq!(counts(), before);
    }

    #[test]
    fn returned_sequence_members_use_only_temporary_roots() {
        use crate::conversions::ToJSValConvertible;
        use crate::jsapi::{JSVal, MutableHandle};
        use crate::v8_glue::{collect_garbage, object_local, with_return_slot};

        create_dom_global(ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
        let counts = || STRINGS.with_borrow(|s| (s.latin.len(), s.wide.len()));
        let before = counts();
        let mut slot = JSVal::undefined();
        let (retained, weak) = with_return_slot(&raw mut slot, || {
            let rows = vec![vec!["first", "λ\0😀"], vec![], vec!["last-😀"], vec!["first"]];
            // SAFETY: These conversions need only the live, exclusive output slot.
            unsafe { rows.to_jsval(ptr::null_mut(), MutableHandle::from_raw(&raw mut slot)) };
            with_scope(|scope| {
                let array = object_local(scope, slot.to_object()).unwrap();
                let first = array.get_index(scope, 0).unwrap().to_object(scope).unwrap();
                (v8::Global::new(scope, array), v8::Weak::new(scope, first))
            })
        });
        assert_eq!(counts(), before);
        collect_garbage();
        with_scope(|scope| {
            let array = v8::Local::new(scope, &retained);
            let json = v8::json::stringify(scope, array.into()).unwrap();
            assert_eq!(
                json.to_rust_string_lossy(scope),
                r#"[["first","λ\u0000😀"],[],["last-😀"],["first"]]"#,
            );
        });
        drop(retained);
        collect_garbage();
        assert!(weak.is_empty());
    }

    #[test]
    fn stored_sequence_survives_callback_and_preserves_outer_string() {
        use crate::conversions::ToJSValConvertible;
        use crate::jsapi::{JSVal, MutableHandle};
        use crate::v8_glue::{CallbackString, object_local, take_return_string, with_return_slot};

        create_dom_global(ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
        let mut outer = JSVal::undefined();
        let mut stored = JSVal::undefined();
        with_return_slot(&raw mut outer, || {
            // SAFETY: Each conversion has its own live, exclusive output slot.
            unsafe {
                "outer".to_jsval(ptr::null_mut(), MutableHandle::from_raw(&raw mut outer));
                vec!["stored-😀"]
                    .to_jsval(ptr::null_mut(), MutableHandle::from_raw(&raw mut stored));
            }
            assert!(matches!(take_return_string(), Some(CallbackString::Utf8(s)) if s == "outer"));
        });
        with_scope(|scope| {
            let array = object_local(scope, stored.to_object()).unwrap();
            assert_eq!(array.get_index(scope, 0).unwrap().to_rust_string_lossy(scope), "stored-😀");
        });
    }

    #[test]
    fn setter_strings_belong_to_one_argument_in_one_callback() {
        use crate::jsapi::{HandleValue, JSVal};
        use crate::v8_glue::{
            CallbackString, StringArgument, set_setter_string, take_byte_string, take_setter_string,
            with_return_slot,
        };

        let mut outer = [JSVal::undefined(); 4];
        let mut inner = [JSVal::undefined(); 3];
        let take = |value: &JSVal| {
            // SAFETY: The argument remains live until the lookup returns.
            take_setter_string(unsafe { HandleValue::from_raw(&raw const *value) }).unwrap()
        };
        with_return_slot(outer.as_mut_ptr(), || {
            set_setter_string(1, StringArgument::Dom(CallbackString::Utf8("é\0".into())));
            assert!(take(&outer[2]).is_none());
            with_return_slot(inner.as_mut_ptr(), || {
                assert!(take(&inner[2]).is_none());
                set_setter_string(0, StringArgument::Dom(CallbackString::Utf16(vec![0xd800])));
                assert!(take(&outer[3]).is_none());
                assert!(matches!(take(&inner[2]), Some(CallbackString::Utf16(s)) if s == [0xd800]));
                // SAFETY: The inner argument stays live throughout this callback.
                let handle = unsafe { HandleValue::from_raw(&raw const inner[2]) };
                set_setter_string(0, StringArgument::Bytes(Some(vec![0, 255])));
                assert_eq!(take_byte_string(handle), Some(Some(vec![0, 255])));
                assert_eq!(take_byte_string(handle), None);
                set_setter_string(0, StringArgument::Bytes(None));
                assert_eq!(take_byte_string(handle), Some(None));
            });
            assert!(matches!(take(&outer[3]), Some(CallbackString::Utf8(s)) if s == "é\0"));
            assert!(take(&outer[3]).is_none());
        });
    }

    #[test]
    fn only_callback_results_skip_the_permanent_string_tables() {
        use crate::jsapi::{JSVal, MutableHandleValue};
        use crate::v8_glue::{
            CallbackString, set_string, set_utf16_string, take_return_string, with_return_slot,
        };

        create_dom_global(ptr::null_mut(), ptr::null(), ptr::null_mut());
        let mut outer = JSVal::undefined();
        let mut inner = JSVal::undefined();
        let mut retained = JSVal::undefined();
        let sizes = || STRINGS.with_borrow(|s| (s.latin.len(), s.wide.len()));
        let write = |slot: &mut JSVal, text: &str| {
            // SAFETY: The handle is only used while the slot is borrowed.
            set_string(unsafe { MutableHandleValue::from_raw(&raw mut *slot) }, text);
        };
        with_return_slot(&mut outer, || {
            write(&mut retained, "saved");
            let before = sizes();
            with_return_slot(&mut inner, || {
                write(&mut inner, "abandoned");
            });
            assert!(take_return_string().is_none());
            let text = String::from("é\0界");
            let buffer = text.as_ptr();
            // SAFETY: The slot lives through this call.
            set_string(unsafe { MutableHandleValue::from_raw(&raw mut outer) }, text);
            with_return_slot(&mut inner, || {
                let mut nested = JSVal::undefined();
                with_return_slot(&mut nested, || write(&mut nested, "discarded"));
                assert!(take_return_string().is_none());
            });
            with_return_slot(&mut inner, || {
                assert!(take_return_string().is_none());
                // SAFETY: The slot lives through this call.
                let slot = unsafe { MutableHandleValue::from_raw(&raw mut inner) };
                set_utf16_string(slot, &[0xd800]);
                assert!(
                    matches!(take_return_string(), Some(CallbackString::Utf16(s)) if s == [0xd800])
                );
                write(&mut inner, "abandoned");
            });
            assert!(matches!(take_return_string(), Some(CallbackString::Utf8(s))
                if s == "é\0界" && s.as_ptr() == buffer));
            assert_eq!(sizes(), before);
        });
        assert_eq!(string_text(retained.to_string()).as_deref(), Some("saved"));
        assert!(take_return_string().is_none());
    }

    #[test]
    fn latin1_views_survive_growth_and_use_one_byte_per_character() {
        let handle = from_str("é\0ÿ");
        let mut len = 0;
        let bytes = latin1_chars_and_len(handle, &mut len);
        assert_eq!(byte_string(&[233, 0, 255]).to_string(), handle);
        create_dom_global(ptr::null_mut(), ptr::null(), ptr::null_mut());
        assert_eq!(
            evaluate_script_value(r"'é\0ÿ'").unwrap().to_string(),
            handle
        );
        assert_eq!(string_text(handle).as_deref(), Some("é\0ÿ"));
        with_scope(|scope| {
            let value = string_value(scope, handle)
                .unwrap()
                .to_string(scope)
                .unwrap();
            assert_eq!(value.to_rust_string_lossy(scope), "é\0ÿ");
        });
        assert_eq!(linear_string_char_at(handle, 2), 255);
        assert_eq!(
            read(
                handle,
                |v| matches!(v, View::Latin(_, cell) if cell.get().is_none())
            ),
            Some(true)
        );
        let units = two_byte_chars_and_len(handle, &mut len);
        for i in 0..1024 {
            from_str(&i.to_string());
            from_str(&format!("雪{i}"));
        }
        assert_eq!(units, two_byte_chars_and_len(handle, ptr::null_mut()));
        // SAFETY: the interned buffer remains live across table growth.
        assert_eq!(
            unsafe { std::slice::from_raw_parts(units, len) },
            &[233, 0, 255]
        );
        assert_eq!(len, 3);
        assert_eq!(
            bytes,
            latin1_chars_and_len(from_str("é\0ÿ"), ptr::null_mut())
        );
        // SAFETY: the table owns the immutable slice for this thread's lifetime.
        assert_eq!(
            unsafe { std::slice::from_raw_parts(bytes, len) },
            &[233, 0, 255]
        );
    }

    #[test]
    fn v8_round_trip_keeps_unpaired_surrogates_distinct() {
        create_dom_global(ptr::null_mut(), ptr::null(), ptr::null_mut());
        let value = evaluate_script_value(r"'\ud800a\udfff'").unwrap();
        let handle = value.to_string();
        assert_ne!(handle, from_str("�a�"));
        assert_eq!(string_len(handle), 3);
        assert!(!has_latin1_chars(handle));
        with_scope(|scope| {
            let string = string_value(scope, handle)
                .unwrap()
                .to_string(scope)
                .unwrap();
            let mut units = [0; 3];
            string.write_v2(scope, 0, &mut units, v8::WriteFlags::empty());
            assert_eq!(units, [0xd800, 97, 0xdfff]);
        });
    }
}
