for (const [mode, parts, expected] of [
  ['normal', ['A ', '', ' B'], 'A B'],
  ['pre-line', ['A ', ''], 'A'],
  ['pre-line', ['A\t ', ''], 'A'],
  ['pre-line', ['A\r\n', ''], 'A\n'],
  ['normal', ['A\r\n', ''], 'A'],
  ['pre-line', ['A\n', ' B'], 'A\nB'],
  ['break-spaces', ['A ', ' B'], 'A  B'],
  ['break-spaces', ['A '], 'A '],
  ['break-spaces', ['A\t'], 'A\t'],
  ['pre-wrap', ['A ', '', ' B'], 'A  B'],
  ['normal', ['A', ' ', 'B'], 'A B'],
]) {
  test(t => {
    const row = document.body.appendChild(document.createElement('div'));
    t.add_cleanup(() => row.remove());
    row.style.whiteSpace = mode;
    const nodes = parts.map(() => row.appendChild(new Text('old')));
    void row.offsetHeight;
    nodes.forEach((node, i) => node.data = parts[i]);
    assert_equals(row.innerText, expected, 'innerText');
    assert_equals(row.outerText, expected, 'outerText');
  }, `${mode} after editing adjacent nodes ${JSON.stringify(parts)}`);
}

for (const [html, expected] of [
  ['A \t<br>B', 'A\nB'],
  ['A\r\n<br>B', 'A\n\nB'],
  ['A<br>\n<br>B', 'A\n\n\nB'],
  ['A<div> </div>B', 'A\nB'],
  ['A<div>\n</div>B', 'A\n\n\nB'],
]) {
  test(t => {
    const row = document.body.appendChild(document.createElement('div'));
    t.add_cleanup(() => row.remove());
    row.style.whiteSpace = 'pre-line';
    row.innerHTML = html;
    assert_equals(row.innerText, expected, 'innerText');
    assert_equals(row.outerText, expected, 'outerText');
  }, `pre-line boundaries ${JSON.stringify(html)}`);
}
