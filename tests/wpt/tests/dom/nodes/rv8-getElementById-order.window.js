// META: title=Duplicate ID lookups preserve tree order after a cached first match

for (const kind of ["Document", "ShadowRoot"]) {
  test(t => {
    const host = document.body.appendChild(document.createElement("div"));
    t.add_cleanup(() => host.remove());
    const shadow = host.attachShadow({mode: "open"});
    const root = kind === "Document" ? document : shadow;
    const parent = root === document ? host : shadow;
    const id = "duplicate-tree-order";
    function match() {
      const element = document.createElement("div");
      element.id = id;
      return element;
    }
    (root === document ? shadow : host).appendChild(match());

    function check(step, ...expected) {
      assert_equals(root.getElementById(id), expected[0], `${step}: first`);
      assert_array_equals(Array.from(root.querySelectorAll("#" + id)), expected, `${step}: all`);
      assert_equals(root.getElementById(id), expected[0], `${step}: warm first`);
      assert_array_equals(Array.from(root.querySelectorAll("#" + id)), expected, `${step}: warm all`);
    }

    const branch = parent.appendChild(document.createElement("section"));
    const a = branch.appendChild(match());
    const child = a.appendChild(match());
    const b = parent.appendChild(match());
    check("nested and later sibling", a, child, b);
    const front = parent.insertBefore(match(), branch);
    check("insert", front, a, child, b);
    front.remove();
    check("remove", a, child, b);
    parent.appendChild(branch);
    check("move subtree", b, a, child);
    const replacement = match();
    parent.replaceChild(replacement, b);
    check("replace first", replacement, a, child);
    child.remove();
    check("two left", replacement, a);
    replacement.remove();
    check("one left", a);
  }, `${kind}: first and all duplicate ID matches stay in tree order across mutations`);
}
