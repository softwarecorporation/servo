// META: title=Document position after moving distant siblings

test(t => {
  const root = document.body.appendChild(document.createElement('div'));
  t.add_cleanup(() => root.remove());
  const nodes = Array.from({length: 513}, () => {
    const child = root.appendChild(document.createElement('span'));
    child.appendChild(document.createTextNode('x'));
    return child;
  });
  function before(a, b) {
    assert_equals(a.compareDocumentPosition(b), Node.DOCUMENT_POSITION_FOLLOWING);
    assert_equals(b.compareDocumentPosition(a), Node.DOCUMENT_POSITION_PRECEDING);
    assert_equals(a.firstChild.compareDocumentPosition(b.firstChild), Node.DOCUMENT_POSITION_FOLLOWING);
  }

  before(nodes[100], nodes[400]);
  root.insertBefore(nodes[400], nodes[25]);
  before(nodes[400], nodes[100]);
  root.moveBefore(nodes[25], nodes[490]);
  before(nodes[300], nodes[25]);
  root.appendChild(nodes[100]);
  root.appendChild(nodes[200]);
  before(nodes[450], nodes[100]);
  const fragment = document.createDocumentFragment();
  fragment.append(nodes[475], nodes[430]);
  root.insertBefore(fragment, nodes[75]);
  before(nodes[475], nodes[430]);
  before(nodes[430], nodes[300]);
}, 'Sibling and descendant positions follow insertions, moves, appends and fragment insertion');
