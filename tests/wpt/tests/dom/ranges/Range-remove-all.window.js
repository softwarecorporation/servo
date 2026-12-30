test(() => {
  const parent = document.createElement('div');
  parent.append('a', 'bc');
  const fragment = document.createDocumentFragment();
  fragment.append('de', 'f');
  const old = new Range(), incoming = new Range();
  old.setStart(parent, 1);
  old.setEnd(parent.lastChild, 1);
  incoming.setStart(fragment.firstChild, 1);
  incoming.setEnd(fragment, 2);

  parent.replaceChildren(fragment);

  for (const [range, container] of [[old, parent], [incoming, fragment]]) {
    assert_equals(range.startContainer, container);
    assert_equals(range.startOffset, 0);
    assert_true(range.collapsed);
  }
}, 'Replacing with a fragment collapses mixed text and parent boundaries in both original containers');
