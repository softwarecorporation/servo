// META: title=putImageData clips the source and destination together
// https://html.spec.whatwg.org/multipage/#dom-context-2d-putimagedata

test(() => {
  const canvas = document.createElement('canvas');
  canvas.width = canvas.height = 3;
  const ctx = canvas.getContext('2d');
  ctx.fillStyle = 'magenta';
  ctx.fillRect(0, 0, 3, 3);
  const pixels = new Uint8ClampedArray(new ArrayBuffer(48), 5, 36);
  const source = new ImageData(pixels, 3, 3);
  pixels.set([255, 0, 0, 255, 0, 255, 0, 128], 4 * 4);
  pixels.set([0, 0, 255, 255], 4 * 7);

  // The dirty rectangle extends beyond the left edge of the source. The
  // destination clips another column, so source (1, 1) lands at (0, 1).
  ctx.putImageData(source, -1, 0, 3, 3, -4, -2);
  pixels.fill(0);
  assert_array_equals(ctx.getImageData(0, 1, 3, 2).data, [
    255, 0, 0, 255, 0, 255, 0, 128, 255, 0, 255, 255,
    0, 0, 255, 255, 0, 0, 0, 0, 255, 0, 255, 255,
  ]);
}, 'A reversed dirty rectangle copies the correct rows and replaces transparent pixels');
