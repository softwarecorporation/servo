use std::cell::{OnceCell, RefCell};
use std::ptr;

use crate::jsapi::JSString;
use indexmap::IndexMap;
use rusty_v8 as v8;

// JSString is opaque. One-based indices survive table growth, and boxed slices
// keep addresses handed to Servo stable. Never remove or reorder entries.
type Strings = IndexMap<Box<[u16]>, OnceCell<Box<[u8]>>>;
thread_local! {
    static STRINGS: RefCell<Strings> = RefCell::new(IndexMap::new());
}

fn intern(units: &[u16]) -> *mut JSString {
    STRINGS.with_borrow_mut(|strings| {
        let index = strings
            .get_index_of(units)
            .unwrap_or_else(|| strings.insert_full(units.into(), OnceCell::new()).0);
        ptr::without_provenance_mut(index + 1)
    })
}

pub(super) fn from_str(text: &str) -> *mut JSString {
    // UTF-8 byte length bounds the number of UTF-16 units. Short getter
    // results need no temporary allocation, even on an interner hit.
    if text.len() <= 64 {
        let mut units = [0; 64];
        let mut len = 0;
        for unit in text.encode_utf16() {
            units[len] = unit;
            len += 1;
        }
        return intern(&units[..len]);
    }
    let mut units = Vec::with_capacity(text.len());
    units.extend(text.encode_utf16());
    intern(&units)
}

pub fn byte_string(bytes: &[u8]) -> crate::jsapi::JSVal {
    let units: Vec<_> = bytes.iter().copied().map(u16::from).collect();
    crate::jsapi::JSVal::from_string(intern(&units))
}

pub(crate) fn store_string(scope: &v8::PinScope, value: v8::Local<v8::String>) -> *mut JSString {
    let mut stack = [0; 32];
    let mut heap;
    let units = match stack.get_mut(..value.length()) {
        Some(short) => short,
        None => {
            heap = vec![0; value.length()];
            &mut heap[..]
        },
    };
    value.write_v2(scope, 0, units, v8::WriteFlags::empty());
    intern(units)
}

fn read<T>(handle: *mut JSString, f: impl FnOnce(&[u16]) -> T) -> Option<T> {
    STRINGS.with_borrow(|strings| {
        let (units, _) = strings.get_index(handle.addr().checked_sub(1)?)?;
        Some(f(units))
    })
}

pub(crate) fn string_value<'s>(
    scope: &v8::PinScope<'s, '_>,
    handle: *mut JSString,
) -> Option<v8::Local<'s, v8::Value>> {
    read(handle, |units| {
        v8::String::new_from_two_byte(scope, units, v8::NewStringType::Normal)
    })?
    .map(Into::into)
}

pub fn string_text(handle: *mut JSString) -> Option<String> {
    read(handle, String::from_utf16_lossy)
}

pub fn string_len(handle: *mut JSString) -> usize {
    read(handle, <[u16]>::len).unwrap_or(0)
}

pub fn linear_string_char_at(handle: *mut JSString, index: usize) -> u16 {
    read(handle, |units| units.get(index).copied())
        .flatten()
        .unwrap_or(0)
}

pub fn has_latin1_chars(handle: *mut JSString) -> bool {
    read(handle, |units| units.iter().all(|&unit| unit <= 255)).unwrap_or(false)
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
    chars(read(handle, |units| (units.as_ptr(), units.len())), len)
}

pub fn latin1_chars_and_len(handle: *mut JSString, len: *mut usize) -> *const u8 {
    let data = STRINGS.with_borrow(|strings| {
        let (units, bytes) = strings.get_index(handle.addr().checked_sub(1)?)?;
        if bytes.get().is_none() && units.iter().any(|&unit| unit > 255) {
            return None;
        }
        let bytes = bytes.get_or_init(|| units.iter().map(|&unit| unit as u8).collect());
        Some((bytes.as_ptr(), bytes.len()))
    });
    chars(data, len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v8_glue::{create_dom_global, evaluate_script_value, with_scope};

    #[test]
    fn latin1_views_survive_growth_and_use_one_byte_per_character() {
        let handle = from_str("é\0ÿ");
        let mut len = 0;
        let bytes = latin1_chars_and_len(handle, &mut len);
        for i in 0..1024 {
            from_str(&i.to_string());
        }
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
