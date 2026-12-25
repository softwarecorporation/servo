for (const [markup, property, attribute] of [
  ['<output for="a a b"></output>', 'htmlFor', 'for'],
  ['<link sizes="a a b">', 'sizes', 'sizes'],
  ['<svg><a rel="a a b"></a></svg>', 'relList', 'rel'],
]) {
  test(() => {
    const container = document.createElement('div');
    container.innerHTML = markup;
    const element = container.querySelector(`[${attribute}]`);
    const list = element[property];
    assert_array_equals(Array.from(list), ['a', 'b']);
    element[property] = 'c\td c';
    assert_equals(element[property], list);
    assert_equals(element.getAttribute(attribute), 'c\td c');
    assert_array_equals(Array.from(list), ['c', 'd']);
    list.add('e');
    assert_equals(element.getAttribute(attribute), 'c d e');
    element.setAttribute(attribute, 'f g');
    assert_equals(list.item(1), 'g');
    assert_false(list.contains('e'));
    element.removeAttribute(attribute);
    assert_equals(list.length, 0);
    assert_equals(element[property], list);
    if (property !== 'relList') assert_throws_js(TypeError, () => list.supports('a'));
  }, `${property} retains its live token list through parsing, assignment and mutation`);
}
