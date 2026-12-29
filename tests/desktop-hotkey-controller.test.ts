// @ts-nocheck
import { expect, test } from 'bun:test';
import { createHotkeyController } from '../src/lib/runtime/desktop/hotkey-controller';

// Keep: Fn capture remains available across shortcut reconfiguration.
test('Fn capture starts and survives shortcut reconfiguration', async () => {
  const harness = createHarness();
  const controller = createHotkeyController(harness.options);
  await controller.start();
  await controller.configure('Fn');
  await controller.configure('Control+K');
  await controller.configure('Fn');
  expect(controller.activeShortcut).toBe('Fn');
  expect(harness.fnEnabled).toContain(true);
  await controller.dispose();
});

for (const source of ['Fn', 'Control+Windows', 'Primary', 'Fallback']) {
  test(`${source}: tap latches and the next tap or hold sends once`, async () => {
    for (const finishDuration of [10, 600]) {
      const harness = createHarness({ failShortcut: source === 'Fallback' ? 'Primary' : undefined });
      const controller = createHotkeyController(harness.options);
      await controller.start();
      await controller.configure(source === 'Fallback' ? 'Primary' : source, 'Fallback');
      const edge = (pressed) => ['Fn', 'Control+Windows'].includes(source)
        ? harness.fnListener({ state: pressed ? 'pressed' : 'released' })
        : harness.shortcutListener({ state: pressed ? 'Pressed' : 'Released' });
      edge(true);
      edge(true);
      expect(harness.actions).toEqual(['press']);
      harness.clock.advance(300);
      edge(false);
      harness.clock.advance(79);
      expect(harness.modes).toEqual([]);
      harness.clock.advance(1);
      expect(harness.modes).toEqual([true]);
      expect(harness.actions).toEqual(['press']);
      edge(true);
      harness.clock.advance(finishDuration);
      edge(false);
      harness.clock.advance(79);
      expect(harness.actions).toEqual(['press']);
      harness.clock.advance(1);
      edge(false);
      harness.clock.advance(100);
      expect(harness.actions).toEqual(['press', 'release']);
      expect(harness.modes).toEqual([true, false]);
      await controller.dispose();
    }
  });
}

for (const duration of [0, 299, 300, 301, 1000]) {
  test(`physical release at ${duration} ms is classified after exactly 80 ms`, async () => {
    const harness = createHarness();
    const controller = createHotkeyController(harness.options);
    await controller.start();
    await controller.configure('Fn');
    harness.fnListener({ state: 'pressed' });
    harness.clock.advance(duration);
    harness.fnListener({ state: 'released' });
    harness.clock.advance(79);
    harness.fnListener({ state: 'released' });
    expect(harness.actions).toEqual(['press']);
    harness.clock.advance(1);
    expect(harness.actions).toEqual(duration <= 300 ? ['press'] : ['press', 'release']);
    expect(harness.modes).toEqual([duration <= 300]);
    if (duration > 300) expect(harness.actionTimes.at(-1)).toBe(duration + 80);
    await controller.dispose();
  });
}

test('bounce preserves the original press time during initial and finishing holds', async () => {
  for (const finishing of [false, true]) {
    const harness = createHarness();
    const controller = createHotkeyController(harness.options);
    await controller.start();
    await controller.configure('Fn');
    harness.fnListener({ state: 'pressed' });
    if (finishing) {
      harness.fnListener({ state: 'released' });
      harness.clock.advance(80);
      harness.fnListener({ state: 'pressed' });
    }
    harness.clock.advance(250);
    harness.fnListener({ state: 'released' });
    harness.clock.advance(79);
    harness.fnListener({ state: 'pressed' });
    harness.fnListener({ state: 'pressed' });
    harness.clock.advance(1);
    expect(harness.actions).toEqual(['press']);
    harness.clock.advance(10);
    harness.fnListener({ state: 'released' });
    harness.clock.advance(80);
    expect(harness.actions).toEqual(['press', 'release']);
    expect(harness.modes).toEqual(finishing ? [true, false] : [false]);
    await controller.dispose();
  }
});

test('a press at the debounce deadline is a fresh finishing press even if the timer is delayed', async () => {
  const harness = createHarness();
  const controller = createHotkeyController(harness.options);
  await controller.start();
  await controller.configure('Fn');
  harness.fnListener({ state: 'pressed' });
  harness.fnListener({ state: 'released' });
  harness.clock.elapse(80);
  harness.fnListener({ state: 'pressed' });
  expect(harness.modes).toEqual([true]);
  harness.fnListener({ state: 'released' });
  harness.clock.advance(80);
  expect(harness.actions).toEqual(['press', 'release']);
  await controller.dispose();
});

for (const duration of [100, 1000]) {
  test(`a release at ${duration} ms settles when its timer clock is 0.1 ms early`, async () => {
    const harness = createHarness({ timerSkewMs: 0.1 });
    const controller = createHotkeyController(harness.options);
    await controller.start();
    await controller.configure('Fn');
    harness.fnListener({ state: 'pressed' });
    harness.clock.advance(duration);
    harness.fnListener({ state: 'released' });
    harness.clock.advance(10_000);
    expect(harness.actions).toEqual(duration <= 300 ? ['press'] : ['press', 'release']);
    expect(harness.modes).toEqual([duration <= 300]);
    expect(controller.hasIntent()).toBe(duration <= 300);
    await controller.dispose();
  });
}

test('pending startup retains a tap and only a current failed startup resets it', async () => {
  for (const success of [true, false]) {
    const starting = deferred();
    const harness = createHarness({ starting });
    const controller = createHotkeyController(harness.options);
    await controller.start();
    await controller.configure('Fn');
    harness.fnListener({ state: 'pressed' });
    harness.fnListener({ state: 'released' });
    harness.clock.advance(80);
    expect(harness.actions).toEqual(['press']);
    starting.resolve(success);
    await waitUntil(() => success || harness.actions.includes('cancel'));
    expect(harness.actions).toEqual(success ? ['press'] : ['press', 'cancel']);
    expect(harness.modes).toEqual(success ? [true] : [true, false]);
    if (!success) {
      harness.fnListener({ state: 'pressed' });
      expect(harness.actions).toEqual(['press', 'cancel', 'press']);
    }
    await controller.dispose();
  }
});

