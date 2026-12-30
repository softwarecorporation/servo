test(() => {
  const parent = document.createElement('div');
  const root = parent.appendChild(document.createElement('section'));
  parent.appendChild(document.createElement('aside'));
  const walker = document.createTreeWalker(root);
  assert_equals(walker.nextNode(), null);
  assert_equals(walker.currentNode, root);
}, 'nextNode() stops at an empty root even when the root has a following sibling');

test(() => {
  const parent = document.createElement('div');
  const root = parent.appendChild(document.createElement('section'));
  parent.appendChild(document.createElement('aside'));
  const child = root.appendChild(document.createElement('span'));
  const seen = [];
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_ALL, node => {
    seen.push(node);
    return NodeFilter.FILTER_ACCEPT;
  });
  assert_equals(walker.nextNode(), child);
  assert_equals(walker.nextNode(), null);
  walker.currentNode = root;
  child.remove();
  const next = walker.nextNode();
  assert_array_equals(seen, [child]);
  assert_equals(next, null);
  assert_equals(walker.currentNode, root);
}, 'After the last child is removed, the filter never sees a sibling of the root');
