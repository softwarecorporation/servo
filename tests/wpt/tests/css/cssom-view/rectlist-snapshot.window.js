// META: title=Client rectangle lists retain snapshots and item identity
for (const kind of ['Element', 'Range']) {
  test(t => {
    const host = document.createElement('div');
    host.style.cssText = 'position:absolute;left:10px;top:20px;white-space:pre';
    const span = document.createElement('span');
    span.textContent = 'a\nbb\nccc';
    host.appendChild(span);
    document.body.appendChild(host);
    t.add_cleanup(() => host.remove());
    const range = document.createRange();
    range.selectNodeContents(span);
    const target = kind === 'Element' ? span : range;
    const held = target.getClientRects(), ref = target.getClientRects();
    const cold = target.getClientRects();
    const n = held.length, first = held.item(0);
    const geometry = r => [r.x, r.y, r.width, r.height];
    assert_greater_than(n, 1);
    assert_equals(ref.length, n);
    assert_equals(first, held[0]);
    assert_not_equals(first, ref[0]);
    const expected = Array.from(ref, geometry);
    const last = expected[n - 1], x = ref[0].x;
    first.x = x + 123;
    assert_equals(held[0].x, x + 123);
    assert_equals(ref[0].x, x);
    host.style.left = '50px';
    const moved = target.getClientRects();
    assert_approx_equals(moved[0].x, x + 40, 0.01);
    assert_approx_equals(moved[n - 1].x, last[0] + 40, 0.01);
    host.style.display = 'none';
    const empty = target.getClientRects();
    assert_equals(empty.length, 0);
    assert_equals(held.length, n);
    assert_equals(held.item(0), first);
    assert_equals(held[0].x, x + 123);
    assert_array_equals(geometry(held[n - 1]), last, 'previously unread last rect');
    assert_equals(held[n - 1], held.item(n - 1));
    const entries = Object.entries(cold);
    assert_equals(entries.length, n);
    entries.forEach(([key, rect], i) => {
      assert_equals(key, String(i));
      assert_equals(rect, cold.item(i));
      assert_array_equals(geometry(rect), expected[i]);
    });
    for (const list of [held, empty]) {
      assert_equals(list.item(list.length), null);
      assert_equals(list[list.length], undefined);
      assert_equals(list.item(-1), null);
    }
  }, `${kind}.getClientRects() preserves mutable item identity and snapshot geometry`);
}
