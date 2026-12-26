// META: title=Changing checkedness does not invalidate XPath iterators
for (const type of ['checkbox', 'radio']) {
  test(t => {
    const form = document.body.appendChild(document.createElement('form'));
    t.add_cleanup(() => form.remove());
    form.innerHTML = `<input type=${type} name=group checked><input type=${type} name=group>`;
    const [first, second] = form.elements;
    const iterator = document.evaluate('input', form, null, XPathResult.ORDERED_NODE_ITERATOR_TYPE);
    assert_equals(iterator.iterateNext(), first);
    second.checked = true;
    assert_true(second.matches(':checked'));
    assert_equals(first.checked, type === 'checkbox');
    assert_false(iterator.invalidIteratorState);
    assert_equals(iterator.iterateNext(), second);
    first.remove();
    assert_true(iterator.invalidIteratorState);
    assert_throws_dom('InvalidStateError', () => iterator.iterateNext());
  }, `Setting ${type}.checked preserves an iterator until the tree changes`);
}
