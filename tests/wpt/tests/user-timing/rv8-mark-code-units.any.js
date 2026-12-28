// META: title=User Timing preserves UTF-16 name code units

const high = 'm-\ud800\0-λ';
const low = 'm-\udc00\0-λ';
const replacement = 'm-\ufffd\0-λ';

test(t => {
  t.add_cleanup(() => performance.clearMarks());
  const order = [];
  const mark = performance.mark(high, {
    get detail() {
      order.push('detail');
      performance.mark('nested');
      return 'detail-é';
    },
    get startTime() { order.push('start'); return 12; }
  });
  assert_array_equals(order, ['detail', 'start']);
  assert_equals(mark.name, high);
  assert_equals(mark.detail, 'detail-é');
  assert_equals(new PerformanceMark(new String(low)).name, low);
  const getter = Object.getOwnPropertyDescriptor(PerformanceEntry.prototype, 'name').get;
  assert_equals(getter.call(mark), high);
  assert_equals(mark.toJSON().name, high);
}, 'A nested options getter and repeated reads preserve a mark name');

test(t => {
  t.add_cleanup(() => performance.clearMeasures());
  const entry = performance.measure(high);
  assert_equals(entry.name, high);
  assert_array_equals(performance.getEntriesByName('unrelated'), []);
  assert_equals(entry.name, high);
  assert_array_equals(performance.getEntriesByName(replacement), []);
  assert_array_equals(performance.getEntriesByName(high, 'measure'), [entry]);
}, 'Even an unsuccessful name lookup must not rewrite buffered entries');

test(t => {
  t.add_cleanup(() => {
    performance.clearMarks();
    performance.clearMeasures();
  });
  const names = [high, low, replacement, 'm-\ud800\udc00\0-λ'];
  const marks = names.map((name, i) => performance.mark(name, {startTime: 10 + i}));
  const span = performance.measure('span', {start: high, duration: 5});
  assert_equals(span.startTime, marks[0].startTime);
  assert_equals(span.duration, 5);
  names.forEach((name, i) => {
    assert_array_equals(performance.getEntriesByName(name, 'mark'), [marks[i]]);
  });
  performance.clearMarks(replacement);
  assert_array_equals(performance.getEntriesByName(replacement), []);
  assert_array_equals(performance.getEntriesByName(high), [marks[0]]);
  assert_array_equals(performance.getEntriesByName(low), [marks[1]]);
  assert_array_equals(marks.map(mark => mark.name), names);
}, 'Measures, queries and clearing distinguish lone surrogates, U+FFFD and a valid pair');
