for (const state of ["closed", "transferred"]) {
  test(t => {
    const {port1, port2} = new MessageChannel();
    t.add_cleanup(() => port2.close());
    const calls = [];
    const original = () => calls.push("original");
    const replacement = () => calls.push("replacement");
    port1.onmessage = original;
    if (state === "closed") {
      port1.close();
    } else {
      const moved = structuredClone(port1, {transfer: [port1]});
      t.add_cleanup(() => moved.close());
    }
    assert_equals(port1.onmessage, original);
    port1.onmessage = replacement;
    assert_equals(port1.onmessage, replacement);
    port1.dispatchEvent(new MessageEvent("message"));
    port1.onmessage = null;
    port1.dispatchEvent(new MessageEvent("message"));
    assert_array_equals(calls, ["replacement"]);
    assert_equals(port1.onmessage, null);
  }, `A ${state} MessagePort still supports replacing and clearing onmessage for synthetic events`);
}

async_test(t => {
  const {port1, port2} = new MessageChannel();
  const moved = structuredClone(port1, {transfer: [port1]});
  t.add_cleanup(() => { moved.close(); port2.close(); });
  let started = false;
  moved.addEventListener("message", t.step_func_done(e => {
    assert_true(started, "The transferred queue must wait for start()");
    assert_equals(e.data, "queued");
  }));
  port2.postMessage("queued");
  port1.onmessage = t.unreached_func("The detached port must not receive queued messages");
  t.step_timeout(() => {
    started = true;
    moved.start();
  }, 100);
}, "Setting onmessage on the detached original does not start the transferred port");

async_test(t => {
  const {port1, port2} = new MessageChannel();
  t.add_cleanup(() => { port1.close(); port2.close(); });
  port2.addEventListener("message", t.step_func_done(e => assert_equals(e.data, "ping")));
  port1.postMessage("ping");
  port2.onmessage = null;
}, "The first assignment to onmessage enables the queue even when the value is null");
