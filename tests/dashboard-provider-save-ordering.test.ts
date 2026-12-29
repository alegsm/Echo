import { expect, test } from 'bun:test';
import { defaultSettings, type EchoSettings, type ProviderId } from '../src/lib/core/settings';
import { createDesktopRuntime } from '../src/lib/runtime/desktop/desktop-runtime';
import type { NativeCaptureBoundary } from '../src/lib/runtime/desktop/native-capture-client';
import { createProviderCredentialsClient } from '../src/lib/runtime/desktop/provider-credentials-client';
import { createDashboardController, initialDashboardState } from '../src/lib/ui/dashboard/dashboard-controller';
import { createKeyController, initialKeyState } from '../src/lib/ui/dashboard/panels/key-controller';
import { createLanguagesController, type LanguagesState } from '../src/lib/ui/dashboard/panels/languages-controller';
import { keyInvalid } from '../src/lib/ui/dashboard/panels/provider-controller';
import { nativeKeys } from './helpers/native-keys';

const id = 'groq-whisper-turbo';
function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
}
async function drain() { for (let i = 0; i < 100; i++) await Promise.resolve(); }

// Keep: real controllers and runtime, with only native IO replaced. No OS store is opened.
function harness(providerId: ProviderId = id) {
  let settings: EchoSettings = { ...structuredClone(defaultSettings), providerId };
  let revision = 0, conflicts = 0;
  const listeners = new Map<string, Set<(event: { payload: unknown }) => void>>();
  const send = (name: string, payload: unknown) => listeners.get(name)?.forEach(listener => listener({ payload }));
  const initial = deferred<void>();
  let holdInitial = false;
  let reloadError = false;
  let updateAttempts = 0;
  let barrier: { command: string; phase: 'before' | 'after'; remaining: number; entered: ReturnType<typeof deferred<void>>; release: ReturnType<typeof deferred<void>> } | undefined;
  async function pause(command: string, phase: 'before' | 'after') {
    const gate = barrier;
    if (!gate || gate.command !== command || gate.phase !== phase || --gate.remaining !== 0) return;
    barrier = undefined;
    gate.entered.resolve();
    await gate.release.promise;
  }
  // The settings event stays manual, so a test decides when it arrives.
  const native = nativeKeys({ settings: () => settings, emit: send,
    commit(patch) { settings = { ...settings, ...patch }; revision++; } });
  function emit() { send('echo-settings-committed', { revision, changedFields: ['providerKeySaved'] }); }
  async function invoke(command: string, args?: Record<string, unknown>): Promise<unknown> {
    if (native.handles(command)) return native.invoke(command, args);
    if (command === 'get_persisted_settings') { if (holdInitial) await initial.promise; if (reloadError) throw 'settings storage unavailable'; return { revision, settings: structuredClone(settings) }; }
    if (command === 'get_desktop_runtime_snapshot') return { sequence: 0, snapshot: { mode: 'desktop', state: 'idle', activeProviderId: id, activeShortcut: 'Fn' } };
    if (command === 'update_persisted_settings') {
      updateAttempts++;
      if (Object.keys(args!.patch as object).some((key) => key.startsWith('providerKey'))) throw 'invalid args `patch`: unknown field `providerKeyStatuses`';
      if (args?.expectedRevision !== revision) { conflicts++; throw `settings revision conflict: expected ${args?.expectedRevision}, actual ${revision}`; }
      const previous = { revision, settings: structuredClone(settings) };
      const patch = args.patch as Partial<EchoSettings>;
      settings = { ...settings, ...patch };
      revision++;
      return { previous, current: { revision, settings: structuredClone(settings) }, changedFields: Object.keys(patch), cleanupStatus: 'complete' };
    }
    return undefined;
  }
  const boundary: NativeCaptureBoundary = {
    invoke: async <T>(command: string, args?: Record<string, unknown>) => {
      await pause(command, 'before');
      try { return await invoke(command, args) as T; }
      finally { await pause(command, 'after'); }
    },
    listen: async <T>(name: string, listener: (event: { payload: T }) => void) => {
      const receive = listener as (event: { payload: unknown }) => void;
      const set = listeners.get(name) ?? new Set();
      listeners.set(name, set.add(receive));
      return () => { set.delete(receive); };
    }
  };
  const runtime = createDesktopRuntime({ boundary, hotkeyOwner: false, syncDiagnostics: async () => {},
    hotkeyBoundary: { listenFn: async () => () => {}, register: async () => {}, unregister: async () => {}, setFnCaptureEnabled: async () => false } });
  const state = initialDashboardState({ tab: 'settings' });
  const dashboard = createDashboardController(state, { tick: async () => {}, focusPermissions() {} });
  const keys = createKeyController(dashboard.context, initialKeyState(), createProviderCredentialsClient(boundary));
  const view = { value: '' };
  keys.register({ use: { kind: 'speech', id: providerId }, draft: () => view.value, clear() { view.value = ''; }, focus() {} });
  return { runtime, state, dashboard, keys, native, view, emit,
    async start() {
      const unmount = dashboard.mount(() => runtime);
      await runtime.getSettings(); await keys.refresh(); await drain();
      return unmount;
    },
    async save(key: string) { view.value = key; keys.requestSave(); await keys.confirm(); },
    tone: () => keys.result()?.tone, message: () => keys.result()?.message,
    counts: () => ({ saves: native.writes.length, probes: native.requests.length, conflicts }),
    updateAttempts: () => updateAttempts,
    failReloads() { reloadError = true; },
    holdInitial() { holdInitial = true; }, releaseInitial() { holdInitial = false; initial.resolve(); },
    externalWrite() { settings.languageMode = 'fixed'; settings.language = 'de'; revision++; },
    hold(command: string, phase: 'before' | 'after', occurrence = 1) {
      const entered = deferred<void>(), release = deferred<void>();
      barrier = { command, phase, remaining: occurrence, entered, release };
      return { entered: entered.promise, release: () => release.resolve() };
    } };
}

