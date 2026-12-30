// META: title=Rendered line breaks in innerText and outerText
// https://html.spec.whatwg.org/multipage/#rendered-text-collection-steps

for (const [markup, expected] of [
  ['a<br>b', 'a\nb'],
  ['a<br><br>b', 'a\n\nb'],
  ['a<br hidden>b', 'ab'],
  ['a<br style="display:none">b', 'ab'],
  ['a <br style="display:none">b', 'a b'],
  ['a<br style="display:contents">b', 'ab'],
  ['a<span style="display:contents"><br></span>b', 'a\nb'],
  ['a<span style="display:none"><br style="display:inline;visibility:visible"></span>b', 'ab'],
  ['a<br style="visibility:hidden">b', 'ab'],
  ['a<span style="visibility:hidden"><br></span>b', 'ab'],
  ['a<span style="visibility:hidden"><br style="visibility:visible"></span>b', 'a\nb'],
]) {
  test(t => {
    const root = document.body.appendChild(document.createElement('div'));
    t.add_cleanup(() => root.remove());
    root.innerHTML = markup;
    assert_equals(root.innerText, expected, 'innerText');
    assert_equals(root.outerText, expected, 'outerText');
  }, `Rendered text of ${markup}`);
}

test(t => {
  const root = document.body.appendChild(document.createElement('div'));
  t.add_cleanup(() => root.remove());
  root.innerHTML = 'a<span><br></span>b';
  const span = root.firstElementChild;
  const br = span.firstElementChild;
  assert_equals(root.innerText, 'a\nb');
  span.style.display = 'none';
  assert_equals(root.innerText, 'ab');
  span.style.display = 'contents';
  assert_equals(root.innerText, 'a\nb');
  br.style.display = 'none';
  assert_equals(root.innerText, 'ab');
  br.style.display = 'inline';
  assert_equals(root.innerText, 'a\nb');
  br.style.visibility = 'hidden';
  assert_equals(root.innerText, 'ab');
  br.style.visibility = 'visible';
  assert_equals(root.outerText, 'a\nb');
}, 'Changing display and visibility updates the break on the next read');
