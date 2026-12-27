// META: title=XPath name tests use the principal node type of each axis

test(() => {
  const element = document.createElement('div');
  const ns = 'urn:example';
  element.setAttributeNS('http://www.w3.org/2000/xmlns/', 'xmlns:p', ns);
  element.setAttribute('id', 'plain');
  element.setAttributeNS(ns, 'p:id', 'qualified');
  element.setAttributeNS(ns, 'p:other', 'second');

  function values(path) {
    const result = document.evaluate(path, element, () => ns,
                                     XPathResult.ORDERED_NODE_SNAPSHOT_TYPE);
    return Array.from({length: result.snapshotLength}, (_, i) => result.snapshotItem(i).value);
  }

  assert_array_equals(values('@*'), ['plain', 'qualified', 'second']);
  assert_array_equals(values('@*[1]'), ['plain']);
  assert_array_equals(values('@p:*'), ['qualified', 'second']);
  assert_array_equals(values('attribute::p:*[last()]'), ['second']);
  assert_array_equals(values('@id/self::*'), []);
  assert_array_equals(values('@id/self::id'), []);
  assert_array_equals(values('@id/self::node()'), ['plain']);
}, 'Attribute wildcards exclude namespace declarations and self name tests select elements');