for (const outcome of ['success', 'failure', 'rejection']) {
  test(`reset ignores an old startup ${outcome} during a newer capture`, async () => {
    const starting = deferred();
    const harness = createHarness({ starting });
    const controller = createHotkeyController(harness.options);
    await controller.start();
    await controller.configure('Fn');
    harness.fnListener({ state: 'pressed' });
    controller.reset();
    harness.fnListener({ state: 'pressed' });
    if (outcome === 'rejection') starting.reject(new Error('old start failed'));
    else starting.resolve(outcome === 'success');
    for (let i = 0; i < 5; i += 1) await Promise.resolve();
    expect(harness.actions).toEqual(['press', 'press']);
    expect(harness.modes).toEqual([false]);
    await controller.dispose();
  });
}

test('a stale release timer cannot settle a newer pending release even after its deadline', async () => {
  const harness = createHarness();
  const controller = createHotkeyController(harness.options);
  await controller.start();
  await controller.configure('Fn');
  harness.fnListener({ state: 'pressed' });
  harness.clock.advance(400);
  harness.fnListener({ state: 'released' });
  const staleTimer = harness.clock.callbacks.at(-1);
  controller.reset();
  harness.fnListener({ state: 'pressed' });
  harness.clock.advance(301);
  harness.fnListener({ state: 'released' });
  const currentTimer = harness.clock.callbacks.at(-1);
  harness.clock.elapse(80);
  staleTimer();
  expect(harness.actions).toEqual(['press', 'press']);
  currentTimer();
  expect(harness.actions).toEqual(['press', 'press', 'release']);
  await controller.dispose();
});

test('registration falls back and disposal removes every source', async () => {
  const harness = createHarness({ failShortcut: 'Primary' });
  const controller = createHotkeyController(harness.options);
  await controller.start();
  expect(await controller.configure('Primary', 'Fallback')).toBe('Fallback');
  harness.shortcutListener({ state: 'Pressed' });
  await controller.dispose();

  expect(harness.actions).toEqual(['press', 'cancel']);
  expect(harness.unlistened).toBe(1);
  expect(harness.unregistered).toContain('Fallback');
  expect(harness.fnEnabled.at(-1)).toBe(false);
});

test('late shortcut registration is undone after disposal', async () => {
  const registration = deferred();
  const harness = createHarness({ registration });
  const controller = createHotkeyController(harness.options);
  const configuring = controller.configure('SlowShortcut');
  await waitUntil(() => harness.registrationStarted);
  const disposing = controller.dispose();
  registration.resolve();
  await Promise.all([configuring, disposing]);

  expect(harness.unregistered).toContain('SlowShortcut');
  expect(controller.getActiveShortcut()).toBeUndefined();
});

test('stale configuration cannot disable a newer native shortcut', async () => {
  const unregistration = deferred();
  const harness = createHarness();
  const controller = createHotkeyController(harness.options);
  await controller.configure('Previous');
  harness.unregistration = unregistration;

  const stale = controller.configure('NextGlobal');
  await Promise.resolve();
  const latest = controller.configure('Fn');
  unregistration.resolve();
  await Promise.all([stale, latest]);

  expect(controller.getActiveShortcut()).toBe('Fn');
  expect(harness.fnEnabled.at(-1)).toBe(true);
});

test('dispose reconciles a native enable that resolves late', async () => {
  const nativeEnable = deferred();
  const harness = createHarness({ nativeEnable });
  const controller = createHotkeyController(harness.options);
  const configuring = controller.configure('Fn');
  await Promise.resolve();
  const disposing = controller.dispose();
  nativeEnable.resolve();
  await Promise.all([configuring, disposing]);

  expect(controller.getActiveShortcut()).toBeUndefined();
  expect(harness.fnEnabled.at(-1)).toBe(false);
});

test('changing shortcut while held cancels that capture and accepts the next press', async () => {
  const harness = createHarness();
  const controller = createHotkeyController(harness.options);
  await controller.start();
  await controller.configure('Global');
  harness.shortcutListener({ state: 'Pressed' });

  await controller.configure('Fn');
  harness.fnListener({ state: 'pressed' });
  harness.clock.advance(301);
  harness.fnListener({ state: 'released' });
  harness.clock.advance(80);

  expect(harness.actions).toEqual(['press', 'cancel', 'press', 'release']);
});

test('reapplying the same shortcut preserves the held capture', async () => {
  const harness = createHarness();
  const controller = createHotkeyController(harness.options);
  await controller.start();
  await controller.configure('Fn', 'Fallback');
  harness.fnListener({ state: 'pressed' });

  await controller.configure('Fn', 'Fallback');

  expect(harness.actions).toEqual(['press']);
  harness.clock.advance(301);
  harness.fnListener({ state: 'released' });
  harness.clock.advance(80);
  expect(harness.actions).toEqual(['press', 'release']);
});

test('hands-free survives identical configuration but a changed shortcut cancels it', async () => {
  const harness = createHarness();
  const controller = createHotkeyController(harness.options);
  await controller.start();
  await controller.configure('Fn', 'Fallback');
  harness.fnListener({ state: 'pressed' });
  harness.fnListener({ state: 'released' });
  harness.clock.advance(80);
  await controller.configure('Fn', 'Fallback');
  expect(harness.actions).toEqual(['press']);
  expect(harness.modes).toEqual([true]);
  await controller.configure('Global', 'Fallback');
  expect(harness.actions).toEqual(['press', 'cancel']);
  expect(harness.modes).toEqual([true, false]);
  harness.shortcutListener({ state: 'Pressed' });
  expect(harness.actions).toEqual(['press', 'cancel', 'press']);
  await controller.dispose();
});

