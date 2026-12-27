test(() => {
  const root = document.createElement('div');
  root.innerHTML = '<section><em>text</em></section><aside></aside>';
  const iterator = document.createNodeIterator(root, NodeFilter.SHOW_TEXT);
  const text = iterator.nextNode();
  assert_equals(iterator.previousNode(), text);
  root.firstChild.firstChild.remove();
  assert_equals(iterator.referenceNode, root.lastChild);
  assert_true(iterator.pointerBeforeReferenceNode);
  assert_equals(iterator.nextNode(), null);
}, 'A before pointer skips removed descendants and can point at a filtered sibling of an ancestor');

test(() => {
  const root = document.createElement('div');
  root.innerHTML = '<b>before</b><i>last</i>';
  const iterator = document.createNodeIterator(root, NodeFilter.SHOW_TEXT);
  const first = iterator.nextNode();
  const last = iterator.nextNode();
  assert_equals(iterator.previousNode(), last);
  document.implementation.createHTMLDocument().adoptNode(root);
  root.lastChild.remove();
  assert_equals(iterator.referenceNode, first);
  assert_false(iterator.pointerBeforeReferenceNode);
  assert_equals(iterator.previousNode(), first);
}, 'An adopted iterator root falls back to the deepest preceding node at the end of its tree');

test(() => {
  const parent = document.createElement('div');
  parent.innerHTML = '<b>inside</b><i>outside</i>';
  const root = parent.firstChild;
  const iterator = document.createNodeIterator(root);
  iterator.nextNode();
  iterator.nextNode();
  iterator.previousNode();
  root.remove();
  assert_equals(iterator.referenceNode, root.firstChild);
  assert_true(iterator.pointerBeforeReferenceNode);
  assert_equals(iterator.nextNode(), root.firstChild);
  assert_equals(iterator.nextNode(), null);
}, 'Removing the iterator root itself does not adjust its position');

for (const verdict of [NodeFilter.FILTER_ACCEPT, NodeFilter.FILTER_SKIP]) {
  test(() => {
    const root = document.createElement('div');
    root.innerHTML = '<b></b><i></i>';
    const removed = root.firstChild;
    const iterator = document.createNodeIterator(root, NodeFilter.SHOW_ELEMENT, node => {
      if (node !== removed) return NodeFilter.FILTER_ACCEPT;
      assert_equals(iterator.referenceNode, root);
      assert_throws_dom('InvalidStateError', () => iterator.nextNode());
      removed.remove();
      return verdict;
    });
    assert_equals(iterator.nextNode(), root);
    if (verdict === NodeFilter.FILTER_ACCEPT) {
      assert_equals(iterator.nextNode(), removed);
      assert_equals(iterator.referenceNode, root);
    }
    assert_equals(iterator.nextNode(), root.lastChild);
    assert_equals(iterator.nextNode(), null);
  }, `A filter can remove its candidate and return ${verdict} without losing the next sibling`);
}

test(() => {
  const root = document.createElement('div');
  root.innerHTML = '<i>first</i><b>last</b>';
  const last = root.lastChild.firstChild;
  let reverse = false;
  const iterator = document.createNodeIterator(root, NodeFilter.SHOW_TEXT, node => {
    if (reverse && node === last) root.lastChild.remove();
    return NodeFilter.FILTER_ACCEPT;
  });
  const first = iterator.nextNode();
  assert_equals(iterator.nextNode(), last);
  reverse = true;
  assert_equals(iterator.previousNode(), last);
  assert_equals(iterator.referenceNode, first);
  assert_false(iterator.pointerBeforeReferenceNode);
  assert_equals(iterator.previousNode(), first);
}, 'Removing the final subtree while walking backwards adjusts both positions');

test(() => {
  const root = document.createDocumentFragment();
  const other = document.implementation.createHTMLDocument();
  const child = document.createElement('b');
  const iterator = document.createNodeIterator(root, NodeFilter.SHOW_ELEMENT);
  for (const owner of [other, document, other]) {
    root.appendChild(child);
    assert_equals(iterator.nextNode(), child);
    owner.adoptNode(root);
    child.remove();
    assert_equals(iterator.referenceNode, root);
    assert_false(iterator.pointerBeforeReferenceNode);
    assert_equals(iterator.nextNode(), null);
  }
}, 'An iterator tracks removals again after returning to its root and changing documents');
