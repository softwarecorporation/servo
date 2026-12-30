// META: script=helper.js

// https://webidl.spec.whatwg.org/#legacy-platform-object-defineownproperty
test(() => {
  const select = document.createElement('select');
  const options = select.options;
  const option = document.createElement('option');
  option.setAttribute('name', 'item');
  select.append(option);
  assert_equals(options.namedItem('item'), option);
  assert_false(Object.hasOwn(options, 'item'), 'The inherited method hides the option');
  assert_false(Reflect.defineProperty(options, 'item', {value: 1}), 'The name is still supported');
  assert_throws_js(TypeError, () => Object.defineProperty(options, 'item', {get() {}}));
  option.remove();
  assert_true(Reflect.defineProperty(options, 'item', {value: 2}));
  assert_equals(options.item, 2);
}, 'A prototype method hides a supported option name but does not allow redefining it');

test(() => {
  const select = document.createElement('select');
  const options = select.options;
  Object.defineProperty(options, '01', {value: 1, configurable: true});
  const option = document.createElement('option');
  option.id = '01';
  select.append(option);
  assert_true(Reflect.defineProperty(options, '01', {value: 2}));
  assert_equals(options['01'], 2);
  assert_true(Reflect.deleteProperty(options, '01'));
  assert_equals(options['01'], option);
}, 'An earlier expando shadows an option named 01 until deleted');

test(() => {
  const select = document.createElement('select');
  const option = document.createElement('option');
  assert_true(Reflect.defineProperty(select.options, '0', {
    value: option, writable: false, enumerable: false, configurable: false
  }));
  assert_equals(select[0], option);
  assert_prop_desc_equals(select.options, '0', {
    value: option, writable: true, enumerable: true, configurable: true
  });
}, 'Defining an options index invokes the setter and ignores descriptor flags');

test(() => {
  const div = document.createElement('div');
  Object.defineProperty(div.dataset, '4294967294', {value: 'x'});
  assert_equals(div.getAttribute('data-4294967294'), 'x');
  assert_equals(div.dataset['4294967294'], 'x');
}, 'The largest array index is a string name on DOMStringMap');