test('disposal cancels hands-free and invalidates a pending finishing release', async () => {
  const harness = createHarness();
  const controller = createHotkeyController(harness.options);
  await controller.start();
  await controller.configure('Fn');
  harness.fnListener({ state: 'pressed' });
  harness.fnListener({ state: 'released' });
  harness.clock.advance(80);
  harness.fnListener({ state: 'pressed' });
  harness.fnListener({ state: 'released' });
  const staleTimer = harness.clock.callbacks.at(-1);
  await controller.dispose();
  staleTimer();
  harness.clock.advance(1000);
  harness.fnListener({ state: 'pressed' });
  expect(harness.actions).toEqual(['press', 'cancel']);
  expect(harness.modes).toEqual([true, false]);
});

// Keep: health failure swaps sources and fallback presses toggle independently of hold time.
test('Windows hook failure registers fallback and recovery removes it before native capture', async () => {
  const h = createHarness({ nativeAvailable: false });
  const controller = createHotkeyController(h.options);
  await controller.start();
  expect(await controller.configure('Control+Windows', 'Fallback')).toBe('Fallback');
  const staleFallback = h.shortcutListener;
  staleFallback({ state: 'Pressed' });
  h.clock.advance(1000);
  staleFallback({ state: 'Released' });
  expect(h.actions).toEqual(['press']);
  staleFallback({ state: 'Pressed' });
  expect(h.actions).toEqual(['press', 'release']);
  h.options.boundary.setFnCaptureEnabled = async (enabled) => { h.fnEnabled.push(enabled); return true; };
  h.fnListener({ state: 'available' });
  await controller.configurationTail;
  expect(h.unregistered).toEqual(['Fallback']);
  expect(controller.getActiveShortcut()).toBe('Control+Windows');
  staleFallback({ state: 'Pressed' });
  expect(h.actions).toEqual(['press', 'release']);
  h.fnListener({ state: 'pressed' });
  expect(h.actions).toEqual(['press', 'release', 'press']);
  h.fnListener({ state: 'unavailable' });
  h.options.boundary.setFnCaptureEnabled = async (enabled) => { h.fnEnabled.push(enabled); return false; };
  await controller.configurationTail;
  expect(controller.getActiveShortcut()).toBe('Fallback');
  const afterFailure = [...h.actions];
  staleFallback({ state: 'Released' });
  staleFallback({ state: 'Pressed' });
  expect(h.actions).toEqual(afterFailure);
  await controller.dispose();
});

// Keep: a lifecycle event during registration must reconcile the latest requested settings.
test('recovery during initial fallback registration switches to native and respects a newer user shortcut', async () => {
  for (const changeSettings of [false, true]) {
    const registration = deferred();
    const h = createHarness({ nativeAvailable: false, registration });
    const controller = createHotkeyController(h.options);
    await controller.start();
    const configuring = controller.configure('Control+Windows', 'Fallback');
    while (!h.registrationStarted) await Promise.resolve();
    h.options.boundary.setFnCaptureEnabled = async () => true;
    if (changeSettings) void controller.configure('UserShortcut');
    h.fnListener({ state: 'available' });
    registration.resolve();
    await configuring;
    await controller.configurationTail;
    expect(h.unregistered).toContain('Fallback');
    expect(controller.getActiveShortcut()).toBe(changeSettings ? 'UserShortcut' : 'Control+Windows');
    await controller.dispose();
  }
});

// Keep: failed cleanup cannot enable native while a fallback registration remains owned.
test('recovery waits for fallback removal, including an in-flight registration cleanup failure', async () => {
  const registration = deferred();
  const h = createHarness({ nativeAvailable: false, registration });
  const controller = createHotkeyController(h.options);
  await controller.start();
  const configuring = controller.configure('Control+Windows', 'Fallback');
  while (!h.registrationStarted) await Promise.resolve();
  h.options.boundary.setFnCaptureEnabled = async (enabled) => { h.fnEnabled.push(enabled); return true; };
  h.options.boundary.unregister = async () => { throw new Error('unregister failed'); };
  h.fnListener({ state: 'available' });
  registration.resolve();
  await configuring.catch(() => undefined);
  await controller.configurationTail;
  expect(h.fnEnabled).not.toContain(true);
  expect(controller.getActiveShortcut()).not.toBe('Control+Windows');
  h.options.boundary.unregister = async () => {};
  await controller.dispose();
});

// Keep: cleanup must finish even if the OS refuses to unregister a shortcut.
test('dispose tolerates unregister failure and awaits capture cancellation', async () => {
  const h = createHarness();
  const controller = createHotkeyController(h.options);
  await controller.start();
  await controller.configure('Global');
  h.shortcutListener({ state: 'Pressed' });
  h.fnEnabled.length = 0;
  const cancellation = deferred();
  h.options.onCancel = () => cancellation.promise;
  h.options.boundary.unregister = async () => { throw new Error('unregister failed'); };
  let settled = false;
  const disposing = controller.dispose().then(() => { settled = true; });
  await new Promise(resolve => setTimeout(resolve, 0));
  expect(h.fnEnabled.at(-1)).toBe(false);
  expect(settled).toBe(false);
  cancellation.resolve();
  await expect(disposing).resolves.toBeUndefined();
});

// Keep: a double tap inside the 500 ms interval cancels the first tap's capture and repeats.
// The second press is timed from the first press edge; everything else keeps today's tap and hold.
async function doubleTap(h, { secondPressAt, releaseAt = 100, source = 'Fn' }) {
  const edge = (pressed) => ['Fn', 'Control+Windows'].includes(source)
    ? h.fnListener({ state: pressed ? 'pressed' : 'released' })
    : h.shortcutListener({ state: pressed ? 'Pressed' : 'Released' });
  edge(true);
  h.clock.advance(releaseAt);
  edge(false);
  h.clock.advance(secondPressAt - releaseAt);
  edge(true);
  for (let i = 0; i < 5; i += 1) await Promise.resolve();
  return edge;
}

