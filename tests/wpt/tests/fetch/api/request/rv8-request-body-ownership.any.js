// META: title=Request construction preserves an upload it does not inherit

for (const mode of ['replace', 'empty', 'locked', 'invalid method', 'invalid body']) {
  promise_test(async t => {
    const original = new Request('/xhr/resources/content.py', {method: 'POST', body: 'original'});
    const stream = original.body;
    if (mode === 'invalid method') {
      assert_throws_js(TypeError, () => new Request(original, {method: 'GET'}));
    } else if (mode === 'invalid body') {
      const locked = new ReadableStream();
      const reader = locked.getReader();
      t.add_cleanup(() => reader.releaseLock());
      assert_throws_js(TypeError, () => new Request(original, {body: locked, duplex: 'half'}));
    } else {
      const reader = mode === 'locked' ? stream.getReader() : null;
      const bytes = mode === 'empty' ? new Uint8Array() : new Uint8Array([82, 0, 255, 33]);
      const replacement = new Request(original, {body: bytes});
      assert_not_equals(replacement.body, stream);
      const response = await fetch(replacement);
      assert_true(response.ok);
      assert_array_equals(new Uint8Array(await response.arrayBuffer()), bytes);
      if (reader) reader.releaseLock();
    }
    assert_equals(original.body, stream);
    assert_false(original.bodyUsed);
    const response = await fetch(original);
    assert_true(response.ok);
    assert_equals(await response.text(), 'original');
  }, `Original POST bytes survive a Request constructor call: ${mode}`);
}