test('an acknowledged save completes before its settings event, and each check is its own request', async () => {
  const h = harness();
  const unmount = await h.start();
  try {
    await h.save('<redacted>');
    expect({ ...h.counts(), tone: h.tone() }).toEqual({ saves: 1, probes: 0, conflicts: 0, tone: 'success' });
    await h.keys.check();
    expect({ ...h.counts(), tone: h.tone() }).toEqual({ saves: 1, probes: 1, conflicts: 0, tone: 'success' });
    await h.keys.check();
    expect({ ...h.counts(), tone: h.tone() }).toEqual({ saves: 1, probes: 2, conflicts: 0, tone: 'success' });
  } finally { unmount(); await h.runtime.dispose(); }
});

// Keep: Scribe v3 keeps the key, marker and status saved under the Scribe v2 account. Checking
// sends the v3 model, never the account name.
test('a Scribe v3 save, check and removal use the account Scribe v2 saved', async () => {
  const v3 = 'elevenlabs-scribe-v3', account = 'elevenlabs-scribe-v2';
  const h = harness(v3);
  const unmount = await h.start();
  try {
    await h.save('synthetic v3 key');
    await h.keys.check(); await drain();
    expect(h.native.requests).toEqual([`speech ${v3} elevenlabs`]);
    expect(h.state.settings.providerKeyStatuses).toEqual({ [account]: 'valid' });
    expect(h.state.settings.providerKeySaved?.[account]).toBe(true);
    expect([id, v3].map((model) => h.state.providerKeyPresence[model as ProviderId])).toEqual([false, true]);
    h.native.rejectSpeech('provider_credential_rejected');
    await h.keys.check(); await drain();
    expect([keyInvalid(h.dashboard.context, id), keyInvalid(h.dashboard.context, v3)]).toEqual([false, true]);
    h.keys.requestRemove();
    await h.keys.confirm();
    h.emit(); await drain();
    expect(h.state.providerKeyPresence[v3]).toBe(false);
    expect(h.state.settings.providerKeySaved?.[account]).toBe(false);
    expect(h.state.settings.providerKeyStatuses).toEqual({ [account]: 'unchecked' });
    expect(h.state.settings.providerId).toBe(v3);
  } finally { unmount(); await h.runtime.dispose(); }
});

test('late initial settings and key responses preserve a draft entered while loading', async () => {
  const h = harness(); h.holdInitial();
  const unmount = h.dashboard.mount(() => h.runtime);
  try {
    h.view.value = '<redacted>';
    h.releaseInitial();
    await h.runtime.getSettings(); await h.keys.refresh(); await drain();
    expect(h.view.value).toBe('<redacted>');
  } finally { unmount(); await h.runtime.dispose(); }
});