// The clock moves on every read, so a second reading for one press edge would push 500 ms past the limit.
for (const [secondPressAt, repeats] of [[300, true], [500, true], [501, false]]) {
  test(`armed double tap with the second press at ${secondPressAt} ms ${repeats ? 'repeats' : 'finishes hands-free'}`, async () => {
    const h = createHarness({ repeatArmed: true, readStepMs: 0.1 });
    const controller = createHotkeyController(h.options);
    await controller.start();
    await controller.configure('Fn');
    const edge = await doubleTap(h, { secondPressAt });
    if (repeats) {
      expect(h.actions).toEqual(['press', 'cancel', 'repeat']);
      expect(h.modes).toEqual([true, false]);
      expect(controller.hasIntent()).toBe(false);
    } else {
      expect(h.actions).toEqual(['press']);
      edge(false);
      h.clock.advance(500);
      expect(h.actions).toEqual(['press']);
      h.clock.advance(1);
      expect(h.actions).toEqual(['press', 'release']);
    }
    await controller.dispose();
  });
}

// Keep: the first press dictates once no second press can repeat, which is strictly after 500 ms on a
// clock that may lag behind its timers, and on the next press if the timer is late. It is told once,
// with the binding of that press.
for (const source of ['Fn', 'Control+Windows', 'Global', 'Fallback']) {
  test.each([[499, false], [500, false], [501, true]])(`${source}: a second press at %d ms finds the first decided: %p`, async (at, decided) => {
    for (const late of [false, true]) {
      const h = createHarness({ nativeAvailable: source === 'Fallback' ? false : undefined, repeatArmed: true, timerSkewMs: 0.9 });
      const controller = createHotkeyController(h.options);
      await controller.start();
      await controller.configure(source === 'Fallback' ? 'Control+Windows' : source, 'Fallback');
      const edge = await doubleTap({ ...h, clock: late ? { advance: h.clock.elapse } : h.clock }, { secondPressAt: at, source });
      expect(h.decided).toEqual(decided ? [h.bindings[0]] : []);
      expect(h.actions.includes('repeat')).toBe(!decided);
      edge(false);
      h.clock.advance(5_000);
      expect(h.decided).toHaveLength(decided ? 1 : 0);
      await controller.dispose();
    }
  });
}

// Keep: the fallback toggle takes one clock reading per press, and its double-tap check and the press
// transition both use it. With a clock that moves on every read, a second reading would push this
// press past 500 ms and into finishing-held.
test('Fallback: a second press at exactly 500 ms repeats when the clock moves on every read', async () => {
  const h = createHarness({ nativeAvailable: false, repeatArmed: true, readStepMs: 0.1 });
  const controller = createHotkeyController(h.options);
  await controller.start();
  await controller.configure('Control+Windows', 'Fallback');
  await doubleTap(h, { secondPressAt: 500, source: 'Fallback' });
  expect(h.actions).toEqual(['press', 'cancel', 'repeat']);
  expect(controller.isHandsFree()).toBe(false);
  expect(controller.hasIntent()).toBe(false);
  await controller.dispose();
});

// Keep: holding the second press does nothing. Its repeats are ignored until it is released,
// that release starts nothing, and the next press starts a new recording.
for (const source of ['Fn', 'Control+Windows', 'Global', 'Fallback']) {
  test(`${source}: a held second press after a repeat repeats nothing until released`, async () => {
    const h = createHarness({ nativeAvailable: source === 'Fallback' ? false : undefined, repeatArmed: true });
    const controller = createHotkeyController(h.options);
    await controller.start();
    await controller.configure(source === 'Fallback' ? 'Control+Windows' : source, 'Fallback');
    const edge = await doubleTap(h, { secondPressAt: 300, source });
    h.clock.advance(500);
    edge(true);
    for (let i = 0; i < 5; i += 1) await Promise.resolve();
    expect(h.actions).toEqual(['press', 'cancel', 'repeat']);
    expect(controller.hasIntent()).toBe(false);
    expect(controller.isHandsFree()).toBe(false);
    expect(h.modes).toEqual([true, false]);
    edge(false);
    h.clock.advance(1000);
    expect(h.actions).toEqual(['press', 'cancel', 'repeat']);
    edge(true);
    expect(h.actions).toEqual(['press', 'cancel', 'repeat', 'press']);
    await controller.dispose();
  });
}

test('a repeat of the second press while the cancel is pending starts nothing', async () => {
  const h = createHarness({ repeatArmed: true });
  const cancellation = deferred();
  h.options.onCancel = () => { h.actions.push('cancel'); return cancellation.promise; };
  const controller = createHotkeyController(h.options);
  await controller.start();
  await controller.configure('Fn');
  await doubleTap(h, { secondPressAt: 300 });
  expect(h.actions).toEqual(['press', 'cancel']);
  h.clock.advance(100);
  h.fnListener({ state: 'pressed' });
  cancellation.resolve();
  await waitUntil(() => h.actions.includes('repeat'));
  expect(h.actions).toEqual(['press', 'cancel', 'repeat']);
  expect(controller.hasIntent()).toBe(false);
  await controller.dispose();
});

test('a release and another press during cancellation cannot start a recording or replay a stale gesture', async () => {
  const h = createHarness({ repeatArmed: true });
  const cancellation = deferred();
  h.options.onCancel = () => { h.actions.push('cancel'); return cancellation.promise; };
  const controller = createHotkeyController(h.options);
  await controller.start();
  await controller.configure('Fn');
  const edge = await doubleTap(h, { secondPressAt: 300 });
  edge(false);
  edge(false);
  h.clock.advance(100);
  edge(true);
  expect(h.actions).toEqual(['press', 'cancel']);
  await controller.configure('Global');
  cancellation.resolve();
  for (let i = 0; i < 5; i += 1) await Promise.resolve();
  expect(h.actions).toEqual(['press', 'cancel']);
  h.shortcutListener({ state: 'Pressed' });
  expect(h.actions).toEqual(['press', 'cancel', 'press']);
  await controller.dispose();
});

