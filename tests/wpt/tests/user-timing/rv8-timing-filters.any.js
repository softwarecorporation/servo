// META: title=User Timing filters and end marks use exact UTF-16 names

const highName = 'filter-\ud800\0x';
const lowName = 'filter-\udc00\0x';
const replacementName = 'filter-\ufffd\0x';
const missingName = 'filter-\ud801\0x';

test(t => {
  t.add_cleanup(() => {
    performance.clearMeasures();
    performance.clearMarks(highName);
  });
  const mark = performance.mark(highName);
  const names = [highName, lowName, replacementName, highName];
  const entries = names.map((name, i) => performance.measure(name, {start: i + 1, duration: 1}));
  const remaining = () => performance.getEntriesByType('measure').filter(e => entries.includes(e));

  performance.clearMeasures(missingName);
  assert_array_equals(remaining(), entries);
  assert_array_equals(entries.map(e => e.name), names);
  performance.clearMeasures(highName);
  assert_array_equals(remaining(), [entries[1], entries[2]]);
  assert_true(performance.getEntriesByType('mark').includes(mark));
  performance.clearMeasures(new String(lowName));
  assert_array_equals(remaining(), [entries[2]]);
  assert_array_equals(entries.map(e => e.name), names);
}, 'clearMeasures removes all exact matches, leaves same-named marks, and preserves held names');

test(t => {
  t.add_cleanup(() => {
    performance.clearMeasures();
    performance.clearMarks();
  });
  const names = [highName, lowName, replacementName];
  const marks = names.map((name, i) => performance.mark(name, {startTime: 40 + 10 * i}));
  const positional = performance.measure('positional', undefined, highName);
  const options = performance.measure('options', {end: lowName, duration: 5});
  assert_equals(positional.duration, 40);
  assert_equals(options.startTime, 45);
  assert_equals(options.duration, 5);
  assert_array_equals(marks.map(e => e.name), names);
}, 'Positional endMark and repeated options.end lookup distinguish both surrogates from U+FFFD');

promise_test(async t => {
  const delivered = new Promise(resolve => {
    const observer = new PerformanceObserver(list => resolve(list));
    t.add_cleanup(() => {
      observer.disconnect();
      performance.clearMeasures();
      performance.clearMarks(highName);
    });
    observer.observe({entryTypes: ['mark', 'measure']});
  });
  const mark = performance.mark(highName, {startTime: 1});
  const names = [highName, lowName, replacementName];
  const measures = names.map((name, i) => performance.measure(name, {start: i + 2, duration: 1}));
  // The observer owns a separate queue of references to the original entries.
  performance.clearMeasures(highName);
  const list = await delivered;
  assert_array_equals(list.getEntriesByName(missingName), []);
  assert_array_equals(list.getEntriesByName(highName), [mark, measures[0]]);
  assert_array_equals(list.getEntriesByName(highName, 'mark'), [mark]);
  names.forEach((name, i) => {
    assert_array_equals(list.getEntriesByName(name, 'measure'), [measures[i]]);
  });
  assert_equals(mark.name, highName);
  assert_array_equals(measures.map(e => e.name), names);
}, 'Observer filters keep exact names and entry types even after the timeline is cleared');
