test(() => {
  const parent = document.createElement('div');
  parent.innerHTML = '<i></i>'.repeat(24);
  const children = parent.childNodes;
  const middle = children.item(10);
  while (children.length > 11) parent.lastChild.remove();
  assert_equals(children[10], middle);
  middle.remove();
  assert_equals(children.item(10), null);
  const replacement = document.createComment('new last child');
  parent.appendChild(replacement);
  assert_equals(children[10], replacement);
  assert_equals(Array.from(children).at(-1), replacement);
}, 'A live childNodes list follows tail removals past an earlier indexed read and a new append');

test(() => {
  const parent = document.createElement('div');
  parent.innerHTML = '<i></i>'.repeat(32);
  const children = parent.childNodes;
  const middle = children.item(12);
  parent.moveBefore(parent.lastChild, parent.firstChild);
  assert_equals(children[13], middle);
  assert_equals(children.item(12), middle.previousSibling);
}, 'A live childNodes list follows a move within the same parent');

test(() => {
  const root = document.createElement('div');
  const source = root.appendChild(document.createElement('div'));
  const target = root.appendChild(document.createElement('div'));
  source.innerHTML = target.innerHTML = '<i></i>'.repeat(32);
  const text = source.insertBefore(document.createTextNode('move'), source.children[9]);
  const from = source.childNodes;
  const to = target.childNodes;
  const a = from[12];
  const b = to[12];
  target.moveBefore(text, b);
  assert_equals(from.item(11), a);
  assert_equals(to.item(12), text);
  assert_equals(to[13], b);
}, 'Moving text between parents updates both live childNodes lists');