// Keep: native response gates exercise settings events at each success/error await.
for (const outcome of ['success', 'provider_credential_rejected', 'provider_timeout'] as const) {
  const stages: ['save' | 'check', string, number][] = [
    ['save', 'inspect_provider_credential', 1], ['save', 'save_provider_credential', 1], ['save', 'provider_api_key_presence', 1],
    ['check', 'probe_provider', 1], ['check', 'get_persisted_settings', 1], ['check', 'provider_api_key_presence', 1]
  ];
  for (const [action, command, occurrence] of stages) for (const phase of ['before', 'after'] as const) {
    for (const arrival of ['before', 'during', 'after'] as const) {
      test(`${outcome}: settings event ${arrival} ${action} ${command} #${occurrence} ${phase} response gate`, async () => {
        const h = harness(); const unmount = await h.start();
        try {
          if (outcome !== 'success') h.native.rejectSpeech(outcome);
          if (action === 'check') { await h.save('<redacted>'); await drain(); }
          const gate = h.hold(command, phase, occurrence);
          if (arrival === 'before') h.emit();
          const work = action === 'save' ? h.save('<redacted>') : h.keys.check();
          await gate.entered;
          if (arrival === 'during') { h.emit(); await drain(); }
          gate.release();
          if (arrival === 'after') { await Promise.resolve(); h.emit(); }
          await work; await drain();
          if (action === 'save') {
            expect(h.counts()).toEqual({ saves: 1, probes: 0, conflicts: 0 });
            expect(h.tone()).toBe('success');
            await h.keys.check(); await drain();
          }
          expect(h.counts()).toEqual({ saves: 1, probes: 1, conflicts: 0 });
          expect(h.updateAttempts()).toBe(0);
          expect(h.state.settings.providerKeySaved?.[id]).toBe(true);
          expect(h.state.settings.providerKeyStatuses?.[id]).toBe(outcome === 'success' ? 'valid' : outcome === 'provider_timeout' ? 'unchecked' : 'invalid');
          expect(h.tone()).toBe(outcome === 'success' ? 'success' : 'error');
          expect(h.message()).not.toContain('private');
          expect(h.keys.state.operation.busy).toBe(false);
        } finally { unmount(); await h.runtime.dispose(); }
      });
    }
  }
}

// Keep: the replaced key was valid, so the status shown for its replacement must reset, and only
// a check can change it again.
test('a newer draft survives the old save, and the replacement stays unchecked through the real runtime', async () => {
  const h = harness(); const unmount = await h.start();
  try {
    await h.save('synthetic first key');
    await h.keys.check(); await drain();
    expect(h.state.settings.providerKeyStatuses?.[id]).toBe('valid');
    const gate = h.hold('save_provider_credential', 'after');
    const saving = h.save('synthetic second key'); await gate.entered;
    expect(h.view.value).toBe('');
    h.view.value = 'newer synthetic draft';
    h.emit(); await drain(); gate.release(); await saving; await drain();
    expect(h.view.value).toBe('newer synthetic draft');
    expect(h.native.store.get('groq')).toBe('synthetic second key');
    expect(h.state.settings.providerKeyStatuses?.[id]).toBe('unchecked');
    expect(h.counts()).toEqual({ saves: 2, probes: 1, conflicts: 0 });
  } finally { unmount(); await h.runtime.dispose(); }
});

test('confirmed removal shows the committed marker and status and preserves a newer draft', async () => {
  const h = harness(); const unmount = await h.start();
  try {
    await h.save('<redacted>'); await h.keys.check(); await drain();
    h.keys.requestRemove();
    const gate = h.hold('remove_provider_credential', 'after');
    const removing = h.keys.confirm(); await gate.entered;
    h.view.value = 'newer synthetic draft';
    h.emit(); gate.release(); await removing; await drain();
    expect(h.state.settings.providerKeySaved?.[id]).toBe(false);
    expect(h.state.settings.providerKeyStatuses?.[id]).toBe('unchecked');
    expect(h.state.providerKeyPresence[id]).toBe(false);
    expect(h.view.value).toBe('newer synthetic draft');
    expect(h.updateAttempts()).toBe(0);
  } finally { unmount(); await h.runtime.dispose(); }
});

