test(() => {
  for (const z of [1, Number.MIN_VALUE, Number.MAX_VALUE]) {
    const rotation = new DOMMatrixReadOnly().rotateAxisAngle(0, 0, z, 90);
    assert_true(rotation.is2D);
    assert_array_approx_equals([rotation.a, rotation.b, rotation.c, rotation.d],
                               [0, 1, -1, 0], 1e-12, `z = ${z}`);
  }
}, 'A quarter turn about the Z axis is independent of the length of the axis');

test(() => {
  for (const scale of [1, Number.MIN_VALUE, Number.MAX_VALUE / 2]) {
    const matrix = new DOMMatrix();
    matrix.rotateAxisAngleSelf(scale, 2 * scale, -2 * scale, 180);
    assert_false(matrix.is2D);
    // A half turn maps (1, 0, 0) to twice its projection on (1, 2, -2) minus itself.
    assert_array_approx_equals([matrix.m11, matrix.m12, matrix.m13],
                               [-7 / 9, 4 / 9, -4 / 9], 1e-12, `scale = ${scale}`);
  }
}, 'A finite axis can have a length outside the representable range');
