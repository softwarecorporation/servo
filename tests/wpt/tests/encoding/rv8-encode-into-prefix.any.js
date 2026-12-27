// META: global=window,worker

test(() => {
  const encoder = new TextEncoder();
  const bytes = new Uint8Array(10);
  const suffix = 'x'.repeat(65536);
  for (const [prefix, capacity, read, output] of [
    ['a', 0, 0, []],
    ['a🚀', 2, 1, [97]],
    ['a🚀', 4, 1, [97]],
    ['a🚀', 5, 3, [97, 240, 159, 154, 128]],
    ['a\ud800', 4, 2, [97, 239, 191, 189]],
    ['é\0€', 5, 2, [195, 169, 0]],
  ]) {
    bytes.fill(165);
    const view = bytes.subarray(3, 3 + capacity);
    const result = encoder.encodeInto(prefix + suffix, view);
    assert_equals(result.read, read);
    assert_equals(result.written, output.length);
    const expected = new Uint8Array(10).fill(165);
    expected.set(output, 3);
    assert_array_equals(bytes, expected);
  }
}, 'A small offset destination consumes only complete scalars of a long string');

test(() => {
  const encoder = new TextEncoder();
  const bytes = new Uint8Array(2);
  let calls = 0;
  const text = {toString() {
    ++calls;
    bytes.fill(99);
    return 'A🚀';
  }};
  const result = encoder.encodeInto(text, bytes);
  assert_equals(result.read, 1);
  assert_equals(result.written, 1);
  assert_array_equals(bytes, [65, 99]);
  assert_throws_js(TypeError, () => encoder.encodeInto(text, new Uint8ClampedArray(2)));
  assert_equals(calls, 2);
  assert_array_equals(bytes, [99, 99]);
}, 'Source coercion runs once and precedes destination validation and writes');
