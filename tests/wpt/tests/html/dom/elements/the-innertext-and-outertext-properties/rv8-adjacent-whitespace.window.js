for (const [mode, parts, expected] of [
  ['normal', ['A ', '', ' B'], 'A B'],
  ['pre-line', ['A ', ''], 'A'],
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
