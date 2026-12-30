// META: title=XHR response objects after open()

for (const type of ['arraybuffer', 'blob', 'document']) {
  promise_test(async () => {
    const xhr = new XMLHttpRequest();
    const xml = type === 'document';
    function read(value) {
      if (xml) return value.documentElement.localName;
      if (type === 'blob') return value.text();
      return String.fromCharCode(...new Uint8Array(value));
    }
    async function send() {
      const done = new Promise(resolve => { xhr.onloadend = resolve; });
      xhr.send();
      await done;
      assert_equals(xhr.status, 200);
      if (xml) assert_equals(xhr.responseXML, xhr.response);
      return xhr.response;
    }
    xhr.open('GET', xml ? 'resources/well-formed.xml' : 'resources/top.txt');
    xhr.responseType = type;
    const old = await send();
    assert_equals(await read(old), xml ? 'html' : 'top');

    xhr.open('GET', xml ? 'resources/base.xml' : 'resources/pass.txt');
    assert_equals(xhr.response, null);
    if (xml) assert_equals(xhr.responseXML, null);
    const current = await send();
    assert_equals(xhr.responseType, type);
    assert_equals(await read(current), xml ? 'base' : 'PASS\n', 'second response');
    assert_equals(await read(old), xml ? 'html' : 'top', 'retained first response');
    assert_not_equals(current, old);
    assert_equals(xhr.response, current);
  }, `open() replaces the cached ${type} without changing the retained response`);
}
