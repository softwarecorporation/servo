async_test(t => {
  const calls = [];
  setTimeout(t.step_func(() => {
    calls.push("first");
    clearInterval(interval);
    clearInterval(interval);
    clearTimeout(timeout);
    clearTimeout(timeout);
  }), 0);

  const interval = setInterval(() => calls.push("interval"), 0);
  const timeout = setTimeout(() => calls.push("timeout"), 0);
  t.add_cleanup(() => clearInterval(interval));

  // The last timer witnesses both canceled slots without relying on elapsed time.
  setTimeout(t.step_func_done(() => {
    assert_array_equals(calls, ["first"]);
  }), 0);
}, "Repeatedly clearing an interval and a timeout from an earlier timer skips both callbacks");