// Keep: disposal while the gesture's cancel is pending ends the gesture, so the repeat never runs.
test('disposal while the repeat cancel is pending skips the repeat', async () => {
  const h = createHarness({ repeatArmed: true });
  const cancellation = deferred();
  h.options.onCancel = () => { h.actions.push('cancel'); return cancellation.promise; };
  const controller = createHotkeyController(h.options);
  await controller.start();
  await controller.configure('Fn');
  await doubleTap(h, { secondPressAt: 300 });
  expect(h.actions).toEqual(['press', 'cancel']);
  await controller.dispose();
  cancellation.resolve();
  for (let i = 0; i < 10; i += 1) await Promise.resolve();
  expect(h.actions).toEqual(['press', 'cancel']);
});

test('an unarmed double tap, a bounce and a long hold keep today\'s stop and send', async () => {
  for (const sequence of ['unarmed', 'unarmed fast', 'bounce', 'hold']) {
    const h = createHarness({ repeatArmed: !sequence.startsWith('unarmed') });
    const controller = createHotkeyController(h.options);
    await controller.start();
    await controller.configure('Fn');
    if (sequence === 'hold') {
      h.fnListener({ state: 'pressed' });
      h.clock.advance(400);
    } else {
      // A re-press continues the first press for 80 ms after the release, or for 30 ms when armed.
      await doubleTap(h, { secondPressAt: { unarmed: 300, 'unarmed fast': 179, bounce: 129 }[sequence] });
      expect(h.actions).toEqual(['press']);
      h.clock.advance(400);
    }
    h.fnListener({ state: 'released' });
    h.clock.advance(80);
    for (let i = 0; i < 5; i += 1) await Promise.resolve();
    expect(h.actions).toEqual(['press', 'release']);
    await controller.dispose();
  }
});

for (const source of ['Fn', 'Fallback']) {
  // Keep: the first press binds the gesture once, and the repeat receives that binding, not a later read.
  test(`${source}: the first press binds the gesture, so disarming before the second press still submits that attempt for native verification`, async () => {
    const h = createHarness({ nativeAvailable: source === 'Fallback' ? false : undefined, repeatArmed: true });
    const controller = createHotkeyController(h.options);
    await controller.start();
    await controller.configure(source === 'Fallback' ? 'Control+Windows' : source, 'Fallback');
    const edge = (pressed) => source === 'Fn'
      ? h.fnListener({ state: pressed ? 'pressed' : 'released' })
      : h.shortcutListener({ state: pressed ? 'Pressed' : 'Released' });
    edge(true);
    h.repeatArmed = false;
    h.clock.advance(100);
    edge(false);
    h.clock.advance(200);
    edge(true);
    await waitUntil(() => h.actions.includes('repeat'));
    expect(h.actions).toEqual(['press', 'cancel', 'repeat']);
    expect(h.bindings).toHaveLength(1);
    expect(h.repeated).toEqual([h.bindings[0]]);
    expect(h.repeated[0]).toBe(h.bindings[0]);
    await controller.dispose();
  });
}

// Keep: a press that ends hands-free recording is a first tap too, with a binding of its own and the limits of the press that
// starts one. `continues` is one press that bounced, and `stops` a second press that came too late and records.
test.each([
  [100, 129, 'continues'], [100, 130, 'repeats'], [100, 131, 'repeats'], [100, 140, 'repeats'], [100, 179, 'repeats'],
  [100, 180, 'repeats'], [100, 181, 'repeats'], [299, 329, 'repeats'], [300, 329, 'continues'], [300, 330, 'repeats'],
  [301, 331, 'continues'], [301, 380, 'continues'], [301, 381, 'stops'], [100, 499, 'repeats'], [100, 500, 'repeats'], [100, 501, 'stops']
])('a finishing press released at %d ms and pressed again at %d ms %s', async (releaseAt, secondPressAt, outcome) => {
  for (const source of ['Fn', 'Control+Windows', 'Global', 'Fallback']) {
    // The toggle ignores how long a press is held.
    if (source === 'Fallback' && releaseAt > 300) continue;
    for (const late of [false, true]) {
      const h = createHarness({ nativeAvailable: source === 'Fallback' ? false : undefined, repeatArmed: true, readStepMs: 0.1 });
      const controller = createHotkeyController(h.options);
      await controller.start();
      await controller.configure(source === 'Fallback' ? 'Control+Windows' : source, 'Fallback');
      const edge = await doubleTap(h, { secondPressAt: 1_000, source });
      const wait = late ? h.clock.elapse : h.clock.advance;
      edge(true);
      wait(releaseAt);
      edge(false);
      wait(secondPressAt - releaseAt);
      edge(true);
      for (let i = 0; i < 5; i += 1) await Promise.resolve();
      const expected = { continues: ['press'], repeats: ['press', 'cancel', 'repeat'], stops: ['press', 'release', 'press'] }[outcome];
      expect(h.actions).toEqual(expected);
      expect(h.repeated).toEqual(outcome === 'repeats' ? [h.bindings[1]] : []);
      if (outcome === 'repeats') {
        // No timer of the first tap may act on what follows, not even one that was already due.
        const staged = h.staged.length;
        edge(true);
        edge(false);
        h.clock.advance(1_000);
        for (const stale of h.clock.callbacks) stale();
        expect(h.actions).toEqual(expected);
        expect(h.staged).toHaveLength(staged);
        expect(h.modes.at(-1)).toBe(false);
      }
      await controller.dispose();
    }
  }
});

