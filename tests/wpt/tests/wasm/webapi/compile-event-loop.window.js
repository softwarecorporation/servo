promise_test(async t => {
  const bytes = new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]);
  const order = [];
  await new Promise(resolve => t.step_timeout(resolve, 0));

  const compiled = WebAssembly.compile(bytes).then(module => {
    assert_true(module instanceof WebAssembly.Module);
    order.push("fulfilled");
  });
  queueMicrotask(() => order.push("microtask"));
  await compiled;
  assert_array_equals(order, ["microtask", "fulfilled"]);

  bytes[0] = 1;
  await promise_rejects_js(t, WebAssembly.CompileError, WebAssembly.compile(bytes));
  queueMicrotask(() => order.push("rejection microtask"));
  await new Promise(resolve => t.step_timeout(resolve, 0));
  assert_array_equals(order, ["microtask", "fulfilled", "rejection microtask"]);
}, "WebAssembly.compile settles across event loop turns and runs promise jobs before the next timer");
