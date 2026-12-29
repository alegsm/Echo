import { expect, test } from 'bun:test';
import { createKeyController, initialKeyState, keyStates, trapDialogFocus, type KeyUse } from '../src/lib/ui/dashboard/panels/key-controller';
import { createProviderController, keyInvalid } from '../src/lib/ui/dashboard/panels/provider-controller';
import { createProviderCredentialsClient, type CredentialEntry } from '../src/lib/runtime/desktop/provider-credentials-client';
import { defaultSettings, keyAccount, providerOptions } from '../src/lib/core/settings';
import type { EchoSettings, ProviderId, ProviderKeyStatus } from '../src/lib/core/settings';
import type { DesktopPermissions, EchoSnapshot } from '../src/lib/core/types';
import { nativeKeys, speechModels } from './helpers/native-keys';

// Keep: directly imported key operations with a simulated credential boundary. Live Keychain and browser gates belong to the host harness.
async function providerHandlers(present = true, id: ProviderId = providerOptions[0].id) {
  const company = (Object.keys(speechModels) as (keyof typeof speechModels)[]).find(key => speechModels[key] === id)!;
  let settings: EchoSettings = { ...defaultSettings, providerKeySaved: { [keyAccount(id)]: present } };
  let presence: 'loading' | 'ready' | 'failed' = 'ready';
  let offline = false;
  let snapshotState: EchoSnapshot['state'] = 'idle';
  let platform: DesktopPermissions['platform'] = 'macos';
  let receive: ((event: { payload: any }) => void) | undefined;
  const calls: string[] = [];
  const failures = new Set<string>();
  const native = nativeKeys({
    items: present ? { [company]: 'saved-key' } : {}, settings: () => settings,
    commit(patch) { settings = { ...settings, ...patch }; },
    emit(name, payload) { if (name === 'echo-provider-credentials') receive?.({ payload }); }
  });
  const boundary = {
    async invoke<T>(command: string, args?: Record<string, unknown>) {
      if (command !== 'get_provider_credentials') calls.push(command.replace(/_provider_(credential|api_key)$|_provider$/, ''));
      return await native.invoke(command, args) as T;
    },
    async listen<T>(_name: string, listener: (event: { payload: T }) => void) {
      receive = listener;
      return () => { receive = undefined; };
    }
  };
  const ctx = {
    settings: () => settings, snapshot: () => ({ state: snapshotState }), permissions: () => ({ platform }) as DesktopPermissions,
    presenceStatus: () => presence,
    providerKeyPresence: () => Object.fromEntries(providerOptions.map(p => [p.id, settings.providerKeySaved?.[keyAccount(p.id)] === true])) as Record<ProviderId, boolean>,
    setActionError() {},
    async updateSettings(patch: Partial<EchoSettings>) {
      // Only the native side may change a status.
      if (patch.providerKeyStatuses) calls.push('status-write');
      return settings = { ...settings, ...patch };
    },
    async refreshProviderKeyPresence() { calls.push('refresh'); if (failures.has('refresh')) throw new Error('private native detail'); },
    runtime: () => offline ? undefined : {
      findProviderApiKey: async (providerId: ProviderId) =>
        (await boundary.invoke<{ outcome: any }>('find_provider_api_key', { providerId })).outcome,
      probeProviderKey: (request: { providerId: ProviderId }) => boundary.invoke<any>('probe_provider', { request })
    }
  };
  const keys = createKeyController(ctx, initialKeyState(), createProviderCredentialsClient(boundary));
  await keys.refresh();
  /** One mounted key editor. Its draft lives in its own input. */
  function mount(use: KeyUse = { kind: 'speech', id }) {
    const view = { value: '' };
    const release = keys.register({
      use, draft: () => view.value, clear() { view.value = ''; }, focus(part) { calls.push(`focus:${part}`); }
    });
    return { view, release };
  }
  const first = mount();
  const use: KeyUse = { kind: 'speech', id };
  return {
    keys, ctx, id, company, native, calls, use, mount, view: first.view, release: first.release,
    provider: createProviderController(ctx, keys.state.operation),
    message: () => keys.result()?.message, tone: () => keys.result()?.tone,
    status: () => settings.providerKeyStatuses?.[keyAccount(id)],
    commit(status: ProviderKeyStatus) { settings = { ...settings, providerKeyStatuses: { ...settings.providerKeyStatuses, [keyAccount(id)]: status } }; },
    async save(key: string) { first.view.value = key; keys.requestSave(); await keys.confirm(); },
    async remove() { keys.requestRemove(); await keys.confirm(); },
    receive(entry: Partial<CredentialEntry>) {
      const next = native.snapshot();
      next.sequence = (keys.state.snapshot?.sequence ?? 0) + 1;
      Object.assign(next.entries.find(e => e.provider === company)!, entry);
      receive!({ payload: next });
    },
    offline(value: boolean) { offline = value; },
    presence(value: typeof presence) { presence = value; },
    platform(value: DesktopPermissions['platform']) { platform = value; },
    recording(value: EchoSnapshot['state']) { snapshotState = value; keys.snapshotChanged(); },
    fail: (name: string) => failures.add(name)
  };
}
const drain = async () => { for (let i = 0; i < 40; i++) await Promise.resolve(); };