// Keep: a tap that stops says so 30 ms after its last release and is over strictly after 500 ms, also on a clock that lags
// behind its timers. Both count from the first contact, and a press that turns out longer than a tap keeps the 80 ms.
test.each([[200, 230, 501], [300, 330, 501], [301, undefined, 381]])('a bounced finishing press that ends at %d ms closes at %p ms and stops at %d ms', async (endsAt, closesAt, stopsAt) => {
  const h = createHarness({ repeatArmed: true, timerSkewMs: 0.9 });
  const controller = createHotkeyController(h.options);
  await controller.start();
  await controller.configure('Fn');
  const edge = await doubleTap(h, { secondPressAt: 1_000 });
  h.clock.advance(150);
  edge(false);
  h.clock.advance(20);
  edge(true);
  h.clock.advance(endsAt - 170);
  edge(false);
  h.clock.advance(5_000);
  expect(h.actions).toEqual(['press', 'release']);
  const [closedAt] = h.staged;
  expect(h.staged).toHaveLength(closesAt ? 1 : 0);
  // The clock itself has to read the 30 ms, whatever the timer does.
  if (closesAt) expect(closedAt - 1_000).toBeGreaterThanOrEqual(closesAt);
  if (closesAt) expect(closedAt - 1_000).toBeLessThan(closesAt + 1);
  if (closesAt) expect(h.actionTimes.at(-1)).toBeGreaterThan(1_500);
  expect(Math.abs(h.actionTimes.at(-1) - 1_000 - stopsAt)).toBeLessThan(1);
  await controller.dispose();
});

// Keep: a timer that comes before its time closes nothing, so a contact that bounces after it finds the microphone open.
test.each([[29.5, 'continues'], [30, 'repeats']])('a finishing tap whose timer is early and that is pressed again after %d ms %s', async (gap, outcome) => {
  const h = createHarness({ repeatArmed: true, timerSkewMs: 0.9 });
  const controller = createHotkeyController(h.options);
  await controller.start();
  await controller.configure('Fn');
  const edge = await doubleTap(h, { secondPressAt: 1_000 });
  h.clock.advance(100);
  edge(false);
  h.clock.advance(gap);
  if (outcome === 'continues') expect(h.staged).toEqual([]);
  edge(true);
  for (let i = 0; i < 5; i += 1) await Promise.resolve();
  expect(h.actions).toEqual(outcome === 'repeats' ? ['press', 'cancel', 'repeat'] : ['press']);
  if (outcome === 'continues') {
    h.clock.advance(1_000);
    edge(false);
    h.clock.advance(81);
    expect(h.staged).toEqual([]);
    expect(h.actions).toEqual(['press', 'release']);
  }
  await controller.dispose();
});

// Keep: when the first tap's recording fails to start, the controller is idle again and the second
// press is a fresh first press, not a repeat.
test('a second press after a failed start begins a new recording', async () => {
  const starting = deferred();
  const h = createHarness({ repeatArmed: true, starting });
  const controller = createHotkeyController(h.options);
  await controller.start();
  await controller.configure('Fn');
  h.fnListener({ state: 'pressed' });
  starting.resolve(false);
  await waitUntil(() => h.actions.includes('cancel'));
  h.clock.advance(100);
  h.fnListener({ state: 'released' });
  h.clock.advance(200);
  h.fnListener({ state: 'pressed' });
  for (let i = 0; i < 5; i += 1) await Promise.resolve();
  expect(h.actions).toEqual(['press', 'cancel', 'press']);
  expect(controller.hasIntent()).toBe(true);
  await controller.dispose();
});

test('fallback toggle repeats on two presses within 500 ms and stops when farther apart', async () => {
  for (const [secondPressAt, expected] of [[300, ['press', 'cancel', 'repeat']], [600, ['press', 'release']]]) {
    const h = createHarness({ nativeAvailable: false, repeatArmed: true });
    const controller = createHotkeyController(h.options);
    await controller.start();
    expect(await controller.configure('Control+Windows', 'Fallback')).toBe('Fallback');
    await doubleTap(h, { secondPressAt, releaseAt: 50, source: 'Fallback' });
    h.clock.advance(501);
    expect(h.actions).toEqual(expected);
    expect(controller.hasIntent()).toBe(false);
    await controller.dispose();
  }
});

// Keep: a failed cancel never repeats and leaves the controller idle. A thrown error goes to
// onError; `false` means the caller already reported it.
test.each(['throws', 'returns false'])('a cancel that %s skips the repeat and leaves the controller idle', async (failure) => {
  const h = createHarness({ repeatArmed: true });
  const errors = [];
  h.options.onCancel = async () => {
    h.actions.push('cancel');
    if (failure === 'throws') throw new Error('cancel failed');
    return false;
  };
  h.options.onError = (error) => errors.push(error.message);
  const controller = createHotkeyController(h.options);
  await controller.start();
  await controller.configure('Fn');
  await doubleTap(h, { secondPressAt: 300 });
  await waitUntil(() => h.actions.includes('cancel'));
  for (let i = 0; i < 5; i += 1) await Promise.resolve();
  expect(h.actions).toEqual(['press', 'cancel']);
  expect(errors).toEqual(failure === 'throws' ? ['cancel failed'] : []);
  expect(controller.hasIntent()).toBe(false);
  await controller.dispose();
});

