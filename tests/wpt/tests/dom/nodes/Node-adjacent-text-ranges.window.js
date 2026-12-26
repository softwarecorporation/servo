// https://dom.spec.whatwg.org/#dom-node-normalize
function observeText(root) {
  const observer = new MutationObserver(() => {});
  observer.observe(root, {subtree: true, childList: true, characterDataOldValue: true});
  return observer;
}

test(() => {
  const root = document.createDocumentFragment();
  root.append('ab', '', '', 'cd');
  const [left, blank1, blank2, right] = root.childNodes;
  const range = document.createRange();
  range.setStart(blank1, 0);
  range.setEnd(right, 1);
  const observer = observeText(root);
  root.normalize();
  assert_array_equals(root.childNodes, [left]);
  assert_equals(range.startContainer, left);
  assert_equals(range.startOffset, 2);
  assert_equals(range.endContainer, left);
  assert_equals(range.endOffset, 3);
  assert_equals(range.toString(), 'c');
  const records = observer.takeRecords();
  assert_array_equals(records.map(r => r.type), ['childList', 'childList', 'characterData', 'childList']);
  assert_array_equals(records.map(r => r.removedNodes[0]), [blank1, blank2, undefined, right]);
  assert_array_equals(records.map(r => r.nextSibling), [blank2, right, null, null]);
  assert_equals(records[2].oldValue, 'ab');
}, 'normalize transfers a range through consecutive empty text nodes and records each removal');

test(() => {
  const root = document.createDocumentFragment();
  root.append('abcd', '', '');
  const text = root.firstChild;
  const range = document.createRange();
  range.setStart(text, 2);
  range.setEnd(text, 4);
  const tail = text.splitText(2);
  const observer = observeText(root);
  assert_equals(range.startContainer, text);
  assert_equals(range.endContainer, tail);
  assert_equals(range.endOffset, 2);
  tail.replaceData(0, 1, 'XYZ');
  assert_equals(range.endOffset, 4);
  root.normalize();
  assert_equals(range.startContainer, text);
  assert_equals(range.startOffset, 2);
  assert_equals(range.endContainer, text);
  assert_equals(range.endOffset, 6);
  assert_equals(range.toString(), 'XYZd');
  const records = observer.takeRecords();
  assert_array_equals(records.map(r => r.target), [tail, text, root, root, root]);
  assert_array_equals(records.map(r => r.oldValue), ['cd', 'ab', null, null, null]);
  assert_equals(records[2].removedNodes[0], tail);
}, 'splitText then replaceData then normalize preserves both endpoints and ordered old values');

test(() => {
  const root = document.createDocumentFragment();
  root.append('ab', '');
  const text = root.firstChild;
  const range = document.createRange();
  range.setStart(root, 1);
  range.collapse(true);
  const empty = text.splitText(2);
  const observer = observeText(root);
  assert_equals(range.startOffset, 2);
  empty.replaceData(0, 0, '');
  root.normalize();
  assert_equals(range.startContainer, root);
  assert_equals(range.startOffset, 1);
  const records = observer.takeRecords();
  assert_array_equals(records.map(r => r.target), [empty, root, root]);
  assert_array_equals(records.map(r => r.oldValue), ['', null, null]);
}, 'A split at the end next to empty text preserves the parent boundary and reports no-op edits');
