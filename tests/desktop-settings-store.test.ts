// @ts-nocheck
import { expect, test } from 'bun:test';
import { createNativeSettingsStore } from '../src/lib/runtime/desktop/native-settings-store';
import { createNativeStorageClient } from '../src/lib/runtime/desktop/native-storage-client';
import { defaultSettings } from '../src/lib/core/settings';

test('settings store subscribes before read and rejects a stale startup snapshot', async () => {
  const firstRead = deferred();
  const reads = [firstRead.promise, Promise.resolve(envelope(3, 'es'))];
  const harness = createHarness({ reads });
  const store = createNativeSettingsStore(harness.client);
  const seen = [];
  store.subscribe((settings) => seen.push(settings.language));
  const starting = store.start();
  await waitFor(() => harness.listener !== undefined);
  await waitFor(() => harness.readIndex === 1);
  harness.listener({ revision: 3, changedFields: ['language'] });
  await waitFor(() => seen[0] === 'es');
  firstRead.resolve(envelope(2, 'en'));
  await starting;

  expect(seen).toEqual(['es']);
  expect(store.get()?.language).toBe('es');
});

test('revision conflict reloads committed settings before returning the error', async () => {
  const conflict = 'settings revision conflict: expected 4, actual 5';
  const harness = createHarness({
    reads: [Promise.resolve(envelope(4, 'en')), Promise.resolve(envelope(5, 'fr'))],
    update: async () => { throw conflict; }
  });
  const store = createNativeSettingsStore(harness.client);
  await store.start();
  await expect(store.update({ language: 'de' })).rejects.toBe(conflict);
  expect(store.get()?.language).toBe('fr');
});

test.each([['voiceIsolation', 'Invalid voice isolation setting.'], ['scribeKeepFillers', 'Invalid model setting.'],
  ['deepgramShareAudio', 'Invalid model setting.']])('missing %s defaults off, and malformed IPC values cannot enable it', async (key, message) => {
  const read = value => createNativeStorageClient({
    async invoke() { return { revision: 7, settings: { ...defaultSettings, [key]: value } }; }
  }).getSettings();
  expect((await read(undefined)).settings[key]).toBe(false);
  for (const malformed of [null, 'false', 1]) {
    await expect(read(malformed)).rejects.toMatchObject({ message });
  }
});

// Keep: switches reach native storage as plain booleans and read back from the committed row.
test.each([['recopyOnDoubleTap', true], ['voiceIsolation', false], ['recordingSounds', false],
  ['scribeKeepFillers', false], ['deepgramShareAudio', false]])('%s round-trips through the native settings client', async (key, initial) => {
  let revision = 1;
  let settings = { ...defaultSettings };
  const patches = [];
  const store = createNativeSettingsStore(createNativeStorageClient({
    async invoke(command, args) {
      if (command === 'get_persisted_settings') return { revision, settings };
      if (command !== 'update_persisted_settings') throw new Error(`Unexpected native command: ${command}`);
      patches.push(args.patch);
      const previous = { revision, settings };
      settings = { ...settings, ...args.patch };
      revision += 1;
      return { cleanupStatus: 'not_required', previous, current: { revision, settings }, changedFields: [key] };
    },
    listen: async () => () => {}
  }));
  await store.start();
  expect(store.get()[key]).toBe(initial);
  await store.update({ [key]: !initial });
  expect(patches).toEqual([{ [key]: !initial }]);
  expect(store.get()[key]).toBe(!initial);
  expect(await store.reload()).toMatchObject({ [key]: !initial });
});

// Keep: a screen may only say Live when native stored Live, so an unknown mode is refused, not guessed.
test('a Scribe mode is regular unless native says live, and round-trips as its name', async () => {
  let revision = 1, settings = { ...defaultSettings, scribeMode: undefined };
  const patches = [];
  const client = createNativeStorageClient({ async invoke(command, args) {
    if (command === 'get_persisted_settings') return { revision, settings };
    patches.push(args.patch);
    const previous = { revision, settings };
    settings = { ...settings, ...args.patch };
    return { cleanupStatus: 'complete', previous, current: { revision: ++revision, settings }, changedFields: ['scribeMode'] };
  } });
  expect(defaultSettings.scribeMode).toBe('regular');
  expect((await client.getSettings()).settings.scribeMode).toBe('regular');
  expect((await client.updateSettings(1, { scribeMode: 'live' })).current.settings.scribeMode).toBe('live');
  expect((await client.getSettings()).settings.scribeMode).toBe('live');
  expect(patches).toEqual([{ scribeMode: 'live' }]);
  for (const malformed of [null, 'Live', '', true]) {
    settings.scribeMode = malformed;
    await expect(client.getSettings()).rejects.toMatchObject({ message: 'Invalid model setting.' });
  }
});