function createHarness(config = {}) {
  const harness = {
    actions: [],
    actionTimes: [],
    clock: createClock(config.timerSkewMs, config.readStepMs),
    modes: [],
    repeatArmed: config.repeatArmed ?? false,
    bindings: [],
    repeated: [],
    decided: [],
    /** When the microphone closes for a tap that may still become a repeat. */
    staged: [],
    fnEnabled: [],
    fnListener: undefined,
    shortcutListener: undefined,
    registrationStarted: false,
    unregistration: undefined,
    unlistened: 0,
    unregistered: [],
    options: undefined
  };
  harness.options = {
    clock: harness.clock,
    boundary: {
      async listenFn(listener) {
        harness.fnListener = listener;
        return () => { harness.unlistened += 1; };
      },
      async register(shortcut, listener) {
        harness.shortcutListener = listener;
        harness.registrationStarted = true;
        if (shortcut === config.failShortcut) throw new Error('conflict');
        if (config.registration) await config.registration.promise;
      },
      async setFnCaptureEnabled(enabled) {
        harness.fnEnabled.push(enabled);
        if (enabled && config.nativeEnable) await config.nativeEnable.promise;
        return config.nativeAvailable;
      },
      async unregister(shortcut) {
        harness.unregistered.push(shortcut);
        if (harness.unregistration) await harness.unregistration.promise;
      }
    },
    // Each armed press gets a fresh binding, so a test can tell which read a repeat received.
    bindRepeat: (pressedAt) => {
      if (!harness.repeatArmed) return undefined;
      const binding = { pressedAt };
      harness.bindings.push(binding);
      return binding;
    },
    onDecided: (binding) => { harness.decided.push(binding); },
    onStage: () => { harness.staged.push(harness.clock.now()); },
    onRepeatSettled: (binding) => { harness.actions.push('repeat'); harness.repeated.push(binding); },
    onCancel: () => { harness.actions.push('cancel'); harness.actionTimes.push(harness.clock.now()); },
    onHandsFreeChanged: (active) => harness.modes.push(active),
    onPress: () => {
      harness.actions.push('press');
      harness.actionTimes.push(harness.clock.now());
      if (harness.actions.filter((action) => action === 'press').length === 1 && config.starting) {
        return config.starting.promise;
      }
    },
    onRelease: () => { harness.actions.push('release'); harness.actionTimes.push(harness.clock.now()); }
  };
  return harness;
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((resolveValue, rejectValue) => { resolve = resolveValue; reject = rejectValue; });
  return { promise, resolve, reject };
}

// `readStepMs` moves the clock forward on every read after the first at one instant, as a real clock
// does between two reads, so code that reads it twice for one edge sees two different times.
function createClock(timerSkewMs = 0, readStepMs = 0) {
  let time = 0;
  let reads = 0;
  const setTime = (value) => { time = value; reads = 0; };
  const timers = new Set();
  const callbacks = [];
  return {
    callbacks,
    now: () => time + readStepMs * reads++,
    schedule(callback, delay) {
      const timer = { at: time + delay - timerSkewMs, callback };
      timers.add(timer);
      callbacks.push(callback);
      return () => timers.delete(timer);
    },
    elapse(duration) { setTime(time + duration); },
    advance(duration) {
      const target = time + duration;
      for (;;) {
        const next = [...timers].sort((a, b) => a.at - b.at)[0];
        if (!next || next.at > target) break;
        setTime(next.at);
        timers.delete(next);
        next.callback();
      }
      setTime(target);
    }
  };
}

async function waitUntil(predicate) {
  for (let attempt = 0; attempt < 20; attempt += 1) {
    if (predicate()) return;
    await Promise.resolve();
  }
  throw new Error('Condition was not met');
}

// Keep: cap completion consumes held repeats until a real release on every source.
for (const source of ['Fn', 'Control+Windows', 'Global', 'Fallback']) {
  test(`${source}: cap reset suppresses held repeats and release`, async () => {
    const h = createHarness({ nativeAvailable: source === 'Fallback' ? false : undefined });
    const controller = createHotkeyController(h.options);
    await controller.start();
    await controller.configure(source === 'Fallback' ? 'Control+Windows' : source, 'Fallback');
    const edge = pressed => ['Fn', 'Control+Windows'].includes(source)
      ? h.fnListener({ state: pressed ? 'pressed' : 'released' })
      : h.shortcutListener({ state: pressed ? 'Pressed' : 'Released' });
    edge(true);
    h.clock.advance(600_000);
    controller.reset(true);
    edge(true); edge(true);
    edge(false);
    h.clock.advance(1000);
    expect(h.actions).toEqual(['press']);
    edge(true);
    expect(h.actions).toEqual(['press', 'press']);
    await controller.dispose();
  });
}

// Keep: an armed tap of at most 300 ms repeats from 30 ms after its release. A longer press keeps the 80 ms debounce.
test.each([
  [100, 29, false], [100, 30, true], [100, 31, true], [100, 40, true], [100, 79, true], [100, 80, true], [100, 81, true],
  [299, 30, true], [300, 29, false], [300, 30, true], [300, 79, true], [300, 80, true],
  [301, 30, false], [301, 79, false], [301, 80, false]
])('an armed %d ms press and %d ms gap classify repeat from physical edges: %p', async (duration, gap, repeat) => {
  for (const source of ['Fn', 'Control+Windows', 'Global']) {
    for (const late of [false, true]) {
      const h = createHarness({ repeatArmed: true, readStepMs: 0.1 });
      const controller = createHotkeyController(h.options);
      await controller.start();
      await controller.configure(source);
      const clock = late ? { advance: h.clock.elapse } : h.clock;
      const edge = await doubleTap({ ...h, clock }, { releaseAt: duration, secondPressAt: duration + gap, source });
      const expected = repeat ? ['press', 'cancel', 'repeat']
        : duration > 300 && gap >= 80 ? ['press', 'release', 'press'] : ['press'];
      expect(h.actions).toEqual(expected);
      expect(controller.hasIntent()).toBe(!repeat);
      if (repeat) {
        // No timer of the first tap may act on what follows, not even one that was already due.
        edge(true);
        edge(false);
        edge(false);
        h.clock.advance(1000);
        edge(true);
        for (const stale of h.clock.callbacks.slice(0, 2)) stale();
        expect(h.actions).toEqual([...expected, 'press']);
        expect(h.decided).toEqual([]);
        h.clock.advance(301);
        edge(false);
        h.clock.advance(80);
        expect(h.actions).toEqual([...expected, 'press', 'release']);
      }
      await controller.dispose();
    }
  }
});