test('Check key probes an existing Keychain credential without writing or inspecting it', async () => {
  const h = await providerHandlers();
  await h.keys.check();
  expect(h.native.writes).toEqual([]);
  expect(h.calls).toEqual(['probe', 'refresh', 'focus:check']);
});

test('Save stores and clears a new draft offline, and only Check sends a request', async () => {
  const h = await providerHandlers(false);
  await h.save('  synthetic-input ');
  expect(h.calls).toEqual(['inspect', 'save', 'refresh', 'focus:check']);
  expect(h.view.value).toBe('');
  expect(h.native.store.get('groq')).toBe('synthetic-input');
  expect(h.native.requests).toEqual([]);
  expect(h.message()).toBe('Groq key saved. Select Check key to test it.');
  await h.keys.check();
  expect(h.native.requests).toHaveLength(1);
});

// Keep: only a rejected key warns. A missing, unreadable or unchecked key keeps the status Rust
// committed, and the message still says what to do.
test.each([
  { code: 'provider_credential_rejected', status: 'invalid', message: 'Key unavailable or rejected. Update it and try again.' },
  { code: 'credential_unavailable', status: undefined, message: 'Key unavailable or rejected. Update it and try again.' },
  { code: 'internal', status: undefined, message: 'Key check failed. Try again.' }
] as const)('failed checks show the native status, and replacement or success clears a rejection: $code', async ({ code, status, message }) => {
  const h = await providerHandlers();
  h.native.rejectSpeech(code);
  await h.keys.check();
  expect(h.message()).toBe(message);
  expect(h.tone()).toBe('error');
  expect(h.status()).toBe(status);
  expect(keyInvalid(h.ctx, h.id)).toBe(status === 'invalid');
  expect(h.keys.keyState(h.use)).toBe(status === 'invalid' ? 'invalid' : 'unchecked');
  expect(h.calls).not.toContain('status-write');
  h.native.rejectSpeech('provider_timeout');
  await h.keys.check();
  expect(h.status()).toBe(status);
  await h.save('synthetic-replacement');
  await drain();
  expect(h.status()).toBe('unchecked');
  h.native.heal();
  await h.keys.check();
  expect(h.status()).toBe('valid');
  expect(h.keys.keyState(h.use)).toBe('valid');
});

// Keep: every provider uses the same native selection, storage and check path.
for (const provider of providerOptions) test(`${provider.label} ${provider.model} selects, saves and checks its own credential`, async () => {
  const h = await providerHandlers(false, provider.id);
  await h.provider.selectProvider(provider.id);
  expect(h.ctx.settings().providerId).toBe(provider.id);
  await h.save('synthetic-input');
  await h.keys.check();
  expect(h.native.writes).toEqual([`create ${h.company}`]);
  expect(h.native.requests).toEqual([`speech ${provider.id} ${h.company}`]);
  expect(h.status()).toBe('valid');
  expect(h.calls).not.toContain('status-write');
});

