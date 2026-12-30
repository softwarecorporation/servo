// https://dom.spec.whatwg.org/#interface-htmlcollection
test(() => {
  const root = document.createElement('div');
  const items = root.children;
  root.innerHTML = '<i id="z" name="a"></i><i id="a" name="b"></i>' +
    '<svg id="svg-id" name="ignored"></svg><i id="c" name="z"></i>' +
    '<i id="d" name="e"></i><i id="f" name="f"></i><i id="" name=""></i>';
  const first = ['z', 'a', 'b', 'svg-id', 'c', 'd', 'e', 'f'];
  function check(expected) {
    const indices = Array.from({length: root.childElementCount}, (_, i) => String(i));
    assert_array_equals(Reflect.ownKeys(items), indices.concat(expected));
    assert_array_equals(Object.keys(items), indices);
  }
  check(first);
  root.insertAdjacentHTML('beforeend', '<i id="b" name="ninth"></i>' +
    '<i id="tenth" name="a"></i><i id="ninth" name="tenth"></i>');
  check([...first, 'ninth', 'tenth']);
  root.firstElementChild.remove();
  check(['a', 'b', 'svg-id', 'c', 'z', 'd', 'e', 'f', 'ninth', 'tenth']);
}, 'HTMLCollection keeps the first ID or HTML name in tree order across duplicates and mutations');