// Keep: a bounce belongs to the first press. The tap is measured from that press and the gap from the last release.
test.each([[300, true], [301, false]])('a bounced first tap that ends at %d ms repeats 30 ms later: %p', async (releaseAt, repeat) => {
  const h = createHarness({ repeatArmed: true });
  const controller = createHotkeyController(h.options);
  await controller.start();
  await controller.configure('Fn');
  const edge = await doubleTap(h, { releaseAt: 200, secondPressAt: 229 });
  h.clock.advance(releaseAt - 229);
  edge(false);
  h.clock.advance(30);
  edge(true);
  for (let i = 0; i < 5; i += 1) await Promise.resolve();
  expect(h.actions).toEqual(repeat ? ['press', 'cancel', 'repeat'] : ['press']);
  expect(h.bindings).toHaveLength(1);
  await controller.dispose();
});

// Keep: the toggle ignores how long a press is held, but a bounce of its release is not a second press.
test.each([[29, false], [30, true]])('Fallback: an armed press %d ms after the release repeats: %p', async (gap, repeat) => {
  const h = createHarness({ nativeAvailable: false, repeatArmed: true });
  const controller = createHotkeyController(h.options);
  await controller.start();
  await controller.configure('Control+Windows', 'Fallback');
  const edge = await doubleTap(h, { secondPressAt: 100 + gap, source: 'Fallback' });
  expect(h.actions).toEqual(repeat ? ['press', 'cancel', 'repeat'] : ['press']);
  if (!repeat) {
    edge(true);
    edge(false);
    h.clock.advance(400);
    edge(true);
    h.clock.advance(501);
    expect(h.actions).toEqual(['press', 'release']);
  }
  await controller.dispose();
});

// Keep: a bounce stays a bounce once the repeat window has closed, so it cannot stop and send the recording.
// The first press at least 30 ms after the last release still stops it, once no second one can follow. With repeat off,
// every press stops at once.
// The bounce itself decides an overdue first press, because its timer may be late.
test.each([
  [490, 500, true, false], [490, 501, true, false], [490, 519, true, false], [490, 520, true, true], [5000, 5029, true, false], [490, 501, false, true]
])('Fallback: released at %d ms and pressed at %d ms with repeat armed %p stops: %p', async (releaseAt, secondPressAt, repeatArmed, stops) => {
  for (const late of [false, true]) {
    const h = createHarness({ nativeAvailable: false, repeatArmed });
    const controller = createHotkeyController(h.options);
    await controller.start();
    await controller.configure('Control+Windows', 'Fallback');
    const clock = late ? { advance: h.clock.elapse } : h.clock;
    const edge = await doubleTap({ ...h, clock }, { releaseAt, secondPressAt, source: 'Fallback' });
    expect(h.actions).toEqual(stops && !repeatArmed ? ['press', 'release'] : ['press']);
    expect(h.bindings).toHaveLength(repeatArmed ? stops ? 2 : 1 : 0);
    if (!stops) {
      expect(controller.isHandsFree()).toBe(true);
      expect(h.decided).toEqual(secondPressAt > 500 ? h.bindings : []);
      edge(false);
      h.clock.advance(29);
      edge(true);
      expect(h.actions).toEqual(['press']);
      edge(false);
      h.clock.advance(30);
      edge(true);
      h.clock.advance(500);
      expect(h.actions).toEqual(['press']);
      h.clock.advance(1);
      expect(h.actions).toEqual(['press', 'release']);
      expect(h.decided).toEqual([h.bindings[0]]);
    }
    edge(false);
    h.clock.advance(1000);
    expect(h.actions).toEqual(['press', 'release']);
    await controller.dispose();
  }
});

// Keep: the toggle records on after its first release, so that release decides an overdue press if the timer is late.
test.each([[500, false], [501, true]])('Fallback: a release at %d ms finds the first press decided: %p', async (releaseAt, decided) => {
  const h = createHarness({ nativeAvailable: false, repeatArmed: true, readStepMs: 0.1 });
  const controller = createHotkeyController(h.options);
  await controller.start();
  await controller.configure('Control+Windows', 'Fallback');
  h.shortcutListener({ state: 'Pressed' });
  h.clock.elapse(releaseAt);
  h.shortcutListener({ state: 'Released' });
  expect(h.decided).toEqual(decided ? h.bindings : []);
  h.clock.advance(1000);
  expect(h.decided).toEqual(h.bindings);
  expect(h.actions).toEqual(['press']);
  await controller.dispose();
});

// Keep: the end of a gesture can bounce too, also when it settles while a later press is held.
for (const source of ['Fn', 'Control+Windows', 'Global', 'Fallback']) {
  test(`${source}: a bounce after the gesture starts nothing and the next press records`, async () => {
    for (const pressWhileSettling of [false, true]) {
      const h = createHarness({ nativeAvailable: source === 'Fallback' ? false : undefined, repeatArmed: true });
      const cancellation = deferred();
      h.options.onCancel = () => { h.actions.push('cancel'); return cancellation.promise; };
      const controller = createHotkeyController(h.options);
      await controller.start();
      await controller.configure(source === 'Fallback' ? 'Control+Windows' : source, 'Fallback');
      const edge = await doubleTap(h, { secondPressAt: 200, source });
      if (pressWhileSettling) {
        h.clock.advance(50);
        edge(false);
        h.clock.advance(50);
        edge(true);
      }
      cancellation.resolve();
      await waitUntil(() => h.actions.includes('repeat'));
      h.clock.advance(100);
      edge(true);
      edge(false);
      h.clock.advance(20);
      edge(false);
      h.clock.advance(9);
      edge(true);
      edge(true);
      h.clock.advance(100);
      expect(h.actions).toEqual(['press', 'cancel', 'repeat']);
      expect(controller.hasIntent()).toBe(false);
      edge(false);
      h.clock.advance(30);
      edge(true);
      expect(h.actions).toEqual(['press', 'cancel', 'repeat', 'press']);
      await controller.dispose();
    }
  });
}
