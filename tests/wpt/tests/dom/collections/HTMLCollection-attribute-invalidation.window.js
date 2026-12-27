for (const [kind, select] of [
  ['class', root => root.getElementsByClassName('hit')],
  ['tag', root => root.getElementsByTagName('span')],
  ['namespace', root => root.getElementsByTagNameNS('*', 'span')],
  ['wildcard', root => root.getElementsByTagName('*')],
]) {
  test(() => {
    const root = document.createElement('div');
    root.innerHTML = '<span class="hit" id="first"></span><span class="hit" name="tail"></span>';
    const [first, last] = root.children;
    const list = select(root);
    assert_equals(list.length, 2);
    assert_equals(list[1], last);
    assert_equals(list[0], first);
    assert_equals(list.namedItem('first'), first);
    assert_equals(list.namedItem('tail'), last);
    assert_equals(list.namedItem('fresh'), null);

    first.id = 'fresh';
    last.removeAttribute('name');
    last.setAttribute('data-note', 'after rename');
    assert_equals(list.namedItem('first'), null);
    assert_equals(list.namedItem('tail'), null);
    assert_equals(list.fresh, first);
    last.id = 'fresh';
    root.prepend(last);
    first.title = 'after reorder';
    assert_equals(list[0], last);
    assert_equals(list.namedItem('fresh'), last);

    last.classList.remove('hit');
    first.setAttribute('data-note', 'after class change');
    assert_equals(list.length, kind === 'class' ? 1 : 2);
    assert_equals(list[0], kind === 'class' ? first : last);
    last.classList.add('hit');
    assert_equals(list[0], last);
    last.remove();
    first.title = 'after removal';
    assert_equals(list.namedItem('fresh'), first);
    assert_equals(list[0], first);
    assert_equals(list.item(1), null);
  }, `${kind} collections preserve earlier membership and name changes across unrelated writes`);
}

test(() => {
  const doc = document.implementation.createHTMLDocument();
  const link = doc.body.appendChild(doc.createElement('a'));
  const links = doc.links;
  assert_equals(links.length, 0);
  link.href = '#test';
  assert_equals(links[0], link);
  const area = doc.body.appendChild(doc.createElement('area'));
  area.id = 'map';
  area.setAttributeNS('urn:test', 'x:href', 'foreign');
  assert_equals(links.namedItem('map'), null);
  area.setAttribute('href', '');
  assert_equals(links.namedItem('map'), area);
  area.getAttributeNode('href').value = '#target';
  area.id = 'target';
  assert_equals(links.namedItem('map'), null);
  assert_equals(links.namedItem('target'), area);
  link.removeAttribute('href');
  assert_equals(links[0], area);
  area.removeAttributeNode(area.getAttributeNode('href'));
  assert_equals(links.length, 0);

  const select = doc.createElement('select');
  select.multiple = true;
  select.innerHTML = '<option></option><option></option>';
  const selected = select.selectedOptions;
  assert_equals(selected.length, 0);
  select.lastChild.selected = true;
  assert_equals(selected[0], select.lastChild);
  select.lastChild.selected = false;
  assert_equals(selected.length, 0);
}, 'Attribute-dependent links and custom option sources retain their own invalidation rules');

test(() => {
  const root = document.createElement('div');
  const list = root.getElementsByClassName('hit');
  const observed = [];
  customElements.define('collection-attribute-probe', class extends HTMLElement {
    static get observedAttributes() { return ['data-note', 'class']; }
    attributeChangedCallback(name) {
      observed.push(list.length);
      if (name === 'data-note') this.className = 'hit';
      observed.push(list[0]);
    }
  });
  const child = root.appendChild(document.createElement('collection-attribute-probe'));
  assert_equals(list.length, 0);
  child.setAttribute('data-note', 'set');
  assert_array_equals(observed, [0, 1, child, child]);
}, 'Reentrant class changes are visible before the outer attribute callback returns');

test(() => {
  const root = document.createElement('div');
  root.innerHTML = '<span class="UPPER"></span>';
  const list = root.getElementsByClassName('upper');
  assert_equals(list.length, 0);
  const quirks = new DOMParser().parseFromString('<body>', 'text/html');
  assert_equals(quirks.compatMode, 'BackCompat');
  quirks.adoptNode(root);
  assert_equals(list.length, 1);
  assert_equals(list[0], root.firstChild);
  document.adoptNode(root);
  assert_equals(list.length, 0);
}, 'A retained class collection follows the case sensitivity of the adopting document');
