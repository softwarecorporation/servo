// META: title=XHR snapshots live upload listeners at send()

for (const state of ['missing', 'null', 'cleared', 'removed', 'aborted', 'active']) {
  async_test(t => {
    const xhr = new XMLHttpRequest();
    xhr.open('POST', 'resources/content.py');
    const upload = xhr.upload;
    const listener = () => {};
    if (state === 'active' || state === 'cleared') upload.onprogress = listener;
    if (state === 'null' || state === 'cleared') upload.onprogress = null;
    if (state === 'removed') {
      upload.addEventListener('progress', listener);
      upload.removeEventListener('progress', listener);
    }
    if (state === 'aborted') {
      const controller = new AbortController();
      upload.addEventListener('progress', listener, {signal: controller.signal});
      controller.abort();
    }

    let completed = false;
    xhr.onloadend = t.step_func_done(() => {
      assert_equals(xhr.status, 200);
      assert_equals(xhr.responseText, 'body');
      assert_equals(completed, state === 'active');
    });
    xhr.send('body');
    // A later registration cannot turn on upload events for this request.
    upload.onload = t.step_func(() => { completed = true; });
  }, `Upload listener at send(): ${state}`);
}
