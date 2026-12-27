// META: title=JSON decoding removes exactly one leading UTF-8 byte order mark

promise_test(async t => {
  const response = new Response('\uFEFF\uFEFF42');
  await promise_rejects_js(t, SyntaxError, response.json());
  assert_true(response.bodyUsed);
  assert_equals(await new Response('\uFEFF"\uFEFF水"').json(), '\uFEFF水');
}, 'A second byte order mark is JSON input, not another signature');