test('the five key states come from saved metadata and newer native observations, and loading is none of them', async () => {
  const h = await providerHandlers(false);
  const label = () => keyStates[h.keys.keyState(h.use)];
  for (const [status, expected] of [['loading', 'Checking…'], ['failed', 'Unavailable']] as const) {
    h.presence(status);
    expect(label()).toBe(expected);
  }
  h.presence('ready');
  expect(label()).toBe('Missing');
  await h.ctx.updateSettings({ providerKeySaved: { [keyAccount(h.id)]: true } });
  for (const [status, expected] of [['unchecked', 'Saved · unchecked'], ['valid', 'Valid'], ['invalid', 'Invalid']] as const) {
    h.commit(status);
    expect(label()).toBe(expected);
  }
  h.commit('valid');
  for (const [presence, expected] of [['unavailable', 'Unavailable'], ['invalid', 'Invalid'], ['missing', 'Missing'], ['saved', 'Valid']] as const) {
    h.receive({ presence });
    expect(label()).toBe(expected);
  }
  // An older observation never replaces a newer one.
  h.keys.accept({ ...h.native.snapshot(), sequence: 0, entries: [] });
  expect(label()).toBe('Valid');
});

// Keep: confirmed deletion crosses the credential boundary and reconciles displayed presence.
test('Remove key requires confirmation, resets status, refreshes presence and returns focus', async () => {
  const h = await providerHandlers();
  await h.keys.confirm();
  expect(h.calls).toEqual([]);
  await h.keys.check();
  h.calls.length = 0;
  h.keys.requestRemove();
  expect(h.keys.state.dialog?.kind).toBe('remove');
  expect(h.calls).toEqual([]);
  expect(h.keys.saved(h.use)).toBe(true);
  await h.keys.confirm();
  expect(h.calls).toEqual(['inspect', 'remove', 'refresh', 'focus:key']);
  expect(h.native.store.size).toBe(0);
  expect(h.keys.saved(h.use)).toBe(false);
  expect(h.status()).toBe('unchecked');
  expect(h.message()).toBe('Groq key removed.');
  h.calls.length = 0;
  await h.remove();
  expect(h.calls).toEqual([]);
});

test('a failed removal keeps presence and reports a fixed retryable error', async () => {
  const h = await providerHandlers();
  h.native.fail('remove', 'busy');
  await h.remove();
  expect(h.keys.saved(h.use)).toBe(true);
  expect(h.message()).toBe('Key could not be removed. Try again.');
  expect(h.tone()).toBe('error');
  expect(keyInvalid(h.ctx, h.id)).toBe(false);
});

test('check feedback includes the success time or a sanitized retryable failure with its tone', async () => {
  const h = await providerHandlers();
  await h.keys.check();
  expect(h.message()).toMatch(/^Key works, checked at .+/);
  expect(h.tone()).toBe('success');
  h.native.rejectSpeech('internal');
  await h.keys.check();
  expect(h.message()).toBe('Key check failed. Try again.');
  expect(h.tone()).toBe('error');
});

// Keep: a refused request can mean a retired model, so it names the way out. It says nothing
// about the key and changes no destination.
test('a refused request keeps the key status and points to another Hosted model', async () => {
  const h = await providerHandlers(true, 'deepgram-nova-3');
  await h.ctx.updateSettings({ providerId: h.id });
  h.commit('valid');
  const before = structuredClone(h.ctx.settings());
  h.native.rejectSpeech('provider_failed');
  await h.keys.check();
  expect(h.message()).toBe('Key check failed. Try again. Choose another model in Transcription > Hosted models.');
  expect(h.ctx.settings()).toEqual(before);
  expect(h.native.requests).toHaveLength(1);
});

test('dialog Tab and Shift+Tab wrap on every press and leave Escape available', () => {
  let focused = 0, prevented = 0;
  const button = { focus() { focused++; } };
  for (const shiftKey of [false, false, true, true]) {
    trapDialogFocus({ key: 'Tab', shiftKey, preventDefault() { prevented++; },
      currentTarget: { ownerDocument: { activeElement: null }, querySelectorAll() { return [button]; } } } as unknown as KeyboardEvent);
  }
  trapDialogFocus({ key: 'Escape', preventDefault() { throw new Error('Escape blocked'); } } as unknown as KeyboardEvent);
  expect(focused).toBe(4);
  expect(prevented).toBe(4);
});

