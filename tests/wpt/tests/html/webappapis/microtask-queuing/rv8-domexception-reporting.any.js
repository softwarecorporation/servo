// META: global=window,dedicatedworker
"use strict";

setup({ allow_uncaught_exception: true });

// As in workers/interfaces/WorkerGlobalScope/onerror/message-helper.js,
// check the useful details, not the browser's diagnostic format.
for (const [label, overrides, details] of [
  ["inherited fields", {}, ["AbortError", "native detail"]],
  ["own name", { name: "ShadowName" }, ["ShadowName"]],
  ["own message", { message: "shadow detail" }, ["shadow detail"]],
  ["both own fields", { name: "ShadowName", message: "shadow detail" },
    ["ShadowName", "shadow detail"]],
]) {
  promise_test(async t => {
    const error = new DOMException("native detail", "AbortError");
    for (const [key, value] of Object.entries(overrides)) {
      Object.defineProperty(error, key, { value });
    }
    const event = await new Promise(resolve => {
      const listener = e => {
        e.preventDefault();
        resolve(e);
      };
      self.addEventListener("error", listener, { once: true });
      t.add_cleanup(() => self.removeEventListener("error", listener));
      queueMicrotask(() => { throw error; });
    });
    assert_equals(event.error, error, "original thrown object");
    for (const detail of details) {
      assert_true(event.message.includes(detail), `Expected ${detail} in ${event.message}`);
    }
  }, `A DOMException thrown in a microtask reports its ${label}`);
}
