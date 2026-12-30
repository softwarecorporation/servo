test(t => {
  const fieldset = document.createElement('fieldset');
  const child = document.createElement('x-fieldset-control');
  fieldset.append(child);
  document.body.append(fieldset);
  t.add_cleanup(() => fieldset.remove());
  const elements = fieldset.elements;
  assert_equals(elements.length, 0);

  customElements.define('x-fieldset-control', class extends HTMLElement {
    static get formAssociated() { return true; }
  });
  assert_array_equals(elements, [child]);
}, 'A held fieldset.elements sees a form-associated upgrade without a form owner');
