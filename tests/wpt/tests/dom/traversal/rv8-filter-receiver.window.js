for (const factory of ['createTreeWalker', 'createNodeIterator']) {
  test(() => {
    const root = document.createElement('div');
    const child = root.appendChild(document.createElement('span'));
    const first = factory === 'createTreeWalker' ? child : root;
    function acceptNode(node) {
      'use strict';
      assert_equals(this, undefined);
      assert_equals(node, first);
      return NodeFilter.FILTER_ACCEPT;
    }
    assert_equals(document[factory](root, NodeFilter.SHOW_ELEMENT, acceptNode).nextNode(), first);
    const filter = {
      acceptNode(node) {
        assert_equals(this, filter);
        assert_equals(node, first);
        return NodeFilter.FILTER_ACCEPT;
      }
    };
    assert_equals(document[factory](root, NodeFilter.SHOW_ELEMENT, filter).nextNode(), first);
  }, `${factory} distinguishes callable and object filter receivers`);
}