// Keep: deferred native boundaries expose ordering, stale results and serialized retries.
test('a replaced key is unchecked before any check and pending work is serialized', async () => {
  const h = await providerHandlers();
  h.commit('valid');
  const gate = h.native.gate('save');
  const saving = h.save('synthetic-input');
  await gate.entered;
  expect(h.keys.locked()).toBe(true);
  expect(h.provider.providerLocked()).toBe(true);
  await h.keys.check();
  await h.keys.find();
  h.keys.requestSave();
  h.keys.requestRemove();
  h.keys.requestCompare();
  expect(h.keys.state.dialog).toBeNull();
  gate.release();
  await saving;
  expect(h.status()).toBe('unchecked');
  expect(h.native.writes).toEqual(['replace groq']);
  expect(h.native.requests).toEqual([]);
  const probe = h.native.gate('probe');
  const checking = h.keys.check();
  await probe.entered;
  expect(h.keys.progress()).toBe('Checking key with Groq');
  await h.keys.check();
  probe.release();
  await checking;
  expect(h.native.requests).toHaveLength(1);
  expect(h.keys.locked()).toBe(false);
});

test('an editor that closed during a check discards both success and failure', async () => {
  for (const failed of [false, true]) {
    const h = await providerHandlers();
    const gate = h.native.gate('probe');
    const checking = h.keys.check();
    await gate.entered;
    h.release();
    const { providerId } = h.ctx.settings();
    if (failed) h.native.rejectSpeech('provider_credential_rejected');
    gate.release();
    await checking;
    expect(h.ctx.settings().providerId).toBe(providerId);
    expect(h.calls).not.toContain('status-write');
    expect(h.keys.result()).toBeUndefined();
    expect(h.keys.locked()).toBe(false);
  }
});

test('a stored key stays configured when its check is rejected', async () => {
  const h = await providerHandlers(false);
  await h.save('synthetic-input');
  h.native.rejectSpeech('provider_credential_rejected');
  await h.keys.check();
  expect(h.keys.saved(h.use)).toBe(true);
  expect(keyInvalid(h.ctx, h.id)).toBe(true);
});

test('a save the store refuses says so, sends nothing and allows a retry', async () => {
  const h = await providerHandlers(false);
  h.native.fail('inspect', 'io_failed');
  await h.save('synthetic-input');
  expect(h.native.writes).toEqual([]);
  // Nothing was submitted, so the pasted key is still there to retry.
  expect(h.view.value).toBe('synthetic-input');
  expect(h.message()).toBe('Echo couldn’t read the Groq key. Check access to Keychain and try again.');
  expect(h.keys.keyState(h.use)).toBe('unavailable');
  h.native.heal();
  await h.save('synthetic-input');
  expect(h.tone()).toBe('success');
  expect(h.native.requests).toEqual([]);
});

test('a remount cannot start another check until the old native probe settles', async () => {
  const h = await providerHandlers();
  const gate = h.native.gate('probe');
  const first = h.keys.check();
  await gate.entered;
  h.release();
  h.mount();
  expect(h.keys.progress()).toBe('Checking key with Groq');
  const duplicate = h.keys.check();
  await drain();
  expect(h.native.requests).toHaveLength(1);
  gate.release();
  await Promise.all([first, duplicate]);
  await h.keys.check();
  expect(h.tone()).toBe('success');
});

// Keep: remounting changes local message ownership, not the credential operation.
test.each([false, true])('a check settling after a remount persists its status, failed: %s', async (failed) => {
  const h = await providerHandlers();
  h.commit(failed ? 'unchecked' : 'invalid');
  const gate = h.native.gate('probe');
  const checking = h.keys.check();
  await gate.entered;
  h.release();
  h.mount();
  if (failed) h.native.rejectSpeech('provider_credential_rejected');
  gate.release();
  await checking;
  expect(h.status()).toBe(failed ? 'invalid' : 'valid');
  expect(h.keys.result()).toBeUndefined();
  expect(h.keys.locked()).toBe(false);
});

