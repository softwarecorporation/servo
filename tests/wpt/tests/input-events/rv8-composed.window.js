// META: title=InputEvent inherits the composed flag from EventInit
for (const type of ['beforeinput', 'input']) {
  for (const mode of ['open', 'closed']) {
    test(t => {
      const host = document.body.appendChild(document.createElement('div'));
      t.add_cleanup(() => host.remove());
      const root = host.attachShadow({mode});
      const text = root.appendChild(document.createTextNode('abc'));
      const targets = [];
      host.addEventListener(type, e => targets.push(e.target));

      text.dispatchEvent(new InputEvent(type, {bubbles: true}));
      assert_array_equals(targets, [], 'not composed by default');
      const event = new InputEvent(type, {composed: true});
      text.dispatchEvent(event);
      assert_false(event.bubbles);
      assert_true(event.composed);
      assert_array_equals(targets, [host], 'retargeted at the shadow host');
    }, `${type} crosses a ${mode} shadow boundary only when composed`);
  }
}
