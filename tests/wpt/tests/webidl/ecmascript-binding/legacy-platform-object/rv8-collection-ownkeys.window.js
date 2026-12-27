// https://webidl.spec.whatwg.org/#legacy-platform-object-ownpropertykeys
test(() => {
  const parent = document.createElement('div');
  const items = parent.children;
  items.z = 1;
  items.shadow = 2;
  items.a = 3;
  parent.innerHTML = '<i id="shadow"></i>';
  const expected = ['0', 'z', 'shadow', 'a'];
  assert_equals(Object.getOwnPropertyDescriptor(items, 'shadow').value, 2);
  assert_array_equals(Object.keys(items), expected);
  assert_array_equals(Reflect.ownKeys(items), expected);
  assert_array_equals(Reflect.ownKeys(Object.getOwnPropertyDescriptors(items)), expected);
}, 'A masked supported name does not move an expando out of creation order');

test(() => {
  const parent = document.createElement('div');
  parent.innerHTML = '<i id="item"></i>';
  const items = parent.children;
  assert_equals(Object.getOwnPropertyDescriptor(items, 'item'), undefined);
  assert_array_equals(Reflect.ownKeys(items), ['0']);
  Object.setPrototypeOf(items, null);
  assert_equals(Object.getOwnPropertyDescriptor(items, 'item').value, items[0]);
  assert_array_equals(Reflect.ownKeys(items), ['0', 'item']);
}, 'An inherited item method hides the name until the prototype is removed');

test(() => {
  const parent = document.createElement('div');
  const items = parent.children;
  items.extra = 1;
  parent.innerHTML = '<i id="beta"></i><i id="alpha"></i>';
  const expected = ['0', '1', 'beta', 'alpha', 'extra'];
  assert_array_equals(Object.keys(items), ['0', '1', 'extra']);
  assert_array_equals(Reflect.ownKeys(items), expected);
  assert_array_equals(Reflect.ownKeys(Object.getOwnPropertyDescriptors(items)), expected);
}, 'Visible names stay in tree order before an unrelated expando');