test('a later native transcription success clears a previous credential warning', async () => {
  const h = await providerHandlers();
  h.native.rejectSpeech('provider_credential_rejected');
  await h.keys.check();
  expect(keyInvalid(h.ctx, h.id)).toBe(true);
  h.commit('valid');
  expect(keyInvalid(h.ctx, h.id)).toBe(false);
});

// Keep: cancellation and confirmed removal share one focus restoration path.
test('closing Remove key without confirmation restores focus without deleting', async () => {
  const h = await providerHandlers();
  h.keys.requestRemove();
  await h.keys.dismiss();
  await h.keys.confirm();
  expect(h.calls).toEqual(['focus:key']);
});

// Keep: consent is renewed per draft and cancellation preserves the unsaved key.
test('drafts wait for acknowledgement, cancel cleanly and require it again', async () => {
  const h = await providerHandlers(false);
  h.view.value = 'synthetic-input';
  h.keys.requestSave();
  expect(h.calls).toEqual([]);
  expect(h.keys.locked()).toBe(true);
  h.keys.requestSave();
  await h.keys.dismiss();
  expect(h.view.value).toBe('synthetic-input');
  expect(h.status()).toBeUndefined();
  expect(h.calls).toEqual(['focus:key']);
  h.keys.requestSave();
  await h.keys.confirm();
  expect(h.native.writes).toEqual(['create groq']);
  h.calls.length = 0;
  h.view.value = 'synthetic-replacement';
  h.keys.requestSave();
  expect(h.keys.state.dialog?.kind).toBe('replace');
  expect(h.calls).toEqual([]);
});

test.each(['save', 'remove'] as const)('unmounting, recording or a key change invalidates a pending %s question', async (question) => {
  for (const change of ['unmount', 'recording', 'key']) {
    const h = await providerHandlers();
    h.view.value = 'synthetic-input';
    if (question === 'save') h.keys.requestSave();
    else h.keys.requestRemove();
    expect(h.keys.state.dialog).not.toBeNull();
    if (change === 'unmount') h.release();
    if (change === 'recording') h.recording('recording');
    if (change === 'key') h.native.rotate('groq', 'another-key');
    await h.keys.confirm();
    h.recording('idle');
    await h.keys.confirm();
    expect(h.view.value).toBe('');
    expect(h.calls).toEqual([]);
    expect(h.keys.locked()).toBeFalse();
  }
});

// Keep: Find saved key crosses the simulated native search; only an explicit request reaches it.
test('Find saved key searches the selected provider, resets a stale warning and moves focus to Check key', async () => {
  const h = await providerHandlers(false);
  h.commit('invalid');
  h.native.store.set('groq', 'found-key');
  await h.keys.find();
  expect(h.calls).toEqual(['find', 'refresh', 'focus:check']);
  expect(h.status()).toBe('unchecked');
  expect(h.keys.saved(h.use)).toBe(true);
  expect(h.message()).toBe('Found your saved Groq key. Select Check key to test it.');
  expect(h.tone()).toBe('success');
  expect(h.keys.locked()).toBe(false);
  h.calls.length = 0;
  await h.keys.find();
  expect(h.calls).toEqual([]);
});

for (const platform of ['macos', 'windows'] as const) {
  const store = platform === 'windows' ? 'Credential Manager' : 'Keychain';
  test.each([
    { outcome: 'not_found', message: `No saved Groq key in ${store}. Paste your key and select Save key.`, tone: undefined, calls: [] },
    { outcome: 'invalid', message: `The saved Groq key in ${store} can't be used. Paste your key and select Save key.`, tone: 'error', calls: [] },
    { outcome: 'unavailable', message: platform === 'windows' ? 'Credential Manager could not be read. Try again.'
      : 'Keychain access was denied or unavailable. Select Find saved key again and choose Allow.', tone: 'error', calls: [] },
    { outcome: 'already_saved', message: '', tone: undefined, calls: ['refresh'] },
    { outcome: 'save_failed', message: 'Key found, but Echo could not save that. Try again.', tone: 'error', calls: [] }
  ] as const)(`${platform} search $outcome reports its copy and tone and keeps focus on Find saved key`, async ({ outcome, message, tone, calls }) => {
    const h = await providerHandlers(false);
    h.platform(platform);
    h.commit('invalid');
    h.native.fail('find', outcome);
    await h.keys.find();
    expect(h.calls).toEqual(['find', ...calls, 'focus:find']);
    expect(h.message()).toBe(message);
    expect(h.tone()).toBe(tone);
    expect(h.status()).toBe('invalid');
    expect(h.keys.locked()).toBe(false);
  });
}

