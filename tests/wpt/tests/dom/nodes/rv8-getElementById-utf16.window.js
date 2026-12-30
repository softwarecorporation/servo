// META: title=getElementById compares exact UTF-16 code units in tree order
const high = "x\uD800y", low = "x\uDC00y", replacement = "x\uFFFDy";
const svg = "http://www.w3.org/2000/svg";

for (const [kind, create] of [
  ["Document", () => document.implementation.createDocument(svg, "svg", null)],
  ["ShadowRoot", () => document.createElement("div").attachShadow({mode: "open"})],
  ["DocumentFragment", () => document.createDocumentFragment()],
]) {
  function setup(...ids) {
    const root = create();
    const parent = root.documentElement || root;
    const elements = ids.map((id, index) => {
      const element = index % 2 ? document.createElementNS(svg, "g") : document.createElement("div");
      element.setAttributeNS("urn:test", "p:id", high);
      element.id = id;
      return parent.appendChild(element);
    });
    return [root, parent, ...elements];
  }

  test(() => {
    const [root, , a, b, c] = setup("Test", "test", "x\uD83D\uDE00y");
    assert_equals(root.getElementById("Test"), a);
    assert_equals(root.getElementById("test"), b);
    assert_equals(root.getElementById("x\uD83D\uDE00y"), c);
    assert_equals(root.getElementById(high), null);
  }, `${kind}: case, paired surrogates and namespaced id attributes`);

  test(() => {
    const [root, , a, b, c] = setup(replacement, high, low);
    assert_equals(root.getElementById(high), b);
    assert_equals(root.getElementById(low), c);
    assert_equals(root.getElementById(replacement), a);
  }, `${kind}: literal replacement and lone high and low surrogates are distinct`);

  test(() => {
    const [root, parent, first, literal, second] = setup(high, replacement, high);
    assert_equals(root.getElementById(high), first);
    parent.appendChild(first);
    assert_equals(root.getElementById(high), second);
    literal.appendChild(first);
    assert_equals(root.getElementById(high), first);
    first.remove();
    assert_equals(root.getElementById(high), second);
  }, `${kind}: duplicate exact IDs follow tree order across moves`);

  test(() => {
    const [root, , a, b] = setup(high, low);
    assert_equals(root.getElementById(high), a);
    a.setAttribute("id", replacement);
    assert_equals(root.getElementById(high), null);
    assert_equals(root.getElementById(replacement), a);
    b.id = high;
    assert_equals(root.getElementById(high), b);
    a.removeAttribute("id");
    assert_equals(root.getElementById(replacement), null);
  }, `${kind}: changing only the original code units changes the match`);
}
