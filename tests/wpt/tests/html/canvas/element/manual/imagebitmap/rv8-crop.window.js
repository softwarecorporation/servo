// META: title=ImageBitmap crop dimensions and pixel ownership
// https://html.spec.whatwg.org/multipage/#cropped-to-the-source-rectangle-with-formatting

for (const [width, height, options, expected] of [
  [5, 3, {resizeWidth: 7}, [7, 5]],
  [3, 5, {resizeHeight: 7}, [5, 7]],
  [5, 3, {resizeWidth: 10}, [10, 6]],
  [5, 3, {resizeWidth: 7, resizeHeight: 4}, [7, 4]],
]) {
  promise_test(async t => {
    const source = new ImageData(9, 8);
    const bitmap = await createImageBitmap(source, 2, 1, width, height, options);
    t.add_cleanup(() => bitmap.close());
    assert_array_equals([bitmap.width, bitmap.height], expected);
  }, `Resize a ${width}x${height} crop with ${JSON.stringify(options)}`);
}

promise_test(async t => {
  const pixels = new Uint8ClampedArray(new ArrayBuffer(80), 7, 60);
  const source = new ImageData(pixels, 5, 3);
  pixels.set([255, 0, 0, 128], 4 * 5);
  pixels.set([0, 255, 0, 255], 4 * 12);
  const pending = createImageBitmap(source, 3, 3, -4, -2);
  pixels.fill(255);
  const bitmap = await pending;
  t.add_cleanup(() => bitmap.close());
  const ctx = document.createElement('canvas').getContext('2d');
  ctx.drawImage(bitmap, 0, 0);
  assert_array_equals(ctx.getImageData(0, 0, 4, 2).data, [
    0, 0, 0, 0, 255, 0, 0, 128, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 0, 255,
  ]);
}, 'A clipped negative crop snapshots the offset view before the caller can edit it');