function createHarness(options) {
  const harness = { listener: undefined, readIndex: 0, unlistenCalls: 0 };
  harness.client = {
    async listenSettings(listener) {
      harness.listener = listener;
      return () => { harness.unlistenCalls += 1; };
    },
    async getSettings() {
      return options.reads[harness.readIndex++];
    },
    updateSettings: options.update ?? (async (_revision, patch) => ({
      current: envelope(2, patch.language), previous: envelope(1, 'en'), changedFields: ['language']
    }))
  };
  return harness;
}

function envelope(revision, language) {
  return {
    revision,
    settings: {
      pushToTalkShortcut: 'Fn', providerId: 'groq-whisper-turbo', language,
      pasteAfterTranscription: true, restoreClipboard: true,
      debugLoggingEnabled: false
    }
  };
}

function deferred() {
  let resolve;
  const promise = new Promise((resolveValue) => { resolve = resolveValue; });
  return { promise, resolve };
}

async function waitFor(predicate) {
  for (let attempt = 0; attempt < 20; attempt += 1) {
    if (predicate()) return;
    await Promise.resolve();
  }
  throw new Error('Condition was not met');
}

test('a late Local commit response cannot return a superseded source to the dashboard', async () => {
  const late = deferred();
  const hosted = revision => ({ revision, settings: { ...defaultSettings, transcriptionSource: 'hosted' } });
  const harness = createHarness({ reads: [hosted(1), hosted(3)], update: () => late.promise });
  const store = createNativeSettingsStore(harness.client);
  await store.start();
  const saving = store.update({ transcriptionSource: 'local' });
  await store.reload();
  late.resolve({ current: { revision: 2, settings: { ...defaultSettings, transcriptionSource: 'local' } } });
  expect((await saving).transcriptionSource).toBe('hosted');
  store.dispose();
});

test('only native storage may resolve a legacy source, missing or damaged IPC evidence fails closed', async () => {
  for (const transcriptionSource of [null, undefined, 'fallback']) {
    const client = createNativeStorageClient({
      async invoke() { return { revision: 3, settings: { ...defaultSettings, transcriptionSource } }; }
    });
    await expect(client.getSettings()).rejects.toThrow('Transcription source unavailable');
  }
});

test('a confirmed destination cannot rebase onto a later settings revision', async () => {
  const local = revision => ({ revision, settings: { ...defaultSettings, transcriptionSource: 'local' } });
  const writes = [];
  const harness = createHarness({ reads: [local(4), local(5), local(5)], update: async (...args) => {
    writes.push(args);
    throw new Error('stale consent reached storage');
  } });
  const store = createNativeSettingsStore(harness.client);
  await store.start();
  const revision = store.getRevision();
  await store.reload();
  await expect(store.update({ transcriptionSource: 'hosted' }, {
    revision, consent: { revision, from: 'local', fromLocalModel: defaultSettings.localModel, to: 'hosted', providerId: defaultSettings.providerId,
      keySaved: false, discardRetries: true }
  })).rejects.toThrow('Destination changed');
  expect(writes).toEqual([]);
  expect(store.getRevision()).toBe(5);
  store.dispose();
});

test('Apple settings preserve the exact locale and refuse damaged model evidence', async () => {
  const read = fields => createNativeStorageClient({
    async invoke() { return { revision: 3, settings: { ...defaultSettings, transcriptionSource: 'local', ...fields } }; }
  }).getSettings();
  const apple = { localModel: 'apple-speech', appleSpeechLocale: 'en-US', languageMode: 'fixed', language: 'fr' };
  expect((await read(apple)).settings).toMatchObject(apple);
  for (const fields of [{ localModel: 'unknown' }, { localModel: 'apple-speech' },
    { ...apple, appleSpeechLocale: ' en-US' }, { ...apple, localModel: undefined }]) {
    await expect(read(fields)).rejects.toThrow();
  }
});

test('a failed publication reloads the committed Q8 destination and ignores late replies', async () => {
  const q8 = 'parakeet-v3-q8-0';
  let settings = { ...defaultSettings, transcriptionSource: 'local', appleSpeechLocale: null };
  let revision = 1;
  const store = createNativeSettingsStore(createNativeStorageClient({
    async invoke(command, args) {
      if (command === 'get_persisted_settings') return { revision, settings };
      expect(command).toBe('update_persisted_settings');
      settings = { ...settings, ...args.patch };
      revision++;
      throw 'publish_failed';
    },
    listen: async () => () => {}
  }));
  await store.start();
  const consent = { revision, from: 'local', fromLocalModel: settings.localModel, to: 'local', toLocalModel: q8, discardRetries: true };
  await expect(store.update({ localModel: q8 }, { revision, consent })).rejects.toBe('publish_failed');
  expect(store.get()?.localModel).toBe(q8);
  expect(store.getRevision()).toBe(2);
  revision = 1;
  settings = defaultSettings;
  expect((await store.reload()).localModel).toBe(q8);
  store.dispose();
});

