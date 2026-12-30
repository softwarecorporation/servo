// META: title=getElementsByName matches exact UTF-16 code units in live lists

const high = 'name-\uD800';
const low = 'name-\uDC00';
const replacement = 'name-\uFFFD';

function fixture(t) {
  const root = document.body.appendChild(document.createElement('section'));
  t.add_cleanup(() => root.remove());
  return function add(name, ns) {
    const node = ns ? document.createElementNS(ns, 'g') : document.createElement('input');
    node.setAttribute('name', name);
    return root.appendChild(node);
  };
}

function check(list, expected, step) {
  assert_equals(list.length, expected.length, step + ' length');
  expected.forEach((node, i) => {
    assert_equals(list.item(i), node, step + ' item ' + i);
    assert_equals(list[i], node, step + ' index ' + i);
  });
  assert_equals(list.item(expected.length), null, step + ' past end');
}

test(t => {
  const add = fixture(t);
  const a = add(high);
  const b = add(replacement);
  const c = add(low);
  const d = add(high);
  check(document.getElementsByName(high), [a, d], 'high');
  check(document.getElementsByName(low), [c], 'low');
  check(document.getElementsByName(replacement), [b], 'literal replacement');
}, 'Lone surrogates and literal U+FFFD have separate ordered results');

test(t => {
  const add = fixture(t);
  const highs = document.getElementsByName(high);
  const replacements = document.getElementsByName(replacement);
  const lows = document.getElementsByName(low);
  const a = add(high);
  check(highs, [a], 'insert');
  a.setAttribute('name', replacement);
  check(highs, [], 'renamed away');
  check(replacements, [a], 'literal replacement');
  a.setAttribute('name', low);
  check(replacements, [], 'renamed again');
  check(lows, [a], 'low');
  a.removeAttribute('name');
  check(lows, [], 'removed');
}, 'Existing lists observe renames with the same scalar key and removal');

test(t => {
  const add = fixture(t);
  add(high, 'http://www.w3.org/2000/svg');
  add(replacement, 'http://www.w3.org/1998/Math/MathML');
  const html = add(replacement);
  check(document.getElementsByName(replacement), [html], 'HTML only');
  check(document.getElementsByName(high), [], 'no HTML high');
}, 'Foreign names do not participate in UTF-16 name matching');

test(t => {
  const add = fixture(t);
  const plain = add('name-control');
  const pair = add('name-\uD800\uDC00');
  const valid = add(replacement);
  const untouched = document.getElementsByName(replacement);
  const other = add('other');
  other.setAttribute('name', 'other-\uD800');
  check(document.getElementsByName('name-control'), [plain], 'ASCII');
  check(document.getElementsByName('name-\u{10000}'), [pair], 'valid pair');
  check(untouched, [valid], 'untouched replacement');
}, 'Ordinary names, valid pairs and an untouched replacement character still match');
