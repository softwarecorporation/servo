// META: title=AbortSignal removes only the original event listener registration

test(() => {
  const target = new EventTarget();
  const controller = new AbortController();
  let calls = 0;
  const listener = () => ++calls;
  target.addEventListener('x', listener);
  target.addEventListener('x', listener, {signal: controller.signal});
  controller.abort();
  target.dispatchEvent(new Event('x'));
  assert_equals(calls, 1);
}, 'Aborting a duplicate does not remove an existing listener');

for (const once of [false, true]) {
  test(() => {
    const target = new EventTarget();
    const original = new AbortController();
    const replacement = new AbortController();
    let calls = 0;
    function listener() {
      if (++calls !== 1) return;
      if (!once) target.removeEventListener('x', listener);
      target.addEventListener('x', listener, {signal: replacement.signal});
      original.abort();
    }
    target.addEventListener('x', listener, {once, signal: original.signal});
    target.dispatchEvent(new Event('x'));
    assert_equals(calls, 1, 'A new listener waits for the next dispatch');
    target.dispatchEvent(new Event('x'));
    assert_equals(calls, 2, 'The old signal cannot remove the replacement');
    replacement.abort();
    target.dispatchEvent(new Event('x'));
    assert_equals(calls, 2, 'The replacement still has its own signal');
  }, `Re-register a callback during dispatch after ${once ? 'once' : 'explicit removal'}`);
}
