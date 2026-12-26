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