test('microphone input uses the displayed revision, round-trips opaque keys and sends null on reset', async () => {
  const id = 'a'.repeat(64);
  let current = { revision: 4, settings: defaultSettings };
  const writes = [];
  const store = createNativeSettingsStore(createNativeStorageClient({
    listen: async () => () => {},
    async invoke(command, args) {
      if (command === 'get_persisted_settings') return current;
      writes.push(args);
      const previous = current;
      current = { revision: previous.revision + 1, settings: { ...previous.settings, ...args.patch } };
      return { previous, current, changedFields: ['microphoneInput'] };
    }
  }));
  await store.start();
  await store.update({ microphoneInput: id }, { revision: 4 });
  expect((await store.reload()).microphoneInput).toBe(id);
  await expect(store.update({ microphoneInput: undefined }, { revision: 4 })).rejects.toThrow();
  await store.update({ microphoneInput: undefined }, { revision: 5 });
  expect(store.get().microphoneInput).toBeUndefined();
  expect(writes).toEqual([
    { expectedRevision: 4, patch: { microphoneInput: id } },
    { expectedRevision: 5, patch: { microphoneInput: null } }
  ]);
  for (const malformed of [id.toUpperCase(), 'label', 1, {}]) {
    current = { revision: 7, settings: { ...defaultSettings, microphoneInput: malformed } };
    await expect(store.reload()).rejects.toThrow('Invalid microphone input');
  }
});

test('legacy recording sound defaults and strict volume and switch values', async () => {
  const read = (recordingSounds, recordingSoundVolume) => createNativeStorageClient({
    async invoke() { return { revision: 1, settings: { ...defaultSettings, recordingSounds, recordingSoundVolume } }; }
  }).getSettings();
  expect((await read()).settings).toMatchObject({ recordingSounds: false, recordingSoundVolume: 50 });
  for (const invalid of [null, 'false', 0]) await expect(read(invalid, 0)).rejects.toThrow();
  for (const invalid of [null, '50', -1, 101, 0.1, NaN]) await expect(read(true, invalid)).rejects.toThrow();
});

// Keep: the renderer clears a fallback with an explicit null, and native null reads back as unset.
test('hosted fallback round-trips each choice and sends null when it is cleared', async () => {
  let current = { revision: 1, settings: { ...defaultSettings, hostedFallback: null } };
  const patches = [];
  const store = createNativeSettingsStore(createNativeStorageClient({
    listen: async () => () => {},
    async invoke(command, args) {
      if (command === 'get_persisted_settings') return current;
      patches.push(args.patch);
      const previous = current;
      current = { revision: previous.revision + 1, settings: { ...previous.settings, ...args.patch } };
      return { previous, current, changedFields: ['hostedFallback'] };
    }
  }));
  await store.start();
  expect(store.get().hostedFallback).toBeUndefined();
  const choices = [{ model: 'parakeet-v3-q4-k-m' }, { model: 'parakeet-v3-q8-0' },
    { model: 'apple-speech', locale: 'en-GB' }];
  for (const hostedFallback of choices) {
    await store.update({ hostedFallback });
    expect((await store.reload()).hostedFallback).toEqual(hostedFallback);
  }
  await store.update({ providerId: 'deepgram-nova-3' });
  await store.update({ hostedFallback: undefined });
  expect(store.get().hostedFallback).toBeUndefined();
  expect(patches).toEqual([...choices.map(hostedFallback => ({ hostedFallback })),
    { providerId: 'deepgram-nova-3' }, { hostedFallback: null }]);
});

test('a hosted fallback native storage cannot have written is refused', async () => {
  const read = hostedFallback => createNativeStorageClient({
    async invoke() { return { revision: 3, settings: { ...defaultSettings, hostedFallback } }; }
  }).getSettings();
  for (const valid of [{ model: 'parakeet-v3-q4-k-m' }, { model: 'parakeet-v3-q8-0' }, { model: 'apple-speech', locale: 'en-US' }]) {
    expect((await read(valid)).settings.hostedFallback).toEqual(valid);
  }
  for (const hostedFallback of [false, 'parakeet-v3-q4-k-m', [], ['parakeet-v3-q4-k-m'], {}, { model: 'parakeet-v3' },
    { model: null }, { locale: 'en-US' }, { model: 'parakeet-v3-q4-k-m', locale: 'en-US' },
    { model: 'parakeet-v3-q8-0', locale: null }, { model: 'parakeet-v3-q4-k-m', source: 'local' },
    { model: 'apple-speech' }, { model: 'apple-speech', locale: null }, { model: 'apple-speech', locale: ' en-US' },
    { model: 'apple-speech', locale: 'en_US' }, { model: 'apple-speech', locale: `en${'-abcdefgh'.repeat(15)}` }]) {
    await expect(read(hostedFallback)).rejects.toThrow();
  }
});