// Keep: one provider lock serializes search with Check key, Remove key and recording.
test('Find saved key holds the provider lock and is unavailable while busy, recording or configured', async () => {
  const h = await providerHandlers(false);
  const gate = h.native.gate('find');
  const finding = h.keys.find();
  await gate.entered;
  expect(h.provider.providerLocked()).toBe(true);
  expect(h.keys.progress()).toBe('Looking in Keychain');
  await h.keys.find();
  await h.keys.check();
  h.keys.requestRemove();
  expect(h.calls).toEqual(['find']);
  gate.release(); await finding;
  for (const state of ['recording', 'transcribing'] as const) {
    h.recording(state); h.calls.length = 0;
    await h.keys.find();
    expect(h.calls).toEqual([]);
  }
  h.recording('idle');
  h.view.value = 'synthetic-input';
  h.keys.requestSave();
  await h.keys.find();
  expect(h.calls).toEqual([]);
  const configured = await providerHandlers(true);
  await configured.keys.find();
  expect(configured.calls).toEqual([]);
});

test('an editor closed during Find saved key discards its message and focus', async () => {
  const h = await providerHandlers(false);
  h.commit('invalid');
  h.native.store.set('groq', 'found-key');
  const gate = h.native.gate('find');
  const finding = h.keys.find();
  await gate.entered;
  h.release();
  h.mount();
  gate.release(); await finding;
  expect(h.keys.result()).toBeUndefined();
  expect(h.calls.some((call) => call.startsWith('focus:'))).toBe(false);
  // Adoption committed the marker and its status, whatever the dashboard shows now.
  expect(h.status()).toBe('unchecked');
  expect(h.calls).toContain('refresh');
  expect(h.keys.locked()).toBe(false);
});

// Keep: only a committed-marker failure may say a key was found; every rejection uses neutral copy.
test.each(['window_not_authorized', 'runtime unavailable'])('a search rejection (%s) reports neutral failure copy', async (cause) => {
  const h = await providerHandlers(false);
  h.commit('invalid');
  if (cause === 'runtime unavailable') h.offline(true);
  else h.ctx.runtime = () => ({ findProviderApiKey: async () => { throw cause; }, probeProviderKey: async () => { throw cause; } });
  await h.keys.find();
  expect(h.calls).toEqual(['refresh', 'focus:find']);
  expect(h.message()).toBe('Saved key search failed. Try again.');
  expect(h.tone()).toBe('error');
  expect(h.status()).toBe('invalid');
  expect(h.keys.locked()).toBe(false);
});

// Keep: the marker is committed once the search reports found, so follow-up failures keep the found result.
test('a failed refresh after found keeps the found copy', async () => {
  const h = await providerHandlers(false);
  h.native.store.set('groq', 'found-key');
  h.fail('refresh');
  await h.keys.find();
  expect(h.message()).toBe('Found your saved Groq key. Select Check key to test it.');
  expect(h.tone()).toBe('success');
  expect(h.status()).toBe('unchecked');
  expect(h.keys.locked()).toBe(false);
});

test('a check without a saved key, or with an unsaved one pasted, explains itself without sending anything', async () => {
  const h = await providerHandlers(false);
  await h.keys.check();
  expect(h.message()).toBe('Save a key or choose Find saved key before you check it.');
  const pasted = await providerHandlers();
  pasted.view.value = 'synthetic-input';
  await pasted.keys.check();
  expect(pasted.message()).toBe('Save the key you pasted or clear it before you check.');
  expect([...h.calls, ...pasted.calls]).toEqual([]);
  expect(pasted.view.value).toBe('synthetic-input');
});
