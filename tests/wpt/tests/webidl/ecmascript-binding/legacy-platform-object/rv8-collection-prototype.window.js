// https://webidl.spec.whatwg.org/#dfn-named-property-visibility
for (const [key, type] of [['children', 'HTMLCollection'], ['options', 'HTMLOptionsCollection']]) {
  test(() => {
    const select = document.createElement('select');
    const option = document.createElement('option');
    option.id = 'alpha';
    select.append(option);
    const collection = select[key];
    const original = Object.getPrototypeOf(collection);
    const receivers = [];
    const replacement = Object.create(original, {
      alpha: {get() { receivers.push(this); return 42; }}
    });
    assert_true(Object.hasOwn(collection, 'alpha'));
    Object.setPrototypeOf(collection, replacement);
    assert_equals(Object.getOwnPropertyDescriptor(collection, 'alpha'), undefined);
    assert_equals(receivers.length, 0, 'Checking visibility must not invoke the getter');
    const receiver = {};
    assert_equals(Reflect.get(collection, 'alpha', receiver), 42);
    assert_array_equals(receivers, [receiver]);
    Object.setPrototypeOf(collection, original);
    assert_equals(Object.getOwnPropertyDescriptor(collection, 'alpha').value, option);
  }, `${type}: replacing and restoring the prototype updates named property visibility`);

  test(() => {
    const select = document.createElement('select');
    const option = document.createElement('option');
    option.id = 'item';
    select.append(option);
    const collection = select[key];
    const original = Object.getPrototypeOf(collection);
    assert_false(Object.hasOwn(collection, 'item'));
    Object.setPrototypeOf(collection, null);
    assert_equals(collection.item, option);
    assert_true(Object.hasOwn(collection, 'item'));
    Object.setPrototypeOf(collection, original);
    assert_equals(collection.item(0), option);
    assert_false(Object.hasOwn(collection, 'item'));
  }, `${type}: a null prototype exposes an option hidden by the item method`);

  test(() => {
    const collection = document.createElement('select')[key];
    const log = [];
    Object.setPrototypeOf(collection, new Proxy({missing: 1}, {
      getOwnPropertyDescriptor() { log.push('descriptor'); },
      getPrototypeOf() { log.push('prototype'); return null; },
      get(target, name, receiver) {
        log.push(receiver === collection ? name : 'wrong receiver');
        return 99;
      }
    }));
    assert_equals(Object.getOwnPropertyDescriptor(collection, 'missing'), undefined);
    assert_array_equals(log, []);
    assert_equals(collection.missing, 99);
    assert_array_equals(log, ['missing']);
  }, `${type}: an unsupported name goes straight to the prototype getter on read`);
}