// Keep: a removal the store did not confirm claims nothing and leaves Remove key for a retry.
test('an unconfirmed removal keeps the key, its status and the retry', async () => {
  const h = harness(); const unmount = await h.start();
  try {
    await h.save('<redacted>'); await h.keys.check(); await drain();
    h.native.fail('remove', 'unconfirmed');
    h.keys.requestRemove();
    await h.keys.confirm();
    const use = { kind: 'speech', id } as const;
    expect(h.state.providerKeyPresence[id]).toBe(true);
    expect(h.state.settings.providerKeyStatuses?.[id]).toBe('valid');
    expect(h.message()).toBe('Echo couldn’t confirm deletion of your Groq key. Check your system credential store.');
    expect(h.tone()).toBe('error');
    expect(h.keys.removable(use)).toBe(true);
    expect(h.keys.state.operation.busy).toBe(false);
    h.native.heal();
    h.keys.requestRemove();
    await h.keys.confirm();
    expect(h.native.store.size).toBe(0);
  } finally { unmount(); await h.runtime.dispose(); }
});

// Keep: the provider answered, so a failed settings reload cannot turn its answer around.
test.each([undefined, 'provider_credential_rejected'])('a failed reload after a check keeps the native result: %s', async (code) => {
  const h = harness(); const unmount = await h.start();
  try {
    await h.save('<redacted>'); await drain();
    if (code) h.native.rejectSpeech(code);
    const gate = h.hold('probe_provider', 'after');
    const checking = h.keys.check(); await gate.entered;
    h.failReloads();
    gate.release(); await checking;
    expect(h.tone()).toBe(code ? 'error' : 'success');
    expect(h.message()).toMatch(code ? /^Key unavailable or rejected\./ : /^Key works, checked at /);
  } finally { unmount(); await h.runtime.dispose(); }
});

// Keep: another window can commit between a check and its result.
test('a competing language commit survives one save and one probe', async () => {
  const h = harness(); const unmount = await h.start();
  try {
    await h.save('<redacted>');
    const gate = h.hold('probe_provider', 'before');
    const checking = h.keys.check(); await gate.entered;
    h.externalWrite();
    gate.release(); await checking; await drain();
    expect(h.counts()).toEqual({ saves: 1, probes: 1, conflicts: 0 });
    expect(h.updateAttempts()).toBe(0);
    expect(h.state.settings.language).toBe('de');
    expect(h.state.settings.providerKeyStatuses?.[id]).toBe('valid');
    expect(h.tone()).toBe('success');
  } finally { unmount(); await h.runtime.dispose(); }
});

test('a late initial settings response preserves the hotkey draft being edited', async () => {
  const h = harness(); h.holdInitial();
  const unmount = h.dashboard.mount(() => h.runtime);
  try {
    h.dashboard.context.setHotkeyDraft('Control+K');
    h.releaseInitial();
    await h.runtime.getSettings(); await drain();
    expect(h.dashboard.context.hotkeyDraft()).toBe('Control+K');
  } finally { unmount(); await h.runtime.dispose(); }
});

test('an unrelated settings write reports a revision conflict and a status patch is refused', async () => {
  const h = harness();
  try {
    await h.runtime.getSettings();
    h.externalWrite();
    await expect(h.runtime.updateSettings({ language: 'fr' })).rejects.toBe('settings revision conflict: expected 0, actual 1');
    for (const patch of [{ providerKeyStatuses: { [id]: 'unchecked' } }, { language: 'fr', providerKeyStatuses: { [id]: 'valid' } }] satisfies Partial<EchoSettings>[]) {
      const attempts = h.updateAttempts();
      await expect(h.runtime.updateSettings(patch)).rejects.toContain('unknown field');
      expect(h.updateAttempts()).toBe(attempts + 1);
    }
    const saved = await h.runtime.getSettings();
    expect(saved.language).toBe('de');
    expect(saved.providerKeyStatuses?.[id]).toBeUndefined();
    expect(h.counts().conflicts).toBe(1);
  } finally { await h.runtime.dispose(); }
});

test('Languages restores a competing Fixed selection without replaying the stale edit', async () => {
  const h = harness();
  const unmount = h.dashboard.mount(() => h.runtime);
  try {
    await h.runtime.getSettings();
    await drain();
    const state: LanguagesState = { saving: false };
    const languages = createLanguagesController(h.dashboard.context, state);
    const gate = h.hold('update_persisted_settings', 'before');
    const saving = languages.add('es');
    await gate.entered;
    h.externalWrite();
    gate.release();
    await saving;
    expect(h.updateAttempts()).toBe(1);
    expect(h.counts().conflicts).toBe(1);
    expect(h.state.settings).toMatchObject({ languageMode: 'fixed', language: 'de', favoriteLanguages: [] });
    expect(state.error).toContain('could not be saved');
    expect(h.state.settingsRevision).toBe(1);
  } finally { unmount(); await h.runtime.dispose(); }
});
