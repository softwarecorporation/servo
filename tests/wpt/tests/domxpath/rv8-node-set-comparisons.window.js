// META: title=XPath node-set comparisons and scalar coercion

const root = document.body.appendChild(document.createElement('section'));
root.innerHTML = '<i>2</i><i>9</i><b>2</b><b>2</b><u>02</u><em>0</em><s>x</s><s>9</s>';

// Equality and inequality each require a matching pair. Neither implies the other is false.
for (const [expression, expected] of [
  ['i = b', true],
  ['i != b', true],
  ['b != i', true],
  ['i != i', true],
  ['b != b', false],
  ['not(i = b)', false],
  ['missing != missing', false],
  ['i != missing', false],
  ['missing != 2', false],
  ["'2' != missing", false],

  // Strings compare literally; numbers convert each node separately.
  ['b = u', false],
  ["u != '2'", true],
  ['u != 2', false],
  ['9 = i', true],
  ['i != 9', true],
  ["'2' != i", true],
  ['s != 9', true],

  // Ordering needs any numeric pair, even after a nonnumeric first node.
  ['number(i) > 5', false],
  ["i > '5'", true],
  ['5 < i', true],
  ['s >= 9', true],
  ['9 <= s', true],
  ['b < s', true],
  ['s > b', true],
  ['s[1] <= b', false],

  // A boolean operand converts the entire set, including an empty set.
  ['missing = false()', true],
  ['false() != em', true],
  ['em > false()', true],
  ['false() >= em', false],
  ['missing <= false()', true],
  ['false() >= missing', true],
  ['i > true()', false],
]) {
  test(() => {
    const result = document.evaluate(expression, root, null, XPathResult.BOOLEAN_TYPE);
    assert_equals(result.booleanValue, expected);
  }, `XPath comparison: ${expression}`);
}
