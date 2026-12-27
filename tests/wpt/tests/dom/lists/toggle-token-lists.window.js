// META: title=Empty toggleAttribute additions reflect into live DOMTokenLists
for (const [tag, name, property] of [
  ['div', 'class', 'classList'], ['a', 'rel', 'relList'], ['div', 'part', 'part'],
  ['link', 'blocking', 'blocking'], ['script', 'blocking', 'blocking'],
  ['style', 'blocking', 'blocking'],
]) {
  for (const method of ['setAttribute', 'toggleAttribute']) {
    test(() => {
      const el = document.createElement(tag);
      const list = el[property];
      if (method === 'setAttribute') el.setAttribute(name, '');
      else assert_true(el.toggleAttribute(name, true));
      assert_equals(el.getAttribute(name), '');
      assert_equals(list.length, 0);
      assert_false(list.contains('render'));
      list.add('render');
      assert_equals(el.getAttribute(name), 'render');
      assert_true(el.toggleAttribute(name, true));
      assert_equals(list.item(0), 'render');
      assert_false(el.toggleAttribute(name));
      assert_equals(list.length, 0);
    }, `${tag}.${property} after ${method}`);
  }
}

test(() => {
  const calls = [];
  customElements.define('x-toggle-class-test', class extends HTMLElement {
    static get observedAttributes() { return ['class']; }
    attributeChangedCallback(name, oldValue, value) {
      calls.push(name, oldValue, value, this.classList.length);
    }
  });
  const el = document.createElement('x-toggle-class-test');
  const observer = new MutationObserver(() => {});
  observer.observe(el, {attributeOldValue: true});
  assert_true(el.toggleAttribute('CLASS'));
  assert_array_equals(calls, ['class', null, '', 0]);
  assert_true(el.toggleAttribute('class', true));
  assert_false(el.toggleAttribute('class', false));
  assert_false(el.toggleAttribute('class', false));
  assert_array_equals(calls, ['class', null, '', 0, 'class', '', null, 0]);
  const records = observer.takeRecords();
  assert_array_equals(records.map(r => r.attributeName), ['class', 'class']);
  assert_array_equals(records.map(r => r.oldValue), [null, '']);
  observer.disconnect();
}, 'Custom element sees parsed class synchronously; only real changes notify');
