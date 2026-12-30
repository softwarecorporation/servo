test(() => {
  const url = new URL("https://example.org/?a=a%20~&b#end");
  const params = url.searchParams;
  params.sort();
  params.sort();
  assert_equals(url.href, "https://example.org/?a=a+%7E&b=#end");

  url.search = "?z=3&a=2&a=1";
  params.sort();
  assert_equals(url.search, "?a=2&a=1&z=3");
  url.href = "https://example.org/other?a=%20&b=~";
  params.sort();
  assert_equals(url.href, "https://example.org/other?a=+&b=%7E");
  url.search = "?";
  params.sort();
  assert_equals(url.href, "https://example.org/other");
}, "Sorting an already ordered list normalizes each new URL query");

test(() => {
  const url = new URL("https://example.org/?z=3&b=2&b=1");
  const params = url.searchParams;
  params.sort();
  params.append("a", "+");
  params.sort();
  assert_equals(url.search, "?a=%2B&b=2&b=1&z=3");
  params.set("0", " ~");
  params.sort();
  assert_equals(url.search, "?0=+%7E&a=%2B&b=2&b=1&z=3");
  params.set("b", "4");
  params.delete("z");
  params.sort();
  assert_equals(url.search, "?0=+%7E&a=%2B&b=4");
}, "Repeating sort after appending, replacing and deleting pairs updates the linked URL");

test(() => {
  const params = new URLSearchParams("z=0&a=1&a=2&b=3");
  const seen = [];
  params.forEach((value, key) => {
    seen.push(key + value);
    params.sort();
  });
  assert_array_equals(seen, ["z0", "a2", "b3", "z0"]);
}, "Repeated sorts preserve duplicate ordering and the position of a live iterator");
