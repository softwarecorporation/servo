// https://html.spec.whatwg.org/multipage/#the-htmlallcollection-interface

test(() => {
  const doc = document.implementation.createHTMLDocument();
  const all = doc.all;
  assert_equals(all, doc.all);
  doc.body.innerHTML = '<input id="first" name="second"><div id="second" name="ignored"></div>' +
                       '<svg><a id="third" name="foreign"></a></svg><a id="first" name="first"></a>';
  const [input, div, svg, anchor] = doc.body.children;
  assert_array_equals(Object.getOwnPropertyNames(all).filter(key => !/^\d+$/.test(key)),
                      ["first", "second", "third"]);
  assert_false(Object.prototype.propertyIsEnumerable.call(all, "first"));
  assert_equals(all.third, svg.firstChild);
  assert_equals(all.namedItem("foreign"), null);
  assert_equals(all.namedItem("ignored"), null);
  assert_array_equals(Array.from(all.first), [input, anchor]);
  const matches = all.namedItem("second");
  assert_array_equals(Array.from(matches), [input, div]);
  div.before(anchor);
  anchor.name = "second";
  input.remove();
  assert_array_equals(Array.from(matches), [anchor, div]);
  div.id = "changed";
  assert_equals(matches.length, 1);
  assert_equals(all.second, anchor);
}, "Document.all uses tree order, id before name, and live, duplicate-free matches");

test(() => {
  const doc = document.implementation.createHTMLDocument();
  doc.body.innerHTML = '<div id="+1"></div><div id="0"></div><div id="item"></div>';
  const all = doc.all;
  assert_equals(all.item("+1"), doc.body.firstChild);
  assert_equals(all.item("0"), doc.documentElement);
  assert_equals(all.namedItem("0"), doc.body.children[1]);
  assert_equals(all("item"), doc.body.lastChild);
  assert_throws_js(TypeError, () => all(Symbol()));
  assert_equals(Reflect.apply(all, document, ["+1", "ignored"]), doc.body.firstChild);
}, "The caller uses its own collection, Web IDL string conversion and only the first argument");

test(() => {
  const doc = document.implementation.createHTMLDocument();
  const input = doc.body.appendChild(doc.createElement("input"));
  input.id = "current";
  const all = doc.all;
  input.disabled = all;
  assert_false(input.disabled);
  assert_false(Reflect.deleteProperty(all, "current"));
  assert_equals(all.current, input);
  input.remove();
  all.current = 17;
  assert_equals(all.current, 17);
  assert_true(Reflect.deleteProperty(all, "current"));
}, "Named properties are live and undeletable; Web IDL boolean conversion treats all as false");
