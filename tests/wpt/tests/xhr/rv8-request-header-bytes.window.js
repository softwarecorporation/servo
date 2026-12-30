// META: title=XMLHttpRequest preserves normalized header bytes

for (const [label, value] of [['Latin-1 bytes', '\x80\xe9\xff'], ['an interior tab', 'a\tb']]) {
  promise_test(async () => {
    const xhr = new XMLHttpRequest();
    xhr.open('GET', '/fetch/api/resources/inspect-headers.py?headers=x-test');
    xhr.setRequestHeader('X-Test', ' ' + value + '\t');
    xhr.setRequestHeader('x-test', value);
    const done = new Promise(resolve => { xhr.onloadend = resolve; });
    xhr.send();
    await done;
    assert_equals(xhr.status, 200);
    assert_equals(xhr.getResponseHeader('x-request-x-test'), value + ', ' + value);
    assert_true(xhr.getAllResponseHeaders().includes(`x-request-x-test: ${value}, ${value}\r\n`));
  }, `setRequestHeader normalizes and combines fields containing ${label}`);
}

promise_test(async () => {
  const xhr = new XMLHttpRequest();
  xhr.open('GET', 'resources/headers.py');
  const done = new Promise(resolve => { xhr.onloadend = resolve; });
  xhr.send();
  await done;
  assert_equals(xhr.status, 200);
  assert_equals(xhr.getResponseHeader('X-Custom-Header-Comma'), '1, 2');
  const lines = xhr.getAllResponseHeaders().trimEnd().split('\r\n');
  assert_in_array('x-custom-header-comma: 1, 2', lines);
  const names = lines.map(line => line.split(':')[0].toUpperCase());
  assert_array_equals(names, names.slice().sort());
}, 'getAllResponseHeaders sorts field names and combines repeated values in order');
