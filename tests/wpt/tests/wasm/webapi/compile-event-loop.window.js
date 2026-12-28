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

for (const kind of ["Worker", "SharedWorker"]) {
  promise_test(async t => {
    const source = `
      async function run(port) {
        const bytes = new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]);
        const events = [];
        const pending = WebAssembly.compile(bytes);
        queueMicrotask(() => events.push("microtask"));
        if (await pending instanceof WebAssembly.Module) events.push("compiled");
        bytes[0] = 1;
        try {
          await WebAssembly.compile(bytes);
        } catch (error) {
          if (error instanceof WebAssembly.CompileError) events.push("rejected");
        }
        setTimeout(() => port.postMessage(events), 0);
      }
      ${kind === "Worker" ? "run(self)" : "onconnect = e => run(e.ports[0])"};`;
    const url = URL.createObjectURL(new Blob([source], {type: "text/javascript"}));
    t.add_cleanup(() => URL.revokeObjectURL(url));
    const worker = new self[kind](url);
    const port = kind === "Worker" ? worker : worker.port;
    t.add_cleanup(() => kind === "Worker" ? worker.terminate() : port.close());
    const events = await new Promise((resolve, reject) => {
      worker.onerror = e => reject(new Error(e.message || "Worker failed"));
      port.onmessage = e => resolve(e.data);
    });
    assert_array_equals(events, ["microtask", "compiled", "rejected"]);
  }, `${kind}: valid and invalid asynchronous compilations settle on the worker event loop`);
}
