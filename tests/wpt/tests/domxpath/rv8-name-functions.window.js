// META: title=XPath name functions on attributes and processing instructions

function names(context, path = '') {
  return ['name', 'local-name', 'namespace-uri'].map(fn =>
    document.evaluate(`${fn}(${path})`, context, () => 'urn:example',
                      XPathResult.STRING_TYPE).stringValue);
}

test(() => {
  const element = document.createElement('div');
  element.setAttribute('id', 'plain');
  element.setAttributeNS('urn:example', 'p:caseX', 'qualified');
  assert_array_equals(names(element, '@id'), ['id', 'id', '']);
  assert_array_equals(names(element, '@alias:caseX'), ['p:caseX', 'caseX', 'urn:example']);
  assert_array_equals(names(element, '@missing'), ['', '', '']);
}, 'Name functions use the attribute prefix, not the resolver alias, and handle empty sets');

test(() => {
  const element = document.createElement('div');
  element.setAttribute('id', 'plain');
  element.setAttributeNS('urn:example', 'p:caseX', 'qualified');
  const plain = element.getAttributeNode('id');
  const qualified = element.getAttributeNodeNS('urn:example', 'caseX');
  assert_array_equals(names(plain), ['id', 'id', '']);
  assert_array_equals(names(qualified), ['p:caseX', 'caseX', 'urn:example']);
}, 'Name functions default to the attribute context node');

test(() => {
  const element = document.createElement('div');
  const pi = document.createProcessingInstruction('myTarget', 'data');
  element.appendChild(pi);
  assert_array_equals(names(pi), ['myTarget', 'myTarget', '']);
  assert_array_equals(names(element, 'processing-instruction()'), ['myTarget', 'myTarget', '']);
}, 'Processing instructions have a target as their name and no namespace');
