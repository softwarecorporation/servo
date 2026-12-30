// META: title=XPath node sets are unique and in document order before filtering

const root = document.body.appendChild(document.createElement('section'));
root.innerHTML = '<i id="first"><b></b><b></b></i><i id="middle"><b></b><b></b></i><i id="last"><b></b></i>';
const [first, middle, last] = root.children;

function count(path) {
  return document.evaluate(`count(${path})`, root, null, XPathResult.NUMBER_TYPE).numberValue;
}

function nodes(path) {
  const result = document.evaluate(path, root, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE);
  return Array.from({length: result.snapshotLength}, (_, i) => result.snapshotItem(i));
}

test(() => {
  assert_equals(count('i[position() > 1] | i'), 3);
  assert_array_equals(nodes('(i[position() > 1] | i)[1]'), [first]);
  assert_array_equals(nodes('((i[3] | i[1]) | (i[2] | i[1]))[2]'), [middle]);
  assert_array_equals(nodes('i[count(b | b) = 2]'), [first, middle]);
}, 'Unions combine overlapping operands before functions and predicates consume them');

test(() => {
  assert_equals(count('i/b/parent::i'), 3);
  assert_equals(count('i/b/parent::i/b'), 5);
  assert_array_equals(nodes('(i/b/parent::i)[2]'), [middle]);
  assert_equals(count('i/preceding-sibling::i'), 2);
  assert_array_equals(nodes('i[3]/preceding-sibling::i[1]'), [middle]);
  assert_array_equals(nodes('(i[3]/preceding-sibling::i)[1]'), [first]);
}, 'Path steps merge duplicate parents and siblings after applying axis predicates');

test(() => {
  assert_equals(count("id('last first first middle last')"), 3);
  assert_array_equals(nodes("id('last first first middle last')[2]"), [middle]);
}, 'Repeated ID tokens produce one node each before filtering');

test(() => {
  const expected = [first, first.getAttributeNode('id'), middle, middle.getAttributeNode('id'),
                    last, last.getAttributeNode('id')];
  assert_array_equals(nodes('i | i/@id'), expected);
  assert_array_equals(nodes('i/@id | i'), expected);
}, 'Attributes follow their owners whichever operand supplies them');
