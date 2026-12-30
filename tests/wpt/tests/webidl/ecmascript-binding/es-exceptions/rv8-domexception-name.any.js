// META: global=window,dedicatedworker

test(() => {
  const name = '\uD800SyntaxError\uDC00';
  const error = new DOMException('\uDC00', name);
  assert_equals(error.name, name);
  assert_equals(error.code, 0);
  assert_equals(error.name, name);
  assert_equals(error.message, '\uDC00');
}, 'Reading the legacy code preserves lone surrogates in a DOMException');
