// META: title=Constructed UI events read standard EventModifierInit members
// https://w3c.github.io/uievents/#dictdef-eventmodifierinit
for (const EventClass of [KeyboardEvent, MouseEvent, PointerEvent, WheelEvent]) {
  for (const key of ['AltGraph', 'CapsLock', 'Fn', 'FnLock', 'Hyper', 'NumLock',
                     'ScrollLock', 'Super', 'Symbol', 'SymbolLock']) {
    test(() => {
      const event = new EventClass('test', {
        ['modifier' + key]: true,
        shiftKey: true,
        get ['keyModifierState' + key]() { assert_unreached('obsolete member'); },
      });
      assert_true(event.getModifierState(key));
      assert_true(event.shiftKey);
      assert_true(event.getModifierState('Shift'));
      assert_false(event.getModifierState(key === 'CapsLock' ? 'AltGraph' : 'CapsLock'));
      assert_false(event.getModifierState(key.toLowerCase()));
      assert_false(new EventClass('test').getModifierState(key));
    }, `${EventClass.name} honors modifier${key} independently`);
  }
}
