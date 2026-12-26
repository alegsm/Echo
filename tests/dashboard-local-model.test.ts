import { expect, test } from 'bun:test';
import type { HTMLButtonElement, HTMLInputElement, HTMLSelectElement } from 'happy-dom';
import type { ModelCatalog, ModelEnvelope, ModelStatus } from '../src/lib/runtime/desktop/local-model-client';
import { defaultSettings, keyAccount, providerOptions, savedKey as hasKey, selectedProvider, type EchoSettings, type LocalModel } from '../src/lib/core/settings';
import type { ProviderKeyDeletion } from '../src/lib/core/types';
import { clientHarness } from './helpers/mount-svelte';
import { companies, nativeKeys, speechModels } from './helpers/native-keys';

const q4 = 'parakeet-v3-q4-k-m';
const q8 = 'parakeet-v3-q8-0';
const catalog: ModelCatalog = {
  modelId: q4,
  bytes: 485425504, filename: 'parakeet-tdt-0.6b-v3-Q4_K_M.gguf',
  languages: ['Bulgarian', 'Croatian', 'Czech', 'Danish', 'Dutch', 'English', 'Estonian', 'Finnish', 'French', 'German', 'Greek', 'Hungarian', 'Italian', 'Latvian', 'Lithuanian', 'Maltese', 'Polish', 'Portuguese', 'Romanian', 'Russian', 'Slovak', 'Slovenian', 'Spanish', 'Swedish', 'Ukrainian'],
  source: 'https://huggingface.co/handy-computer/parakeet-tdt-0.6b-v3-gguf',
  revision: 'd8d8c32cb2017c57e5307767343e97870f8a7f53',
  sha256: 'b68557be1e3c40207fd7c4bd9d63f1d3316b963f15325bfb0cc16a8bb0ffd181',
  notice: 'NVIDIA nvidia/parakeet-tdt-0.6b-v3 converted by handy-computer',
  license: 'Attribution 4.0 International'
};

const catalogQ8: ModelCatalog = {
  ...catalog, modelId: q8, bytes: 739508576, filename: 'parakeet-tdt-0.6b-v3-Q8_0.gguf',
  sha256: '5859f77944efcd8eafa23a6350731960b2b55b2203df51f319665c807d802cc7'
};

function snapshotQ8(sequence: number, state: ModelStatus['state'], extra: Partial<ModelStatus> = {}): ModelEnvelope {
  return { ...snapshot(sequence, state, { totalBytes: catalogQ8.bytes, generation: 'q8-' + sequence, ...extra }), modelId: q8 };
}

function snapshot(sequence: number, state: ModelStatus['state'], extra: Partial<ModelStatus> = {}): ModelEnvelope {
  return { modelId: q4, sequence, engineAvailable: true, status: { state, totalBytes: catalog.bytes, downloadedBytes: 0, error: null,
    operationId: null, generation: String(sequence), ...extra } };
}

const getStatus = 'get_local_model_status';
const event = 'echo-local-model-status';
const initialReads: [string, unknown][] = [['plugin:event|listen', event], [getStatus, { modelId: q4 }], [getStatus, { modelId: q8 }]];
const engineEvent = 'echo-local-engine-status';
const appleEvent = 'echo-apple-speech-status';
const appleRead = 'get_apple_speech_status';
const install = 'install_apple_speech';
const cancel = 'cancel_apple_speech_install';
const languages = { 'en-GB': 'supported', 'en-US': 'installed', 'es-ES': 'downloading', 'fr-CA': 'unsupported' };
function inventory(sequence: number, extra: Record<string, unknown> = {}) {
  return { sequence, availability: 'available', generation: 'g' + sequence, revision: 1,
    locales: languages, operation: null, outcome: null, ...extra };
}
function installing(sequence: number, operationId: string, phase = 'installing') {
  return inventory(sequence, { generation: null, operation: { operationId, locale: 'en-GB', phase } });
}

async function mount(initial = snapshot(1, 'missing'), transcriptionSource: 'hosted' | 'local' = 'hosted', savedKey = false, localModel: LocalModel = q4,
  saved: Partial<EchoSettings> = {}) {
  const h = await clientHarness(new URL('../src/lib/ui/dashboard/DashboardApp.svelte', import.meta.url));
  const callbacks = new Map<number, (value: unknown) => void>();
  let callbackId = 0, modelListener = 0, stateListener = 0, stateSequence = 1;
  const calls: [string, unknown][] = [];
  const patches: unknown[] = [];
  const subscriptions: [string, string][] = [];
  let engineListener = 0, speechListener = 0;
  const permissionCalls: [string, unknown][] = [];
  let fitReads = 0;
  const granted = { status: 'granted', granted: true };
  const permissions = { platform: 'macos', microphone: { status: 'denied', granted: false },
    accessibility: granted, input_monitoring: granted };
  const speechCalls: [string, unknown][] = [];
  const writes: unknown[] = [];
  let speech: (command: string) => Promise<unknown> = async () =>
    inventory(1, { availability: 'unsupported', generation: null, locales: {} });
  const stops: unknown[] = [];
  let engineRead: Promise<unknown> | undefined;
  type Handler = (command: string) => Promise<ModelEnvelope>;
  const handlers: Record<ModelCatalog['modelId'], Handler> = {
    [q4]: async () => initial,
    [q8]: async () => snapshotQ8(1, 'missing')
  };
  const credentials: string[] = [];
  let rejectChange: boolean | 'apple_speech_unavailable' | 'engine_shutdown_failed' = false;
  const keyTargets: string[] = [];
  // Each deletion, with the destination that was committed when it reached the native side.
  const deletions: string[][] = [];
  let deletion: ProviderKeyDeletion | 'failed' = 'deleted';
  let barrier: Promise<void> | undefined;
  let revision = 1;
  let settingsListener = 0;
  const keyListeners = new Map<string, number>();
  let registration: Promise<void> | undefined;
  let settings: EchoSettings = { ...defaultSettings, transcriptionSource, localModel, languageMode: 'fixed', language: 'pt-BR', customPrompt: 'Preserve', ...saved };
  const settingsAfter = (patch: Partial<EchoSettings>) => ({ ...settings, ...patch });
  if (localModel === 'apple-speech') settings.appleSpeechLocale = 'en-US';
  if (savedKey) settings.providerKeySaved = { [keyAccount(selectedProvider(settings)!.id)]: true };
  // Every provider has an item in the store. The markers say which of them Echo knows about.
  const native = nativeKeys({
    items: Object.fromEntries(companies.map(company => [company, `${company}-key`])), settings: () => settings,
    commit(patch) {
      settings = { ...settings, ...patch };
      callbacks.get(settingsListener)?.({ payload: { revision: ++revision, changedFields: Object.keys(patch) } });
    },
    emit(name, payload) { callbacks.get(keyListeners.get(name)!)?.({ payload }); }
  });
  const desktop = { mode: 'desktop', state: 'idle', activeProviderId: settings.providerId, activeShortcut: 'Fn' };
  (h.window as any).__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: 'dashboard' } },
    transformCallback(callback: (value: unknown) => void) { callbacks.set(++callbackId, callback); return callbackId; },
    unregisterCallback(id: number) { callbacks.delete(id); },
    async invoke(command: string, args: any) {
      if (command.startsWith('plugin:event|')) {
        if ([event, engineEvent, appleEvent].includes(args.event)) subscriptions.push([command, args.event]);
        if (args.event === appleEvent) {
          speechCalls.push([command, args.event]);
          if (command.endsWith('|listen')) {
            speechListener = args.handler;
            await registration;
          }
        }
        if (args.event === 'echo-local-engine-status') engineListener = args.handler;
        if (args.event === 'echo-settings-committed') settingsListener = args.handler;
        if (args.event === 'echo-desktop-state') stateListener = args.handler;
        if (['echo-provider-credentials', 'echo-credentials-updated'].includes(args.event)) keyListeners.set(args.event, args.handler);
        if (args.event === event) {
          calls.push([command, args.event]);
          if (command.endsWith('|listen')) {
            modelListener = args.handler;
            await registration;
          }
        }
        return args.handler;
      }
      if (command.includes('apple_speech')) {
        speechCalls.push([command, args]);
        return speech(command);
      }
      if (command.includes('local_model')) {
        calls.push([command, args]);
        const modelId: ModelCatalog['modelId'] = args.modelId;
        const response = await handlers[modelId](command);
        return command === getStatus ? { catalog: modelId === q4 ? catalog : catalogQ8, ...response } : response;
      }
      // Reading the key metadata never reaches the store. Everything else here must be asked for.
      if (/provider|_key/.test(command) && command !== 'get_provider_credentials') credentials.push(command);
      if (native.handles(command)) {
        const target = command.startsWith('save_') || command.startsWith('remove_')
          ? speechModels[args.provider as keyof typeof speechModels] : args?.providerId ?? args?.request?.providerId;
        if (target) keyTargets.push(target);
        return native.invoke(command, args);
      }
      switch (command) {
        case 'plugin:window|is_maximized': return false;
        case 'get_desktop_runtime_snapshot': return { sequence: 1, snapshot: desktop };
        case 'get_polish_status': {
          const unavailable = { state: 'unavailable', installed: false, runtimeBytes: 35006808,
            downloadedBytes: 0, totalBytes: 0, errorCode: 'unsupported_platform' };
          return {
            ...unavailable, sequence: 0, hosted: null, generation: '00000000-0000-4000-8000-000000000000',
            operationId: null, operationModelId: null, activeModelId: null, selectedModelId: null, archiveBytes: 0,
            models: {
              onivo: { ...unavailable, modelBytes: 529289408, generation: '00000000-0000-4000-8000-000000000001' },
              s1: { ...unavailable, modelBytes: 484219808, generation: '00000000-0000-4000-8000-000000000002' }
            },
            selected: false, progress: null, modelBytes: 529289408, importLocation: null
          };
        }
        case 'get_local_engine_status': return engineRead ?? { sequence: 1, state: 'stopped', modelId: null, idleGeneration: null, footprintBytes: null };
        case 'stop_local_engine':
          stops.push(args);
          return { sequence: 4, state: 'stopped', modelId: null, idleGeneration: null, footprintBytes: null };
        case 'get_persisted_settings': return { revision, settings };
        case 'get_desktop_permissions': return permissions;
        case 'request_desktop_permission':
          permissionCalls.push([command, args]);
          return { ...permissions, microphone: granted };
        case 'get_phrasebook_fit':
          fitReads++;
          return { providerId: settings.providerId, saved: 3, sent: 2, promptCut: false };
        case 'get_launch_at_login_status': return { registered: false };
        case 'get_diagnostic_context': return { logFilePath: 'fixture' };
        case 'delete_provider_api_key':
          keyTargets.push(args.providerId);
          deletions.push([args.providerId, settings.transcriptionSource, settings.providerId]);
          await barrier;
          if (deletion === 'failed') throw new Error('private native detail');
          if (deletion === 'unconfirmed') return deletion;
          settings = { ...settings, providerKeySaved: { ...settings.providerKeySaved, [keyAccount(args.providerId)]: false } };
          revision++;
          return deletion;
        case 'list_persisted_history': return { records: [], totalCount: 0, revision: 1, cleanupStatus: 'complete' };
        case 'update_persisted_settings':
          writes.push(args);
          expect(args.expectedRevision).toBe(revision);
          if (settings.transcriptionSource === 'local' && args.patch.transcriptionSource === 'hosted') {
            const providerId = selectedProvider(settingsAfter(args.patch))!.id;
            expect(args.consent).toEqual({ revision, from: 'local', fromLocalModel: settings.localModel, to: 'hosted', providerId,
              ...(settings.localModel === 'apple-speech' && { fromAppleSpeechLocale: settings.appleSpeechLocale }),
              keySaved: hasKey(settings, providerId), discardRetries: true });
          } else if (settings.transcriptionSource === 'local' && args.patch.localModel) {
            expect(args.consent).toEqual({ revision, from: 'local', fromLocalModel: settings.localModel,
              to: 'local', toLocalModel: args.patch.localModel,
              ...(settings.localModel === 'apple-speech' && { fromAppleSpeechLocale: settings.appleSpeechLocale }),
              ...(args.patch.localModel === 'apple-speech' && { toAppleSpeechLocale: args.patch.appleSpeechLocale }),
              discardRetries: true });
          }
          await barrier;
          if (rejectChange === 'apple_speech_unavailable') throw rejectChange;
          if (rejectChange === true) throw new Error('private native detail');
          const previous = { revision, settings };
          patches.push(args.patch);
          settings = { ...settings, ...args.patch };
          if (['providerId', 'transcriptionSource', 'localModel'].some(field => field in args.patch)) delete settings.movedFromScribeV2;
          revision++;
          if (rejectChange === 'engine_shutdown_failed') throw rejectChange;
          return { previous, current: { revision, settings }, changedFields: Object.keys(args.patch) };
        default: throw new Error('Unavailable');
      }
    }
  };
  (h.window as any).__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
  async function settle() {
    h.settleEvents();
    for (let i = 0; i < 60; i++) await Promise.resolve();
    h.flush();
  }
  h.mount({ initialState: { providerPresenceKnown: true } });
  await settle();
  const cardSelector = (id: string) => `.local-model[data-model-id="${id}"]`;
  const control = (action: string, id: string = q4) => {
    if (action === 'hosted') return '[data-action="hosted"]';
    if (action === 'local' && h.target.querySelector('.sources')) return `.sources [data-model-id="${id}"]`;
    return `${cardSelector(id)} [data-action="${action}"]`;
  };
  const button = (action: string, id?: string) => h.target.querySelector<HTMLButtonElement>(control(action, id))!;
  async function click(selector: string) {
    const node = h.target.querySelector<HTMLButtonElement>(selector)!;
    node.focus(); node.click();
    await settle();
  }
  return { h, native, calls, subscriptions, patches, credentials, reject: (reject: boolean | 'apple_speech_unavailable' | 'engine_shutdown_failed') => { rejectChange = reject; }, button, click, settle,
    permissionCalls, speechCalls, writes, speech(next: typeof speech) { speech = next; },
    emit: async (payload: unknown) => { callbacks.get(speechListener)!({ payload }); await settle(); },
    draft: async (locale: string) => {
      const field = h.target.querySelector('#apple-language') as unknown as import('happy-dom').HTMLSelectElement;
      field.value = locale;
      field.dispatchEvent(new h.window.Event('change', { bubbles: true }));
      await settle();
    },
    card: () => h.target.querySelector('#apple-speech')!.textContent!,
    keyTargets, deletions, answerDeletion(next: typeof deletion) { deletion = next; }, read: () => settings, stops, fitReads: () => fitReads,
    holdEngineRead() {
      let release!: (value: unknown) => void;
      engineRead = new Promise(resolve => { release = resolve; });
      return release;
    },
    engine: async (payload: unknown) => { callbacks.get(engineListener)!({ payload }); await settle(); },
    hold() { let release!: () => void; barrier = new Promise<void>((resolve) => { release = resolve; }); return release; },
    state: async (state: string) => { callbacks.get(stateListener)!({ payload: { sequence: ++stateSequence, snapshot: { ...desktop, state } } }); await settle(); },
    holdRegistration() {
      let release!: () => void;
      registration = new Promise<void>((resolve) => { release = resolve; });
      return release;
    },
    externalSelection: async () => {
      settings = { ...settings, providerId: providerOptions[2].id, transcriptionSource: 'hosted' };
      callbacks.get(settingsListener)!({ payload: { revision: ++revision, changedFields: ['providerId', 'transcriptionSource'] } });
      await settle();
    },
    providers: () => click('nav [aria-label="Transcription"]'),
    local: async () => { await click('nav [aria-label="Transcription"]'); await click('[data-section="local"]'); },
    settings: () => click('nav [aria-label="Settings"]'),
    choose: (action: string, id?: string) => click(control(action, id)),
    receive: async (value: ModelEnvelope) => { callbacks.get(modelListener)!({ payload: value }); await settle(); },
    respond: (value: ModelEnvelope, id: ModelCatalog['modelId'] = q4) => { handlers[id] = async () => value; },
    intercept: (next: Handler, id: ModelCatalog['modelId'] = q4) => { handlers[id] = next; },
    focus: () => h.window.document.activeElement?.textContent?.trim(),
    text: (id: string = q4) => h.target.querySelector(cardSelector(id))!.textContent!
  };
}

test('Local keeps the failed saved-key removal in the status region after the dialog closes', async () => {
  const m = await mount(snapshot(1, 'installed'), 'local', true);
  try {
    await m.providers();
    await m.click('[data-section="hosted"]');
    await m.click('[aria-label="Manage key for Groq"]');
    await m.click('.remove-key');
    expect(m.h.target.querySelector('dialog[open] h3')?.textContent).toBe('Remove Groq key');
    m.native.fail('remove', 'busy');
    await m.click('dialog[open] button:last-child');
    expect(m.h.target.querySelector('dialog[open]')).toBeNull();
    expect(m.h.target.querySelector('.check-result[role="status"]')?.textContent).toBe('Key could not be removed. Try again.');
    expect(m.h.target.textContent).not.toContain('private native detail');
    expect(m.native.store.has('groq')).toBeTrue();
    expect(m.credentials.filter(command => command === 'remove_provider_credential')).toHaveLength(1);
    expect(m.h.target.querySelector('.provider-label')?.textContent).toBe('Local · Parakeet v3 Q4_K_M');
    expect(m.patches).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('keyless Settings loads only metadata and keeps Hosted and Setup available', async () => {
  const m = await mount();
  try {
    expect(m.calls).toEqual([]);
    await m.settings();
    expect(m.h.target.textContent).toContain('Finish setup to start transcribing');
    expect(m.h.target.textContent).toContain('Hosted');
    expect(m.calls).toEqual([]);
    expect(m.h.target.querySelector<HTMLSelectElement>('select#transcription-language')?.textContent).toContain('pt-BR');
    expect(m.h.target.querySelector('textarea')?.value).toBe('Preserve');
    await m.click('.providers-entry');
    expect(m.focus()).toBe('Transcription');
    await m.click('[data-section="local"]');
    expect(m.button('download').textContent).toBe('Download');
    for (const summary of m.h.target.querySelectorAll('.local-model summary')) {
      (summary as unknown as HTMLElement).focus();
      (summary as unknown as HTMLElement).click();
      await m.settle();
    }
    for (const item of [...catalog.languages, catalog.notice, catalog.license, catalog.source, catalog.revision,
      catalog.filename, catalog.sha256, '485.4 MB', 'Not installed', 'ignores prompt hints']) expect(m.text()).toContain(item);
    expect(m.calls).toEqual(initialReads);
    expect(m.patches).toEqual([]);
    await m.settings();
    await m.click('.setup-entry');
    expect(m.calls.at(-1)).toEqual(['plugin:event|unlisten', event]);
    expect(m.h.target.querySelector('.local-model')).toBeNull();
  } finally { await m.h.cleanup(); }
});

test('Q4 ignores foreign events and replies before applying progress, activation or confirmation', async () => {
  const m = await mount();
  const foreign: ModelEnvelope = { ...snapshot(90, 'installed', { totalBytes: 739508576 }), modelId: q8 };
  try {
    await m.local();
    await m.receive(foreign);
    await m.receive({ ...snapshot(89, 'installed'), catalog: { ...catalog, modelId: q8, bytes: 739508576 } });
    expect(!!m.button('local')).toBeFalse();
    expect(!!m.button('remove')).toBeFalse();
    m.respond(foreign);
    await m.choose('download');
    expect(!!m.button('local')).toBeFalse();
    await m.receive(snapshot(3, 'installed'));
    await m.choose('remove');
    await m.receive({ ...foreign, sequence: 91, status: snapshot(91, 'missing').status });
    await m.receive(snapshot(2, 'missing'));
    await m.click('dialog[open] [data-action="remove"]');
    expect(m.calls.at(-1)).toEqual(['remove_local_model', { modelId: q4, generation: '3' }]);
    m.respond(snapshot(4, 'installed'));
    await m.receive(snapshot(4, 'installed'));
    await m.choose('local');
    expect(m.patches).toEqual([{ transcriptionSource: 'local' }]);
  } finally { await m.h.cleanup(); }
});

test('Setup rejects crossed catalogs and waits for a matching read before activation', async () => {
  const m = await mount();
  try {
    const other: ModelCatalog = { ...catalog, modelId: q8, bytes: 739508576, filename: 'foreign.gguf' };
    m.intercept(async () => ({ ...snapshot(99, 'installed'), catalog: other }));
    await m.click('.first-launch .primary');
    expect(m.text()).not.toContain(other.filename);
    expect(m.button('local').disabled).toBeTrue();
    await m.receive(snapshot(4, 'installed'));
    expect(m.button('local').disabled).toBeTrue();
    m.intercept(async () => ({ ...snapshot(100, 'installed'), modelId: q8 }));
    await m.choose('read');
    expect(m.button('local').disabled).toBeTrue();
    m.respond(snapshot(2, 'missing'));
    await m.choose('read');
    expect(m.text()).toContain(catalog.filename);
    expect(m.button('local').disabled).toBeFalse();
    await m.receive(snapshot(5, 'missing'));
    expect(m.button('local').disabled).toBeTrue();
    expect(m.patches).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('a late read or command cannot undo progress and remount resumes observation without restarting work', async () => {
  const m = await mount();
  try {
    const active = snapshot(3, 'downloading', { operationId: 'job', downloadedBytes: 23 });
    let release!: (value: ModelEnvelope) => void;
    m.intercept(() => new Promise((resolve) => { release = resolve; }));
    await m.local();
    await m.receive(active);
    release(snapshot(1, 'missing'));
    await m.settle();
    expect(m.button('download')).toBeNull();
    expect(m.text()).toContain(catalog.filename);
    expect(m.h.target.querySelector('progress')?.getAttribute('value')).toBe('23');
    expect(m.h.target.querySelector('.phase[role="status"]')?.textContent).toBe('Downloading');
    expect(m.h.target.querySelectorAll('.progress [role="status"]')).toHaveLength(0);
    m.respond(active);
    await m.click('[data-section="hosted"]');
    await m.receive(snapshot(4, 'downloading', { operationId: 'job', downloadedBytes: 24 }));
    await m.click('[data-section="local"]');
    expect(m.h.target.querySelector('progress')?.getAttribute('value')).toBe('24');
    expect(m.calls).toEqual(initialReads);
    await m.click('nav [aria-label="History"]');
    await m.local();
    expect(m.calls.map(([name]) => name)).toEqual(['plugin:event|listen', getStatus, getStatus, 'plugin:event|unlisten', 'plugin:event|listen', getStatus, getStatus]);
    await m.receive(snapshot(2, 'missing'));
    await m.choose('cancel');
    expect(m.calls.at(-1)).toEqual(['cancel_local_model_download', { modelId: q4, operationId: 'job' }]);
    await m.receive(snapshot(4, 'missing'));
    m.intercept(() => new Promise((resolve) => { release = resolve; }));
    await m.choose('download');
    expect(m.calls.at(-1)).toEqual(['download_local_model', { modelId: q4 }]);
    await m.receive(snapshot(6, 'installed'));
    release(snapshot(5, 'downloading', { operationId: 'old' }));
    await m.settle();
    expect(m.text()).toContain('Installed and verified');
    expect(m.button('cancel')).toBeNull();
    expect(m.patches).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('recovery actions use the observed partial and never expose rejected native details', async () => {
  const m = await mount(snapshot(1, 'partial', { downloadedBytes: 30, error: 'network' }));
  try {
    await m.local();
    expect(m.button('download').textContent).toBe('Resume');
    expect(m.h.target.querySelector('.local-model [role="alert"]')?.textContent).toContain('connection');
    m.respond(snapshot(2, 'downloading', { downloadedBytes: 30, operationId: 'job' }));
    await m.choose('download');
    expect(m.focus()).toBe('Cancel download');
    await m.receive(snapshot(3, 'partial', { downloadedBytes: 33, error: 'space' }));
    expect(m.focus()).toBe('Resume');
    expect(m.text()).toContain('disk space');
    m.respond(snapshot(4, 'missing'));
    await m.choose('discard');
    expect(m.calls.at(-1)).toEqual(['discard_local_model_partial', { modelId: q4, generation: '3' }]);
    m.intercept(async () => { throw new Error('private native detail'); });
    await m.choose('download');
    expect(m.text()).not.toContain('private native detail');
    expect(m.h.target.querySelector('.local-model [role="alert"]')).not.toBeNull();
    expect(m.focus()).toBe('Download');
    await m.receive(snapshot(5, 'present_unverified'));
    m.respond(snapshot(6, 'verifying'));
    await m.choose('verify');
    expect(m.calls.at(-1)).toEqual(['verify_local_model', { modelId: q4 }]);
    expect(m.button('remove')).toBeNull();
    await m.receive(snapshot(7, 'invalid', { error: 'checksum' }));
    expect(m.button('remove')).not.toBeNull();
  } finally { await m.h.cleanup(); }
});

test('Remove traps focus, cancels on Escape and invalidates a stale confirmation', async () => {
  const m = await mount(snapshot(1, 'installed'));
  try {
    await m.local();
    const dialog = m.h.target.querySelector('dialog[aria-labelledby="remove-model-title-parakeet-v3-q4-k-m"]')!;
    const key = async (key: string, shiftKey = false) => {
      dialog.dispatchEvent(new m.h.window.KeyboardEvent('keydown', { key, shiftKey, bubbles: true, cancelable: true }));
      await m.settle();
    };
    await m.choose('remove');
    expect(m.focus()).toBe('Cancel');
    await key('Tab', true);
    expect(m.focus()).toBe('Remove model');
    await key('Tab');
    expect(m.focus()).toBe('Cancel');
    await key('Escape');
    expect(m.focus()).toBe('Remove');
    await m.choose('remove');
    await m.click('dialog[open] button');
    expect(m.focus()).toBe('Remove');
    await m.choose('remove');
    await m.receive(snapshot(2, 'installed'));
    expect(dialog.hasAttribute('open')).toBeFalse();
    expect(m.calls).toEqual(initialReads);
    await m.choose('remove');
    await m.state('recording');
    expect(dialog.hasAttribute('open')).toBeFalse();
    await m.state('idle');
    expect(m.calls).toEqual(initialReads);
    await m.choose('remove');
    m.intercept(async (command) => {
      if (command === 'remove_local_model') throw new Error('private lease detail');
      return snapshot(3, 'installed', { generation: '2' });
    });
    await m.click('dialog[open] [data-action="remove"]');
    expect(m.text()).toContain('dismiss its retry');
    expect(m.text()).not.toContain('private lease detail');
    await m.choose('remove');
    m.respond(snapshot(4, 'missing'));
    await m.click('dialog[open] [data-action="remove"]');
    expect(m.calls.at(-1)).toEqual(['remove_local_model', { modelId: q4, generation: '2' }]);
    expect(m.focus()).toBe('Download');
    expect(m.patches).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('unavailable storage leaves the Hosted language and prompt editable and retries only the status read', async () => {
  const m = await mount(snapshot(1, 'unavailable', { error: 'unsafe_path' }));
  try {
    await m.local();
    expect(m.text()).toContain('storage unavailable');
    expect(m.button('download')).toBeNull();
    m.respond(snapshot(2, 'missing'));
    await m.choose('read');
    expect(m.calls).toEqual([...initialReads, [getStatus, { modelId: q4 }]]);
    expect(m.button('download').textContent).toBe('Download');
    await m.settings();
    const language = m.h.target.querySelector<HTMLSelectElement>('select#transcription-language')!;
    language.value = 'es';
    language.dispatchEvent(new m.h.window.Event('change', { bubbles: true }));
    await m.settle();
    const prompt = m.h.target.querySelector('textarea')!;
    prompt.focus();
    prompt.value = 'Edited';
    prompt.dispatchEvent(new m.h.window.Event('input', { bubbles: true }));
    prompt.blur();
    await m.settle();
    expect(m.patches).toEqual([{ languageMode: 'fixed', language: 'es', favoriteLanguages: [], unlistedLanguage: 'pt-BR' }, { customPrompt: 'Edited' }]);
    await m.local();
    await m.settings();
    expect(m.h.target.querySelector<HTMLSelectElement>('select#transcription-language')?.value).toBe('es');
    expect(m.h.target.querySelector('textarea')?.value).toBe('Edited');
  } finally { await m.h.cleanup(); }
});

test('Setup only commits verified Local by explicit choice, preserving Hosted settings across refusals and switches', async () => {
  const m = await mount();
  try {
    await m.click('.first-launch .primary');
    for (const [index, state] of (['missing', 'invalid', 'present_unverified', 'verifying'] as const).entries()) {
      await m.receive(snapshot(index + 2, state));
      expect(m.button('local').disabled).toBeTrue();
    }
    await m.receive({ ...snapshot(10, 'installed'), engineAvailable: false });
    expect(m.button('local').disabled).toBeTrue();
    expect(m.text()).toContain('unavailable');
    const verified = snapshot(11, 'installed');
    m.respond(verified);
    await m.receive(verified);
    expect(m.button('local').disabled).toBeFalse();
    expect(m.patches).toEqual([]);
    m.reject(true);
    await m.choose('local');
    expect(m.button('hosted').getAttribute('aria-pressed')).toBe('true');
    expect(m.text()).toContain('couldn’t');
    expect(m.text()).not.toContain('private native detail');
    m.reject(false);
    m.credentials.length = 0;
    await m.choose('local');
    expect(m.credentials).toEqual([]);
    expect(m.h.target.querySelector('.local-model [role="alert"]')).toBeNull();
    expect(m.button('local').getAttribute('aria-pressed')).toBe('true');
    expect(m.button('remove')).toBeNull();
    expect(m.h.target.querySelector('#provider-key')).toBeNull();
    expect(m.text()).toContain('Replacements');
    await m.click('.first-launch .primary');
    expect(m.h.target.textContent).not.toContain('Finish setup');
    expect(m.h.target.querySelector('.provider-label')?.textContent).toBe('Local · Parakeet v3 Q4_K_M');
    await m.settings();
    await m.click('.setup-entry');
    await m.click('.first-launch .primary');
    await m.choose('hosted');
    await m.click('dialog[open] button:last-child');
    expect(m.h.target.querySelector('#provider-groq-whisper-turbo')?.getAttribute('aria-pressed')).toBe('true');
    await m.settings();
    expect(m.h.target.querySelector('textarea')?.value).toBe('Preserve');
    expect(m.patches).toEqual([{ transcriptionSource: 'local' }, { transcriptionSource: 'hosted' }]);
  } finally { await m.h.cleanup(); }
});

test('Local restart stays keyless with missing files or helper until the user switches', async () => {
  const m = await mount({ ...snapshot(1, 'missing'), engineAvailable: false }, 'local');
  try {
    expect(m.h.target.querySelector('.history-panel')).not.toBeNull();
    await m.local();
    expect(m.h.target.querySelector('.provider-label')?.textContent).toBe('Local · Parakeet v3 Q4_K_M');
    expect(m.text()).toContain('unavailable');
    expect(m.button('hosted')?.textContent).toBe('Switch to Hosted');
    expect(m.credentials).toEqual([]);
    expect(m.patches).toEqual([]);
    await m.click('[data-section="hosted"]');
    expect(m.h.target.querySelector('.use-model')).toBeNull();
    await m.settings();
    await m.click('.setup-entry');
    await m.click('.first-launch .primary');
    await m.choose('hosted');
    await m.click('dialog[open] button:last-child');
    expect(m.patches).toEqual([{ transcriptionSource: 'hosted' }]);
  } finally { await m.h.cleanup(); }
});

test('keyless Local can switch to Hosted before separately confirming removal of an invalid model', async () => {
  const m = await mount(snapshot(1, 'invalid', { error: 'checksum' }), 'local');
  try {
    await m.local();
    expect(m.button('hosted')?.textContent).toBe('Switch to Hosted');
    const warning = m.button('hosted').getAttribute('aria-describedby')!;
    expect(m.text()).not.toContain('Groq');
    expect(m.h.window.document.getElementById(warning)?.textContent).toContain('API key to transcribe');
    await m.state('recording');
    await m.choose('hosted');
    expect(m.patches).toEqual([]);
    await m.state('idle');
    m.reject(true);
    await m.choose('hosted');
    await m.click('dialog[open] button:last-child');
    expect(m.read().transcriptionSource).toBe('local');
    expect(m.button('remove')).toBeNull();
    expect(m.text()).toContain('couldn’t');
    expect(m.text()).not.toContain('private native detail');
    expect(m.focus()).toBe('Switch to Hosted');
    m.reject(false);
    const release = m.hold();
    await m.choose('hosted');
    await m.click('dialog[open] button:last-child');
    await m.choose('hosted');
    expect(m.button('remove')).toBeNull();
    expect(m.credentials).toEqual([]);
    release();
    await m.settle();
    expect(m.patches).toEqual([{ transcriptionSource: 'hosted' }]);
    expect(m.read()).toMatchObject({ providerId: defaultSettings.providerId, language: 'pt-BR', customPrompt: 'Preserve' });
    expect(m.h.target.querySelector('.destination')?.textContent).toContain('Key required');
    expect(m.button('hosted')).toBeNull();
    expect(m.focus()).toBe('Remove');
    await m.choose('remove');
    expect(m.focus()).toBe('Cancel');
    await m.click('dialog[open] button:first-child');
    expect(m.focus()).toBe('Remove');
    expect(m.calls.filter(([name]) => name !== getStatus)).toEqual([['plugin:event|listen', event]]);
    await m.choose('remove');
    m.respond(snapshot(2, 'missing'));
    await m.click('dialog[open] [data-action="remove"]');
    expect(m.calls.at(-1)).toEqual(['remove_local_model', { modelId: q4, generation: '1' }]);
    expect(m.focus()).toBe('Download');
    await m.click('[data-section="hosted"]');
    await m.click('.model-card.active [aria-label="Add key for Groq"]');
    expect(m.h.target.querySelector('.find-key')?.textContent).toContain('Find saved key');
    expect(m.credentials).toEqual(['provider_api_key_presence']);
  } finally { await m.h.cleanup(); }
});

test('Transcription browsing is passive and selection commits only a verified, supported model', async () => {
  const m = await mount(snapshot(1, 'present_unverified'), 'hosted', true);
  try {
    m.credentials.length = 0;
    await m.providers();
    expect(m.h.target.querySelectorAll('[data-section]')).toHaveLength(2);
    expect(m.h.target.textContent).toContain('1 key saved');
    await m.click('[data-section="hosted"]');
    expect(m.focus()).toBe('Hosted models');
    const cards = [...m.h.target.querySelectorAll('article')];
    expect(cards.map(card => card.querySelector('h3')?.textContent)).toEqual(['Whisper Large v3 Turbo', 'GPT-Transcribe', 'Scribe v3', 'Nova-3']);
    for (const [index, facts] of [
      ['Groq', 'custom prompt', '$0.04 per audio hour'], ['OpenAI', 'favorite languages', '$0.0045 per minute'],
      ['ElevenLabs', 'Phrasebook terms, favorite languages', '$0.20 per audio hour'], ['Deepgram', 'favorite languages', '$0.0052 per minute']
    ].entries()) {
      expect(cards[index].textContent).toContain(`Processed on ${facts[0]} servers`);
      for (const fact of facts) expect(cards[index].textContent).toContain(fact);
    }
    expect(m.h.target.textContent).toContain('US dollars, checked 2026-12-22');
    expect(m.h.target.textContent).not.toContain('Older models');
    await m.click('.overview');
    expect(m.focus()).toBe('Transcription');
    await m.click('[data-section="local"]');
    expect(m.focus()).toBe('Local models');
    expect(m.button('local')).toBeNull();
    await m.receive({ ...snapshot(2, 'installed'), engineAvailable: false });
    expect(m.button('local')).toBeNull();
    expect(m.calls).toEqual(initialReads);
    expect(m.credentials).toEqual([]);
    await m.receive(snapshot(3, 'installed'));
    await m.state('recording');
    await m.choose('local');
    await m.choose('remove');
    expect(m.h.target.querySelector('dialog[open]')).toBeNull();
    expect(m.patches).toEqual([]);
    await m.state('idle');
    await m.choose('local');
    expect(m.patches).toEqual([{ transcriptionSource: 'local' }]);
    expect(m.read()).toMatchObject({ language: 'pt-BR', customPrompt: 'Preserve', providerId: defaultSettings.providerId });
    expect(m.button('remove')).toBeNull();
    expect(m.button('hosted')?.textContent).toBe('Switch to Hosted');
    expect(m.focus()).toBe('Switch to Hosted');
    expect(m.button('hosted').hasAttribute('aria-describedby')).toBeFalse();
    expect(m.text()).not.toContain('Groq');
    // Every key editor, here and in a new window, shows saved metadata without reading a key.
    for (const visit of ['same window', 'new window']) {
      if (visit === 'new window') {
        await m.h.unmount();
        m.h.mount({ initialState: { providerPresenceKnown: true } });
        await m.settle();
        await m.providers();
      }
      await m.click('[data-section="hosted"]');
      for (const { id } of providerOptions) {
        await m.click(`#provider-${id} .manage`);
        expect(m.h.target.querySelector('.key-editor')).not.toBeNull();
      }
    }
    expect(m.credentials).toEqual([]);
    expect(m.native.reads).toEqual([]);
    expect(m.native.requests).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('Local can adopt, check, replace and remove another model’s key before explicitly switching in one commit', async () => {
  const m = await mount(snapshot(1, 'installed'), 'local', true);
  try {
    const { id } = providerOptions[1];
    await m.providers();
    await m.click('[data-section="hosted"]');
    expect(m.h.target.querySelector('.catalog-note')?.textContent)
      .toContain('OpenAI, Deepgram and ElevenLabs Scribe v3 also receive your favorite languages');
    await m.click('[aria-label="Add key for OpenAI"]');
    expect(m.credentials).toEqual([]);
    await m.click('.find-key');
    await m.click('.check-key');
    expect(m.keyTargets).toEqual([id, id]);
    const field = m.h.target.querySelector<HTMLInputElement>('input[type="password"]')!;
    field.value = '<redacted>';
    field.dispatchEvent(new m.h.window.Event('input', { bubbles: true }));
    await m.settle();
    await m.click('.save-key');
    expect(m.keyTargets).toHaveLength(2);
    expect(m.h.target.querySelector('dialog[open]')?.textContent).toContain('Replace OpenAI key');
    await m.click('dialog[open] button:first-child');
    // Leaving the editor clears the key that was typed there.
    await m.click('[aria-label="Manage key for Groq"]');
    expect(field.value).toBe('');
    expect(m.h.target.querySelector('input')?.value).toBe('');
    await m.click('[aria-label="Manage key for OpenAI"]');
    const next = m.h.target.querySelector<HTMLInputElement>('input[type="password"]')!;
    expect(next.value).toBe('');
    next.value = '<redacted>';
    next.dispatchEvent(new m.h.window.Event('input', { bubbles: true }));
    await m.settle();
    await m.click('.save-key');
    await m.click('dialog[open] button:last-child');
    expect(m.keyTargets).toEqual([id, id, id]);
    await m.click('.check-key');
    expect(m.keyTargets).toEqual([id, id, id, id]);
    expect(m.h.window.document.activeElement?.matches('.check-key')).toBeTrue();
    await m.click('.remove-key');
    expect(m.focus()).toBe('Cancel');
    await m.click('dialog[open] button:last-child');
    expect(m.read().providerKeySaved?.[id]).toBeFalse();
    m.native.store.set('openai', 'another-key');
    await m.click('.find-key');
    expect(m.keyTargets).toEqual(Array(6).fill(id));
    expect(m.read()).toMatchObject({ transcriptionSource: 'local', providerId: defaultSettings.providerId });
    expect(m.credentials).not.toContain('provider_api_key_presence');
    const use = '#provider-' + id + ' .use-model';
    await m.state('recording');
    await m.click(use);
    expect(m.read().transcriptionSource).toBe('local');
    await m.state('idle');
    await m.click(use);
    expect(m.h.target.querySelector('dialog[open]')?.textContent).toContain('favorite languages');
    await m.click('dialog[open] button:first-child');
    expect(m.h.window.document.activeElement?.matches(use)).toBeTrue();
    expect(m.read().transcriptionSource).toBe('local');
    m.reject(true);
    await m.click(use);
    await m.click('dialog[open] button:last-child');
    expect(m.h.target.textContent).not.toContain('private native detail');
    expect(m.h.target.querySelector('.provider-label')?.textContent).toBe('Local · Parakeet v3 Q4_K_M');
    m.reject(false);
    const release = m.hold();
    await m.click(use);
    await m.click('dialog[open] button:last-child');
    await m.click('nav [aria-label="History"]');
    await m.providers();
    await m.click('[data-section="hosted"]');
    await m.click(use);
    expect(m.h.target.querySelector('.provider-label')?.textContent).toBe('Local · Parakeet v3 Q4_K_M');
    release(); await m.settle();
    expect(m.patches.filter((patch: any) => patch.providerId || patch.transcriptionSource))
      .toEqual([{ providerId: id, transcriptionSource: 'hosted' }]);
    expect(m.h.target.querySelector('.provider-label')?.textContent).toBe('OpenAI');
  } finally { await m.h.cleanup(); }
});

const scribeAccount = 'elevenlabs-scribe-v2', v3 = 'elevenlabs-scribe-v3';
type Mounted = Awaited<ReturnType<typeof mount>>;
const card = (id: string) => `#provider-${id}`;
/** The regions above the page, by accessible name. */
function notices(m: Mounted) {
  return [...m.h.target.querySelectorAll('.model-notices section')].map(node =>
    m.h.window.document.getElementById(node.getAttribute('aria-labelledby')!)!.textContent);
}
function notice(m: Mounted, name: string) {
  const heading = [...m.h.target.querySelectorAll('.model-notices h2')].find(node => node.textContent === name)!;
  return heading.closest('section')!;
}
async function press(m: Mounted, name: string, label: string) {
  const button = [...notice(m, name).querySelectorAll('button')].find(node => node.textContent === label)!;
  button.focus(); button.click();
  await m.settle();
  return button;
}
const outcomes = (m: Mounted) => [...m.h.target.querySelectorAll('.model-notices [role="status"]')]
  .map(node => node.textContent).filter(Boolean);

test('a saved ElevenLabs key counts once and its removal frees the lock for the next card', async () => {
  const m = await mount(snapshot(1, 'installed'), 'hosted', false, q4, { providerId: v3,
    providerKeySaved: { [scribeAccount]: true, 'mistral-voxtral-3': true }, providerKeyStatuses: { [scribeAccount]: 'invalid' } });
  const hosted = () => m.h.target.querySelector('[data-section="hosted"]')?.textContent;
  try {
    await m.providers();
    expect(hosted()).toContain('4 models');
    expect(hosted()).toContain('1 key saved');
    await m.click('[data-section="hosted"]');
    expect(m.h.target.querySelector('.destination')?.textContent).toContain('ElevenLabs Scribe v3');
    expect(m.h.target.querySelectorAll('article')).toHaveLength(4);
    m.credentials.length = 0;
    expect(m.h.target.querySelector(`${card(v3)} .warning`)?.textContent).toContain('Key needs attention');
    await m.click(`${card(v3)} .manage`);
    await m.click('.remove-key');
    await m.click('dialog[open] button:last-child');
    expect(m.keyTargets).toEqual([v3]);
    expect(m.read().providerKeySaved).toMatchObject({ [scribeAccount]: false, 'mistral-voxtral-3': true });
    expect(hosted()).toContain('0 keys saved');
    expect(m.read().providerId).toBe(v3);
    // The lock is free again, so the next card opens.
    await m.click('[aria-label="Add key for Deepgram"]');
    expect(m.h.target.querySelector('.key-editor h4')?.textContent).toBe('Deepgram API key');
  } finally { await m.h.cleanup(); }
});

test('the Scribe v3 card finds, checks and removes the Scribe v2 key while Local stays selected', async () => {
  const m = await mount(snapshot(1, 'installed'), 'local', false, q4, { providerId: v3, providerKeySaved: { 'groq-whisper-turbo': true } });
  const action = () => m.h.target.querySelector(`${card(v3)} .manage`)?.textContent?.trim();
  try {
    await m.providers();
    await m.click('[data-section="hosted"]');
    expect(action()).toBe('Add key');
    await m.click(`${card(v3)} .manage`);
    await m.click('.find-key');
    expect(action()).toBe('Manage key');
    expect(m.h.target.querySelector('[data-section="hosted"]')?.textContent).toContain('2 keys saved');
    await m.click('.check-key');
    expect(m.read().providerKeyStatuses).toEqual({ [scribeAccount]: 'valid' });
    await m.click('.remove-key');
    await m.click('dialog[open] button:last-child');
    expect(m.keyTargets).toEqual([v3, v3, v3]);
    expect(action()).toBe('Add key');
    expect(m.read().providerKeyStatuses).toEqual({ [scribeAccount]: 'unchecked' });
    m.native.store.set('elevenlabs', 'another-key');
    await m.click('.find-key');
    m.patches.length = 0;
    await m.click('[aria-label="Use model Scribe v3"]');
    expect(m.h.target.querySelector('dialog[open]')?.textContent).toContain('ElevenLabs for Scribe v3');
    expect(m.h.target.querySelector('dialog[open]')?.textContent).toContain('ElevenLabs Scribe v3 also receive your favorite languages');
    await m.click('dialog[open] button:first-child');
    // Groq detects speech and receives no favorites, so its switch does not disclose any.
    await m.click('[aria-label="Use model Whisper Large v3 Turbo"]');
    expect(m.h.target.querySelector('dialog[open]')?.textContent).toContain('Groq for Whisper Large v3 Turbo');
    expect(m.h.target.querySelector('dialog[open]')?.textContent).not.toContain('favorite languages');
    await m.click('dialog[open] button:first-child');
    expect(m.patches).toEqual([]);
    expect(m.read()).toMatchObject({ transcriptionSource: 'local', providerId: v3 });
    await m.click('[aria-label="Use model Scribe v3"]');
    await m.click('dialog[open] button:last-child');
    expect(m.patches).toEqual([{ providerId: v3, transcriptionSource: 'hosted' }]);
  } finally { await m.h.cleanup(); }
});

test.each(['Setup', 'Hosted models'])('a focused card in %s stays focused when another window changes the model', async (page) => {
  const m = await mount(snapshot(1, 'missing'), 'hosted', false, q4, { providerId: 'deepgram-nova-3' });
  try {
    if (page === 'Setup') {
      await m.settings();
      await m.click('.setup-entry');
      await m.click('.first-launch .primary');
      expect(m.h.target.querySelector('#setup-hosted')?.textContent).toBe('Hosted · Deepgram Nova-3');
    } else {
      await m.providers();
      await m.click('[data-section="hosted"]');
    }
    const focused = m.h.target.querySelector<HTMLButtonElement>(card('deepgram-nova-3') + (page === 'Setup' ? '' : ' .manage'))!;
    focused.focus();
    await m.externalSelection();
    expect(m.read().providerId).toBe(v3);
    expect(m.h.window.document.activeElement).toBe(focused as never);
  } finally { await m.h.cleanup(); }
});

// Keep: the move is announced on every page, reads no key, and ends only by a saved choice.
test.each([true, false])('a moved Scribe setup with its key saved %p explains Scribe v3 until Got it', async (saved) => {
  const m = await mount(snapshot(1, 'missing'), 'hosted', false, q4, { providerId: v3, movedFromScribeV2: true,
    providerKeySaved: { [scribeAccount]: saved, 'groq-whisper-turbo': true, 'xai-stt': true, 'mistral-voxtral-3': true } });
  const name = 'Scribe v3 update';
  try {
    // Every notice shows at once and none takes focus.
    expect(notices(m)).toEqual([name, 'Unused xAI key', 'Unused Mistral key']);
    expect(m.h.window.document.activeElement).toBe(m.h.window.document.body as never);
    const text = notice(m, name).textContent!;
    expect(text).toContain('Scribe v2 is no longer available, so Echo changed your Hosted model to Scribe v3.');
    expect(text).toContain('$0.20 per audio hour. Key terms from Phrasebook add 20%.');
    expect(text.includes('It uses your saved ElevenLabs key.')).toBe(saved);
    expect(text.includes('Add an ElevenLabs key in Transcription > Hosted models before you record with it.')).toBe(!saved);
    expect(m.h.target.querySelector('.provider-label')?.textContent).toBe('ElevenLabs');
    for (const page of ['Phrasebook', 'Transcription', 'AI Correction', 'Settings', 'History']) {
      await m.click(`nav [aria-label="${page}"]`);
      expect(notices(m)).toContain(name);
    }
    expect(m.writes).toEqual([]);

    m.reject(true);
    const button = await press(m, name, 'Got it');
    expect(notice(m, name).querySelector('[role="alert"]')?.textContent).toBe('Echo couldn’t save this. Try again.');
    expect(m.h.window.document.activeElement).toBe(button as never);
    expect(m.read().movedFromScribeV2).toBe(true);
    m.reject(false);
    m.writes.length = 0;
    await press(m, name, 'Got it');
    expect(m.writes).toEqual([{ expectedRevision: 1, patch: { providerId: v3 } }]);
    expect(notices(m)).toEqual(['Unused xAI key', 'Unused Mistral key']);
    expect(m.focus()).toBe('History');
    expect(m.read().providerId).toBe(v3);
    expect(m.keyTargets).toEqual([]);
    expect(m.credentials.filter(command => command !== 'provider_api_key_presence')).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('choosing another model ends the Scribe move without touching the ElevenLabs key', async () => {
  const m = await mount(snapshot(1, 'missing'), 'hosted', false, q4, { providerId: v3, movedFromScribeV2: true,
    providerKeySaved: { [scribeAccount]: true, 'groq-whisper-turbo': true } });
  try {
    await m.providers();
    await m.click('[data-section="hosted"]');
    await m.click(`${card('groq-whisper-turbo')} .use-model`);
    expect(notices(m)).toEqual([]);
    expect(m.read()).toMatchObject({ providerId: 'groq-whisper-turbo', providerKeySaved: { [scribeAccount]: true } });
    expect(m.keyTargets).toEqual([]);
  } finally { await m.h.cleanup(); }
});

for (const [account, provider, model] of [['xai-stt', 'xAI', 'xAI Grok Voice 2.0'], ['mistral-voxtral-3', 'Mistral', 'Mistral Voxtral Mini 3']] as const) {
  const other = account === 'xai-stt' ? 'mistral-voxtral-3' : 'xai-stt';

  // Keep: with a removed model saved, every surface asks for a choice and no key can be checked.
  test.each([true, false])(`Hosted ${model} with its key saved %p asks for a model on every page`, async (saved) => {
    const m = await mount(snapshot(1, 'missing'), 'hosted', false, q4, { providerId: account,
      providerKeySaved: { [account]: saved, 'groq-whisper-turbo': true } });
    const name = 'Choose a transcription model';
    try {
      expect(notices(m)).toEqual([name]);
      const text = notice(m, name).textContent!;
      expect(text).toContain(`${model} is no longer available. Choose a Hosted or Local model before you record.`);
      expect(text.includes(`Saving your choice deletes your saved ${provider} key.`)).toBe(saved);
      expect(m.h.target.querySelector('.provider-label')?.textContent).toBe('Choose a model');
      await m.settings();
      await m.click('.setup-entry');
      await m.click('.first-launch .primary');
      expect(notices(m)).toEqual([name]);
      expect(m.h.target.querySelector('#setup-hosted')?.textContent).toBe('Hosted · Choose a model');
      expect(m.h.target.querySelector('.provider[aria-pressed="true"]')).toBeNull();
      await press(m, name, 'Open Hosted models');
      expect(m.focus()).toBe('Hosted models');
      expect(m.h.target.querySelector('.destination')?.textContent).toBe('Next recording · Choose a model');
      expect(m.h.target.querySelector('.model-card.active')).toBeNull();
      expect(m.h.target.querySelectorAll('.use-model')).toHaveLength(4);
      await m.click(`${card('groq-whisper-turbo')} .manage`);
      await m.click('.check-key');
      expect(m.h.target.querySelector('.check-result')?.textContent).toContain('Choose a model before you check a key.');
      expect(m.patches).toEqual([]);
      expect(m.credentials.filter(command => command !== 'provider_api_key_presence')).toEqual([]);
      // The choice answers the request, while the key editor stays open.
      await m.click(`${card('groq-whisper-turbo')} .use-model`);
      expect(m.read().providerId).toBe('groq-whisper-turbo');
      expect(m.h.target.querySelector('.check-result')?.textContent).toBe('');
      expect(m.h.target.querySelector('.check-result .result-dot')).toBeNull();
    } finally { await m.h.cleanup(); }
  });

  // Keep: the choice is committed first, then only the replaced model's own key is deleted.
  test.each([
    ['deleted', `Your ${provider} key was deleted.`],
    ['not_found', `No saved ${provider} key was found.`],
    ['failed', `Echo couldn’t delete your ${provider} key. Try again.`],
    ['unconfirmed', `Echo couldn’t confirm deletion of your ${provider} key. Check your system credential store.`]
  ] as const)(`choosing Hosted after ${provider} reports a %s deletion and keeps the choice`, async (outcome, message) => {
    const m = await mount(snapshot(1, 'missing'), 'hosted', false, q4, { providerId: account,
      providerKeySaved: { [account]: true, [other]: true } });
    const gone = outcome === 'deleted' || outcome === 'not_found';
    const unused = [`Unused ${provider} key`], untouched = `Unused ${provider === 'xAI' ? 'Mistral' : 'xAI'} key`;
    try {
      m.answerDeletion(outcome);
      await press(m, 'Choose a transcription model', 'Open Hosted models');
      await m.click(`${card('deepgram-nova-3')} .use-model`);
      expect(m.patches).toEqual([{ providerId: 'deepgram-nova-3', transcriptionSource: 'hosted' }]);
      expect(m.deletions).toEqual([[account, 'hosted', 'deepgram-nova-3']]);
      expect(outcomes(m)).toEqual([message]);
      expect(m.read().providerKeySaved).toEqual({ [account]: !gone, [other]: true });
      expect(m.h.window.document.activeElement?.closest('article')?.id).toBe('provider-deepgram-nova-3');
      expect(notices(m).sort()).toEqual([...(gone ? [] : unused), untouched].sort());
      if (gone) {
        await m.settings();
        expect(outcomes(m)).toEqual([]);
        return;
      }
      // The failed deletion keeps its button, and a retry keeps the focus there.
      const region = [...m.h.target.querySelectorAll('.outcome')].find(node => node.textContent === message)!;
      const release = m.hold();
      const button = await press(m, unused[0], 'Delete key');
      // Screen readers announce a change only, so the same result must leave before it returns.
      expect(region.isConnected).toBe(true);
      expect(region.textContent).toBe('');
      expect(notices(m)).toContain(unused[0]);
      release(); await m.settle();
      expect(region.textContent).toBe(message);
      expect(outcomes(m)).toEqual([message]);
      expect(m.h.window.document.activeElement).toBe(button as never);
      m.answerDeletion('not_found');
      await press(m, unused[0], 'Delete key');
      expect(outcomes(m)).toEqual([`No saved ${provider} key was found.`]);
      expect(notices(m)).toEqual([untouched]);
      expect(m.focus()).toBe('Transcription');
      expect(m.deletions.map(([id]) => id)).toEqual([account, account, account]);
      expect(m.read().providerId).toBe('deepgram-nova-3');
    } finally { await m.h.cleanup(); }
  });

  test(`choosing Local after Hosted ${provider} deletes its key once the choice is saved`, async () => {
    const m = await mount(snapshot(1, 'installed'), 'hosted', false, q4, { providerId: account, providerKeySaved: { [account]: true, [other]: true } });
    try {
      await m.local();
      m.reject(true);
      await m.choose('local');
      expect(m.deletions).toEqual([]);
      m.reject(false);
      await m.choose('local');
      expect(m.deletions).toEqual([[account, 'local', account]]);
      expect(m.read()).toMatchObject({ transcriptionSource: 'local', providerKeySaved: { [account]: false, [other]: true } });
      expect(outcomes(m)).toEqual([`Your ${provider} key was deleted.`]);
    } finally { await m.h.cleanup(); }
  });

  test(`a choice without a saved ${provider} key deletes nothing`, async () => {
    const m = await mount(snapshot(1, 'missing'), 'hosted', false, q4, { providerId: account, providerKeySaved: { [other]: true } });
    try {
      await press(m, 'Choose a transcription model', 'Open Hosted models');
      await m.click(`${card('deepgram-nova-3')} .use-model`);
      expect(m.read().providerId).toBe('deepgram-nova-3');
      expect(m.deletions).toEqual([]);
      expect(outcomes(m)).toEqual([]);
    } finally { await m.h.cleanup(); }
  });

  // Keep: Local ignores the removed model until the user asks for Hosted, which then needs a choice.
  test(`Local with a dormant ${provider} model opens Hosted models instead of switching to it`, async () => {
    const m = await mount(snapshot(1, 'installed'), 'local', false, q4, { providerId: account,
      providerKeySaved: { [account]: true, 'groq-whisper-turbo': true } });
    try {
      expect(notices(m)).toEqual([`Unused ${provider} key`]);
      expect(notice(m, `Unused ${provider} key`).textContent)
        .toContain(`Echo no longer offers ${provider} transcription, but your ${provider} key is still saved.`);
      await m.local();
      await m.choose('hosted');
      expect(m.writes).toEqual([]);
      expect(m.h.target.querySelector('dialog[open]')).toBeNull();
      expect(m.focus()).toBe('Hosted models');
      expect(m.read()).toMatchObject({ transcriptionSource: 'local', providerId: account });
      // Local stays selected, so a model still needs its key and the usual consent.
      expect(m.h.target.querySelectorAll('.use-model')).toHaveLength(1);
      await m.click(`${card('groq-whisper-turbo')} .use-model`);
      expect(m.h.target.querySelector('dialog[open]')?.textContent).toContain('Groq for Whisper Large v3 Turbo');
      await m.click('dialog[open] button:first-child');
      expect(m.writes).toEqual([]);
      await m.click(`${card('groq-whisper-turbo')} .use-model`);
      await m.click('dialog[open] button:last-child');
      expect(m.read()).toMatchObject({ transcriptionSource: 'hosted', providerId: 'groq-whisper-turbo' });
      // The warned deletion belongs to a Hosted choice only. This key waits for Delete key.
      expect(m.deletions).toEqual([]);
      expect(notices(m)).toEqual([`Unused ${provider} key`]);
    } finally { await m.h.cleanup(); }
  });
}

// Keep: Setup is a page like any other, so a tile there is a choice with the same consequences.
test('choosing a tile in Setup replaces a removed model and deletes its key', async () => {
  const m = await mount(snapshot(1, 'missing'), 'hosted', false, q4, { providerId: 'xai-stt', providerKeySaved: { 'xai-stt': true, 'mistral-voxtral-3': true } });
  try {
    // With no other key saved, Echo opens Setup by itself.
    await m.click('.first-launch .primary');
    expect(notices(m)).toEqual(['Choose a transcription model', 'Unused Mistral key']);
    // Browsers drop focus from a button that becomes disabled, and happy-dom does not.
    const release = m.hold();
    await m.click(card('openai-gpt-4o-mini-transcribe'));
    const tiles = [...m.h.target.querySelectorAll<HTMLButtonElement>('.provider')];
    expect(tiles.map(tile => [tile.disabled, tile.getAttribute('aria-disabled')])).toEqual(tiles.map(() => [false, 'true']));
    const focused = () => m.h.window.document.activeElement?.id;
    expect(focused()).toBe('provider-openai-gpt-4o-mini-transcribe');
    // Clicked without the helper, which focuses its target: the guarded tile must not take the choice.
    m.h.target.querySelector<HTMLButtonElement>(card('deepgram-nova-3'))!.click(); await m.settle();
    expect(m.writes).toHaveLength(1);
    expect(focused()).toBe('provider-openai-gpt-4o-mini-transcribe');
    release(); await m.settle();
    expect(m.writes).toHaveLength(1);
    expect(tiles.map(tile => tile.getAttribute('aria-disabled'))).toEqual(tiles.map(() => 'false'));
    expect(m.deletions).toEqual([['xai-stt', 'hosted', 'openai-gpt-4o-mini-transcribe']]);
    expect(outcomes(m)).toEqual(['Your xAI key was deleted.']);
    expect(notices(m)).toEqual(['Unused Mistral key']);
    expect(m.h.target.querySelector('#setup-hosted')?.textContent).toBe('Hosted · OpenAI GPT-Transcribe');
    expect(m.h.window.document.activeElement?.id).toBe('provider-openai-gpt-4o-mini-transcribe');
  } finally { await m.h.cleanup(); }
});

test('a recording in progress blocks the replacement and the deletion that follows it', async () => {
  const m = await mount(snapshot(1, 'missing'), 'hosted', false, q4, { providerId: 'xai-stt', providerKeySaved: { 'xai-stt': true } });
  try {
    await press(m, 'Choose a transcription model', 'Open Hosted models');
    await m.state('recording');
    await m.click(`${card('deepgram-nova-3')} .use-model`);
    expect(m.writes).toEqual([]);
    expect(m.deletions).toEqual([]);
    expect(m.read().providerId).toBe('xai-stt');
  } finally { await m.h.cleanup(); }
});

test('Delete key runs once while it is pending', async () => {
  const m = await mount(snapshot(1, 'missing'), 'hosted', false, q4, { providerKeySaved: { 'groq-whisper-turbo': true, 'xai-stt': true } });
  try {
    const release = m.hold();
    const button = await press(m, 'Unused xAI key', 'Delete key');
    expect(button.getAttribute('aria-disabled')).toBe('true');
    expect(button.hasAttribute('disabled')).toBe(false);
    await press(m, 'Unused xAI key', 'Delete key');
    release(); await m.settle();
    expect(m.keyTargets).toEqual(['xai-stt']);
    expect(outcomes(m)).toEqual(['Your xAI key was deleted.']);
    expect(m.focus()).toBe('History');
  } finally { await m.h.cleanup(); }
});

test('leaving Transcription before the listener resolves releases it without reading model status', async () => {
  const m = await mount();
  try {
    const release = m.holdRegistration();
    await m.providers();
    await m.settings();
    release();
    await m.settle();
    expect(m.calls).toEqual([['plugin:event|listen', event], ['plugin:event|unlisten', event]]);
    expect(m.speechCalls).toEqual([['plugin:event|listen', appleEvent], ['plugin:event|unlisten', appleEvent]]);
  } finally { await m.h.cleanup(); }
});

test('a later committed destination wins over a rejected activation without stale feedback', async () => {
  const m = await mount(snapshot(1, 'installed'), 'local', true);
  try {
    await m.providers();
    await m.click('[data-section="hosted"]');
    const release = m.hold();
    m.reject(true);
    await m.click('.use-model');
    await m.click('dialog[open] button:last-child');
    await m.externalSelection();
    release();
    await m.settle();
    expect(m.h.target.querySelector('.provider-label')?.textContent).toBe('ElevenLabs');
    expect(m.h.target.querySelector('.model-card.active')?.textContent).toContain('Add key');
    expect(m.h.target.querySelector('.model-card.active')?.textContent).toContain('A key is required');
    expect(m.h.target.querySelector('[role="alert"]')).toBeNull();
    expect(m.patches).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('leaving Local requires consent tied to the observed target and revision', async () => {
  const m = await mount(snapshot(1, 'installed'), 'local');
  try {
    await m.local();
    await m.choose('hosted');
    expect(m.patches).toEqual([]);
    const dialog = m.h.target.querySelector('dialog[open]')!;
    expect(m.focus()).toBe('Cancel');
    for (const term of ['Groq', 'Whisper', 'API key', 'charge', 'retry', 'upload']) expect(dialog.textContent).toContain(term);
    dialog.dispatchEvent(new m.h.window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
    await m.settle();
    expect(m.focus()).toBe('Switch to Hosted');
    expect(m.patches).toEqual([]);
    await m.choose('hosted');
    await m.externalSelection();
    await m.click('dialog[open] button:last-child');
    expect(m.patches).toEqual([]);
    expect(m.read().providerId).toBe(providerOptions[2].id);
  } finally { await m.h.cleanup(); }
});

// Keep: the dialog is the one confirmation before Local audio starts going to a provider.
test.each([
  ['deepgram-nova-3', true], ['deepgram-nova-3', false], ['groq-whisper-turbo', true]
] as const)('leaving Local for %s with sharing %p describes audio sharing only for Deepgram', async (providerId, deepgramShareAudio) => {
  const m = await mount(snapshot(1, 'installed'), 'local', false, q4, { providerId, deepgramShareAudio });
  try {
    await m.local();
    await m.choose('hosted');
    const description = described(m, m.h.target.querySelector('dialog[open]')!);
    expect(description).toContain('Echo will upload future recordings');
    expect(description.includes('Share audio for training is on for Deepgram.')).toBe(deepgramShareAudio && providerId === 'deepgram-nova-3');
  } finally { await m.h.cleanup(); }
});

function described(m: Awaited<ReturnType<typeof mount>>, node: Pick<HTMLButtonElement, 'getAttribute'>) {
  return node.getAttribute('aria-describedby')!.split(' ').map(id => m.h.window.document.getElementById(id)!.textContent).join(' ');
}

// Keep: a privacy choice must save alone, never show an uncommitted position, and send nothing.
test.each(['hosted', 'local'] as const)('model switches save only their own setting while %s is selected', async (source) => {
  const m = await mount(snapshot(1, 'installed'), source, false, q4, {
    providerKeySaved: { 'deepgram-nova-3': true } });
  const scribe = '#provider-elevenlabs-scribe-v3 [role="switch"]', deepgram = '#provider-deepgram-nova-3 [role="switch"]';
  const at = (selector: string) => m.h.target.querySelector<HTMLButtonElement>(selector)!;
  const state = (selector: string) => ['aria-checked', 'aria-disabled'].map(name => at(selector).getAttribute(name));
  try {
    await m.providers();
    await m.click('[data-section="hosted"]');
    m.credentials.length = 0;
    const destination = m.h.target.querySelector('.destination')?.textContent;
    // Groq and OpenAI show no switch. Scribe v3 shows one without a key.
    expect([...m.h.target.querySelectorAll('.model-card [role="switch"]')].map(node => [node.closest('article')!.id, node.getAttribute('aria-label')])).toEqual([
      ['provider-elevenlabs-scribe-v3', 'Keep filler words'], ['provider-deepgram-nova-3', 'Share audio for training']
    ]);
    for (const text of ['Off: Scribe v3 leaves out', 'On: Echo asks it to keep them', 'next recording']) expect(described(m, at(scribe))).toContain(text);
    for (const text of ['Off: Deepgram keeps your audio only as long as', 'On: your requests join', 'can’t recall audio already shared', 'next recording']) {
      expect(described(m, at(deepgram))).toContain(text);
    }
    await m.click('#provider-deepgram-nova-3 .manage');
    const controls = [...m.h.target.querySelectorAll('#provider-deepgram-nova-3 :is(button, input):not(dialog *)')];
    expect(controls.slice(0, 6).map(node => node.getAttribute('type') === 'radio' ? node.closest('label')!.textContent.trim()
      : node.getAttribute('aria-label') ?? node.id)).toEqual(
      ['Manage key for Deepgram', 'Use model Nova-3', 'Regular', 'Live', 'Share audio for training', 'provider-key']);

    const release = m.hold();
    await m.click(deepgram);
    expect(state(deepgram)).toEqual(['false', 'true']);
    expect(state(scribe)).toEqual(['false', 'true']);
    expect(at(deepgram).hasAttribute('disabled')).toBe(false);
    expect(m.h.window.document.activeElement).toBe(at(deepgram) as never);
    await m.click(scribe);
    at(deepgram).focus();
    release();
    await m.settle();
    expect(m.writes).toHaveLength(1);
    expect(state(deepgram)).toEqual(['true', 'false']);
    expect(state(scribe)).toEqual(['false', 'false']);
    expect(m.h.window.document.activeElement).toBe(at(deepgram) as never);

    // Recording does not lock the switch; the change applies from the next one.
    await m.state('recording');
    await m.click(scribe);
    await m.state('idle');
    expect(state(scribe)).toEqual(['true', 'false']);
    expect(m.patches).toEqual([{ deepgramShareAudio: true }, { scribeKeepFillers: true }]);

    m.reject(true);
    await m.click(deepgram);
    expect(state(deepgram)).toEqual(['true', 'false']);
    expect(m.h.window.document.activeElement).toBe(at(deepgram) as never);
    const alerts = () => [...m.h.target.querySelectorAll('.model-card [role="alert"]')].map(node => [node.closest('article')!.id, node.textContent]);
    expect(alerts()).toEqual([['provider-deepgram-nova-3', 'Setting could not be saved. Try again.']]);
    m.reject(false);
    await m.click(deepgram);
    expect(state(deepgram)).toEqual(['false', 'false']);
    expect(alerts()).toEqual([]);
    expect(m.patches.slice(2)).toEqual([{ deepgramShareAudio: false }]);
    // A save that commits but whose reply fails shows the committed value and no error.
    m.reject('engine_shutdown_failed');
    await m.click(deepgram);
    expect(state(deepgram)).toEqual(['true', 'false']);
    expect(alerts()).toEqual([]);
    m.reject(false);
    await m.click(deepgram);
    expect(state(deepgram)).toEqual(['false', 'false']);
    expect(m.patches.slice(3)).toEqual([{ deepgramShareAudio: true }, { deepgramShareAudio: false }]);
    expect(m.read()).toMatchObject({ scribeKeepFillers: true, transcriptionSource: source, providerId: 'groq-whisper-turbo' });
    expect(m.h.target.querySelector('.destination')?.textContent).toBe(destination!);

    await m.click('nav [aria-label="Phrasebook"]');
    expect(m.fitReads()).toBeGreaterThan(0);
    expect(m.h.target.querySelector('.phrasebook-panel [role="status"]')?.textContent).toContain('uses 2 of 3 terms.');
    expect(m.credentials.filter(command => command !== 'provider_api_key_presence')).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('Q4 controls follow the global engine sequence across owner changes', async () => {
  const m = await mount(snapshot(1, 'installed'), 'local', true);
  try {
    const releaseRead = m.holdEngineRead();
    await m.local();
    const idle = (sequence: number, modelId: string) => ({
      sequence, modelId, state: 'idle', idleGeneration: sequence, footprintBytes: sequence * 1024 ** 2
    });
    await m.engine(idle(2, q4));
    const stale = m.button('stop');
    expect(m.text()).toContain('2 MiB');
    await m.engine(idle(5, q8));
    releaseRead(idle(3, q4));
    await m.settle();
    expect(m.button('stop')).toBeNull();
    expect(m.text()).not.toContain('MiB');
    await m.engine({ sequence: 6, modelId: null, state: 'failed', idleGeneration: null, footprintBytes: null });
    expect(m.text()).toContain('Failed');
    await m.engine(idle(8, q4));
    await m.engine(idle(7, q8));
    stale.click();
    await m.settle();
    expect(m.stops).toEqual([]);
    expect(m.text()).toContain('8 MiB');
    await m.choose('stop');
    expect(m.stops).toEqual([{ modelId: q4, idleGeneration: 8 }]);
    // The stale Stop reply cannot clear a newer idle generation.
    expect(m.text()).toContain('8 MiB');
  } finally { await m.h.cleanup(); }
});

test('Stop targets the observed idle generation and clears memory without changing selection or files', async () => {
  const m = await mount(snapshot(1, 'installed'), 'local', true);
  try {
    await m.local();
    await m.engine({ sequence: 3, modelId: q4, state: 'idle', idleGeneration: 2, footprintBytes: 128 * 1024 ** 2 });
    await m.engine({ sequence: 2, modelId: q4, state: 'running', idleGeneration: null, footprintBytes: null });
    expect(m.text()).toContain('128 MiB');
    expect(m.text()).toContain('Installed and verified');
    await m.state('recording');
    await m.choose('stop');
    expect(m.stops).toEqual([]);
    await m.state('idle');
    await m.choose('stop');
    expect(m.stops).toEqual([{ modelId: q4, idleGeneration: 2 }]);
    expect(m.text()).not.toContain('128 MiB');
    expect(m.text()).toContain('Stopped');
    expect(m.button('stop')).toBeNull();
    expect(m.patches).toEqual([]);
    expect(m.read().transcriptionSource).toBe('local');
    expect(m.credentials).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('saved Apple Speech exposes only existing destinations and requires confirmation to leave', async () => {
  for (const next of ['hosted', 'local'] as const) {
    const m = await mount(snapshot(1, 'installed'), 'local', false, 'apple-speech');
    try {
      await m.local();
      expect(m.h.target.querySelector('.destination')?.textContent).toContain('Apple Speech · en-US');
      expect(m.card()).not.toContain('Groq');
      expect(m.card()).toContain('API key to transcribe');
      expect(m.h.target.querySelector('.active-tag')).toBeNull();
      expect(m.button('remove')).not.toBeNull();
      expect(m.credentials).toEqual([]);
      await m.choose(next);
      expect(m.h.target.querySelector('dialog[open]')?.textContent).toContain('Apple Speech · en-US');
      await m.click('dialog[open] button:first-child');
      expect(m.patches).toEqual([]);
      await m.choose(next);
      await m.click('dialog[open] button:last-child');
      expect(m.read().transcriptionSource).toBe(next);
      expect(m.read().appleSpeechLocale).toBe('en-US');
      if (next === 'local') expect(m.read().localModel).toBe('parakeet-v3-q4-k-m');
      expect(m.patches).toHaveLength(1);
    } finally { await m.h.cleanup(); }
  }
}, 30000);

const confirm = 'dialog[open] button:last-child';
const activate = '#apple-speech [data-action="apple"]';
const prepare = '#apple-speech [data-action="install"]';
const refresh = '#apple-speech [data-action="refresh"]';
const cancelInstall = '#apple-speech [data-action="cancel-install"]';

test('Apple browsing, drafting and confirmed preparation are passive until exact activation', async () => {
  const m = await mount(snapshot(1, 'installed'), 'hosted', true);
  try {
    m.credentials.length = 0;
    m.speech(async command => command === install
      ? inventory(2, { outcome: 'installed', locales: { ...languages, 'en-GB': 'installed' } }) : inventory(1));
    await m.providers();
    expect(m.speechCalls).toEqual([['plugin:event|listen', appleEvent], [appleRead, {}]]);
    expect(m.h.target.querySelector('[data-section="local"]')?.textContent).toContain('3 models');
    expect(m.h.target.querySelector('[data-section="local"]')?.textContent).toContain('2 installed');
    await m.click('[data-section="local"]');
    expect(m.h.target.querySelectorAll('article')).toHaveLength(3);
    expect(m.card()).toContain('English (United Kingdom)');
    expect(m.card()).toContain('en-GB');
    expect(m.h.target.querySelector(activate)).toBeNull();
    for (const locale of ['fr-CA', 'es-ES']) {
      await m.draft(locale);
      expect(m.h.target.querySelector(activate)).toBeNull();
      expect(m.h.target.querySelector(prepare)).toBeNull();
    }
    await m.draft('en-GB');
    await m.click(prepare);
    expect(m.focus()).toBe('Cancel');
    const dialog = m.h.target.querySelector('dialog[open]')!;
    expect(dialog.textContent).toContain('en-GB');
    expect(dialog.textContent).toContain('macOS');
    dialog.dispatchEvent(new m.h.window.KeyboardEvent('keydown', { key: 'Tab', shiftKey: true, bubbles: true }));
    expect(m.h.window.document.activeElement).toBe(m.h.target.querySelector(confirm)!);
    dialog.dispatchEvent(new m.h.window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    await m.settle();
    expect(m.h.window.document.activeElement).toBe(m.h.target.querySelector(prepare)!);
    expect(m.speechCalls).toHaveLength(2);
    await m.click(prepare);
    await m.click(confirm);
    expect(m.speechCalls.slice(2)).toEqual([[install, { approval: { generation: 'g1', revision: 1, locale: 'en-GB' } }]]);
    expect(m.writes).toEqual([]);
    expect(m.h.target.querySelector('.destination')?.textContent).toContain('Groq');
    expect(m.h.window.document.activeElement).toBe(m.h.target.querySelector(activate)!);
    await m.click(activate);
    expect(m.writes).toEqual([{ expectedRevision: 1, patch: {
      transcriptionSource: 'local', localModel: 'apple-speech', appleSpeechLocale: 'en-GB'
    } }]);
    expect(m.read()).toMatchObject({ language: 'pt-BR', customPrompt: 'Preserve' });
    expect(m.h.target.querySelector('.destination')?.textContent).toContain('Apple Speech · en-GB');
    expect(m.h.target.querySelector('#apple-speech')!.contains(m.h.window.document.activeElement)).toBeTrue();
    expect(m.calls).toEqual(initialReads);
    expect(m.credentials).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('Setup defers inventory until Transcription, activates keylessly and reopens the exact saved choice', async () => {
  const m = await mount({ ...snapshot(1, 'missing'), engineAvailable: false });
  try {
    expect(m.h.target.querySelector('#settings-permissions')?.textContent).toContain('Permissions');
    await m.click('[aria-label="Grant Microphone"]');
    expect(m.permissionCalls).toEqual([['request_desktop_permission', { kind: 'microphone' }]]);
    expect(m.h.target.querySelector('[aria-label="Grant Microphone"]')).toBeNull();
    expect(m.speechCalls).toEqual([]);
    m.speech(async () => inventory(1));
    m.credentials.length = 0;
    await m.click('.first-launch .primary');
    await m.click('[aria-controls="apple-speech"]');
    expect(m.h.window.document.activeElement?.id).toBe('apple-language');
    expect(m.writes).toEqual([]);
    await m.draft('en-US');
    await m.state('requesting_microphone');
    await m.click(activate);
    expect(m.writes).toEqual([]);
    await m.state('idle');
    await m.click(activate);
    expect(m.read()).toMatchObject({ transcriptionSource: 'local', localModel: 'apple-speech', appleSpeechLocale: 'en-US' });
    expect(m.h.target.querySelector('.first-launch')?.textContent).toContain('Apple Speech · en-US');
    await m.click('.first-launch .primary');
    expect(m.h.target.querySelector('.history-panel')).not.toBeNull();
    m.speech(async () => inventory(3, { revision: 2, locales: { 'en-GB': 'installed' } }));
    await m.local();
    expect(m.card()).toContain('en-US');
    expect(m.card().toLowerCase()).toContain('unavailable');
    expect(m.h.target.querySelector(activate)).toBeNull();
    expect(m.credentials).toEqual([]);
    await m.draft('en-GB');
    expect(m.h.target.querySelector('.destination')?.textContent).toContain('en-US');
    await m.click(activate);
    const dialog = m.h.target.querySelector('dialog[open]')!;
    for (const term of ['en-US', 'en-GB', 'retry']) expect(dialog.textContent).toContain(term);
    await m.click(confirm);
    expect(m.read().appleSpeechLocale).toBe('en-GB');
    expect(m.writes).toHaveLength(2);
    await m.choose('hosted');
    expect(m.h.target.querySelector('dialog[open]')?.textContent).toContain('No API key');
    await m.click(confirm);
    expect(m.read()).toMatchObject({ transcriptionSource: 'hosted', appleSpeechLocale: 'en-GB' });
    expect(m.credentials).toEqual(['provider_api_key_presence']);
  } finally { await m.h.cleanup(); }
});

test('Apple rejects stale inventory, changed settings and active work during approval without reusing consent', async () => {
  const m = await mount(snapshot(1, 'installed'), 'local');
  try {
    let sequence = 1;
    m.speech(async () => inventory(++sequence));
    await m.local();
    await m.draft('en-GB');
    await m.click(prepare);
    await m.emit(inventory(++sequence));
    if (m.h.target.querySelector(confirm)) await m.click(confirm);
    await m.click(prepare);
    await m.draft('en-US');
    if (m.h.target.querySelector(confirm)) await m.click(confirm);
    await m.draft('en-GB');
    await m.click(prepare);
    await m.state('recording');
    await m.state('idle');
    if (m.h.target.querySelector(confirm)) await m.click(confirm);
    expect(m.speechCalls.some(([command]) => command === install)).toBeFalse();
    await m.draft('en-US');
    await m.click(activate);
    expect(m.h.target.querySelector('dialog[open]')?.textContent).toContain('Parakeet');
    await m.emit(inventory(++sequence, { locales: { ...languages, 'en-US': 'unsupported' } }));
    if (m.h.target.querySelector(confirm)) await m.click(confirm);
    await m.draft('en-GB');
    await m.click(prepare);
    expect(m.h.target.querySelector(confirm)).not.toBeNull();
    await m.externalSelection();
    if (m.h.target.querySelector(confirm)) await m.click(confirm);
    expect(m.writes).toEqual([]);
    expect(m.speechCalls.every(([command]) => command === appleRead || command.endsWith('|listen'))).toBeTrue();
  } finally { await m.h.cleanup(); }
});

test('Apple cancellation survives remount, skips stale events and unlocks on refreshed status before late replies', async () => {
  const m = await mount(snapshot(1, 'installed'), 'hosted', true);
  try {
    const read = Promise.withResolvers<unknown>();
    const request = Promise.withResolvers<unknown>();
    const stop = Promise.withResolvers<unknown>();
    m.speech(command => command === appleRead ? read.promise : request.promise);
    await m.local();
    await m.emit(inventory(5));
    read.resolve(inventory(4, { locales: {} }));
    await m.settle();
    await m.draft('en-GB');
    await m.click(prepare);
    await m.click(confirm);
    await m.emit(installing(6, 'first'));
    await m.choose('local');
    await m.click('[data-section="hosted"]');
    expect(m.h.target.querySelector<HTMLButtonElement>('.manage')?.disabled).toBeTrue();
    expect(m.writes).toEqual([]);
    await m.settings();
    expect(m.speechCalls.at(-1)).toEqual(['plugin:event|unlisten', appleEvent]);
    m.speech(command => command === cancel ? stop.promise : Promise.resolve(installing(8, 'second')));
    await m.local();
    await m.emit(installing(7, 'first'));
    await m.click(cancelInstall);
    expect(m.speechCalls.at(-1)).toEqual([cancel, { operationId: 'second' }]);
    await m.emit(installing(9, 'second', 'refreshing'));
    expect(m.h.target.querySelector(cancelInstall)).toBeNull();
    await m.emit(inventory(10, { outcome: 'cancelled' }));
    expect(m.card().toLowerCase()).toContain('cancelled');
    expect(m.button('local').getAttribute('aria-disabled')).toBe('false');
    stop.resolve(installing(9, 'second', 'cancelling'));
    request.resolve(inventory(7, { outcome: 'failed' }));
    await m.settle();
    expect(m.card().toLowerCase()).toContain('cancelled');
    expect(m.writes).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('Apple read and request denial, reservation limit and activation failure keep saved choices recoverable', async () => {
  const m = await mount(snapshot(1, 'installed'), 'local', false, 'apple-speech');
  try {
    m.speech(async () => { throw new Error('private native detail'); });
    await m.local();
    expect(m.card()).toContain('en-US');
    expect(m.h.target.querySelector(activate)).toBeNull();
    m.speech(async command => {
      if (command === install) throw new Error('private native detail');
      return inventory(2);
    });
    await m.click(refresh);
    await m.draft('en-GB');
    await m.click(prepare);
    await m.click(confirm);
    expect(m.speechCalls.at(-1)).toEqual([appleRead, {}]);
    expect(m.card()).not.toContain('private native detail');
    for (const [index, outcome] of ['full', 'refused', 'failed'].entries()) {
      await m.emit(inventory(3 + index, { outcome }));
      expect(m.h.target.querySelector('#apple-speech [role="alert"]')).not.toBeNull();
      expect(m.h.target.querySelector(activate)).toBeNull();
    }
    await m.emit(inventory(6, { locales: { 'en-GB': 'installed' } }));
    m.reject('apple_speech_unavailable');
    m.speech(async () => inventory(7, { availability: 'unavailable', locales: {}, generation: null }));
    await m.click(activate);
    await m.click(confirm);
    expect(m.speechCalls.at(-1)).toEqual([appleRead, {}]);
    expect(m.h.target.querySelector('#apple-speech [role="alert"]')?.textContent).toContain('Apple Speech is unavailable');
    expect(m.card().toLowerCase()).toContain('unavailable');
    expect(m.h.target.textContent).not.toContain('private native detail');
    expect(m.read().appleSpeechLocale).toBe('en-US');
    expect(m.patches).toEqual([]);
    expect(m.credentials).toEqual([]);
    expect(m.button('hosted')).not.toBeNull();
    expect(m.button('local')).not.toBeNull();
  } finally { await m.h.cleanup(); }
});

test('Parakeet to Apple requires a fresh approval after a switch and preserves the previous locale on switch-back', async () => {
  const m = await mount(snapshot(1, 'installed'), 'local');
  try {
    let sequence = 0;
    m.speech(async () => inventory(++sequence, { revision: m.patches.length + 1 }));
    await m.local();
    await m.draft('en-US');
    await m.click(activate);
    await m.click('dialog[open] button:first-child');
    expect(m.h.window.document.activeElement).toBe(m.h.target.querySelector(activate)!);
    expect(m.writes).toEqual([]);
    await m.click(activate);
    await m.click(confirm);
    expect(m.read().localModel).toBe('apple-speech');
    expect(m.speechCalls.at(-1)).toEqual([appleRead, {}]);
    await m.choose('local');
    await m.click(confirm);
    expect(m.read()).toMatchObject({ localModel: 'parakeet-v3-q4-k-m', appleSpeechLocale: 'en-US' });
    expect(m.h.target.querySelector(activate)?.getAttribute('aria-disabled')).toBe('false');
    await m.click(activate);
    await m.click(confirm);
    expect(m.read()).toMatchObject({ localModel: 'apple-speech', appleSpeechLocale: 'en-US' });
    expect(m.writes).toHaveLength(3);
    expect(m.credentials).toEqual([]);
    expect(m.speechCalls.filter(([command]) => command === install)).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('leaving Setup dismisses installation consent and Transcription displays cancellation reported by the native service', async () => {
  const m = await mount();
  try {
    m.speech(async () => inventory(1));
    await m.click('.first-launch .primary');
    await m.draft('en-GB');
    await m.click(prepare);
    expect(m.h.target.querySelector(confirm)).not.toBeNull();
    await m.settings();
    expect(m.speechCalls.at(-1)).toEqual(['plugin:event|unlisten', appleEvent]);
    m.speech(async () => installing(4, 'owner', 'cancelling'));
    await m.local();
    expect(m.card()).toContain('Cancelling');
    expect(m.h.target.querySelector(cancelInstall)).toBeNull();
    await m.emit(inventory(5, { outcome: 'cancelled' }));
    expect(m.card()).toContain('cancelled');
    expect(m.h.target.querySelector(prepare)?.getAttribute('aria-disabled')).toBe('false');
    expect(m.speechCalls.filter(([command]) => command === install || command === cancel)).toEqual([]);
    expect(m.writes).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('Apple rechecks a lost installation reply and keeps Hosted switch errors with the selected Apple language', async () => {
  const m = await mount(snapshot(1, 'missing'), 'local', false, 'apple-speech');
  try {
    const request = Promise.withResolvers<unknown>();
    m.speech(async command => command === appleRead ? inventory(1) : request.promise);
    await m.local();
    await m.draft('en-GB');
    await m.click(prepare);
    await m.click(confirm);
    await m.emit(installing(2, 'lost'));
    m.speech(async () => inventory(4, { locales: { ...languages, 'en-GB': 'installed' } }));
    request.reject(new Error('private native detail'));
    await m.settle();
    expect(m.speechCalls.at(-1)).toEqual([appleRead, {}]);
    expect(m.h.target.querySelector(cancelInstall)).toBeNull();
    expect(m.h.target.querySelector(activate)?.getAttribute('aria-disabled')).toBe('false');
    expect(m.writes).toEqual([]);
    m.reject(true);
    await m.choose('hosted');
    await m.click(confirm);
    expect(m.h.target.querySelector('#apple-speech [role="alert"]')?.textContent).toContain('couldn’t confirm');
    expect(m.focus()).toBe('Switch to Hosted');
    expect(m.h.target.textContent).not.toContain('private native detail');
    expect(m.calls).toEqual(initialReads);
    expect(m.credentials).toEqual([]);
    expect(m.patches).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('saved Q8 stays distinct from Q4 across Transcription, keyless Setup and Hosted', async () => {
  const m = await mount(snapshot(1, 'installed'), 'local', false, q8);
  try {
    await m.local();
    const label = 'Local · Parakeet v3 Q8_0';
    expect(m.h.target.querySelector('.provider-label')?.textContent).toBe(label);
    expect(m.h.target.querySelector('.destination')?.textContent).toContain(label);
    expect(m.h.target.querySelectorAll('.model-card.active')).toHaveLength(1);
    expect(m.h.target.querySelector('.model-card.active')?.textContent).toContain('Q8_0');
    expect(m.h.target.querySelector('.active-tag')?.textContent).toContain('Q8_0');
    expect(!!m.button('remove', q8)).toBeFalse();
    expect(!!m.button('remove')).toBeTrue();
    await m.engine({ sequence: 2, modelId: q8, state: 'idle', idleGeneration: 1, footprintBytes: 1234 });
    expect(!!m.button('stop')).toBeFalse();
    expect(!!m.button('stop', q8)).toBeTrue();
    await m.choose('remove');
    expect(m.h.target.querySelector('dialog[open]')?.textContent).toContain('Q4_K_M');
    await m.click('dialog[open] button:first-child');
    await m.choose('local');
    const dialog = m.h.target.querySelector('dialog[open]')!;
    expect(dialog.textContent).toContain('Q8_0');
    expect(dialog.textContent).toContain('Q4_K_M');
    expect(m.focus()).toBe('Cancel');
    await m.click('dialog[open] button:first-child');
    expect(m.patches).toEqual([]);
    await m.choose('hosted');
    expect(dialog.textContent).toContain('Q8_0');
    expect(dialog.textContent).toContain('API key');
    await m.click('dialog[open] button:first-child');
    expect(m.focus()).toBe('Switch to Hosted');
    await m.settings();
    await m.click('.setup-entry');
    await m.click('.first-launch .primary');
    expect(m.h.target.querySelector('.first-launch')?.textContent).toContain(label);
    expect(m.button('local', q8).getAttribute('aria-pressed')).toBe('true');
    expect(m.button('local').getAttribute('aria-pressed')).toBe('false');
    expect(m.button('local').textContent).toContain('Q4_K_M');
    expect(m.credentials).toEqual([]);
    await m.choose('hosted');
    await m.click(confirm);
    expect(m.read()).toMatchObject({ transcriptionSource: 'hosted', localModel: q8 });
    await m.choose('local');
    expect(m.read()).toMatchObject({ transcriptionSource: 'local', localModel: q4 });
    expect(m.patches).toEqual([{ transcriptionSource: 'hosted' }, { transcriptionSource: 'local', localModel: q4 }]);
  } finally { await m.h.cleanup(); }
});

test('saved Q8 switches to Q4 with exact consent and reloads the commit after a close error', async () => {
  const m = await mount(snapshot(1, 'installed'), 'local', false, q8);
  try {
    await m.local();
    m.reject('engine_shutdown_failed');
    await m.choose('local');
    await m.click(confirm);
    expect(m.read().localModel).toBe(q4);
    expect(m.h.target.querySelector('.destination')?.textContent).toContain('Q4_K_M');
    expect(m.text()).not.toContain('couldn’t confirm');
    expect(m.writes).toEqual([{ expectedRevision: 1, patch: { transcriptionSource: 'local', localModel: q4 },
      consent: { revision: 1, from: 'local', fromLocalModel: q8, to: 'local', toLocalModel: q4, discardRetries: true } }]);
    expect(!!m.button('remove')).toBeFalse();
    expect(m.focus()).toBe('Switch to Hosted');
  } finally { await m.h.cleanup(); }
});

test('both downloads advance independently across remount with one subscription per event', async () => {
  const m = await mount();
  try {
    expect(m.credentials).toEqual(['provider_api_key_presence']);
    m.credentials.length = 0;
    await m.providers();
    expect(m.h.target.querySelector('[data-section="local"]')?.textContent).toContain('2 models');
    await m.click('[data-section="local"]');
    expect(m.calls).toEqual(initialReads);
    expect(m.text()).toContain('485.4 MB');
    for (const item of ['739.5 MB', catalogQ8.filename, catalogQ8.sha256, catalogQ8.notice, catalogQ8.license]) {
      expect(m.text(q8)).toContain(item);
    }
    const ids = [...m.h.target.querySelectorAll('[id]')].map(node => node.id);
    expect(new Set(ids).size).toBe(ids.length);
    for (const id of [q4, q8]) {
      const name = id === q4 ? 'Q4_K_M' : 'Q8_0';
      expect(m.button('download', id).getAttribute('aria-label')).toContain(name);
      expect(m.button('download', id).id).toContain(id);
      const phase = m.h.target.querySelector(`[data-model-id="${id}"] .phase`);
      expect(phase?.getAttribute('aria-label')).toContain(name);
      expect(phase?.id).toContain(id);
      for (const summary of m.h.target.querySelectorAll(`[data-model-id="${id}"] summary`)) {
        expect(summary.getAttribute('aria-label')).toContain(name);
        expect(summary.id).toContain(id);
      }
    }
    const pending = Promise.withResolvers<ModelEnvelope>();
    m.intercept(() => pending.promise);
    const q4Progress = snapshot(41, 'downloading', { operationId: 'job4', downloadedBytes: 41000 });
    const q8Progress = snapshotQ8(3, 'downloading', { operationId: 'job8', downloadedBytes: 30000 });
    m.respond(q8Progress, q8);
    await m.choose('download');
    await m.choose('download', q8);
    expect(m.calls.slice(3)).toEqual([['download_local_model', { modelId: q4 }], ['download_local_model', { modelId: q8 }]]);
    await m.receive(q4Progress);
    pending.resolve(snapshot(40, 'missing'));
    await m.receive(snapshotQ8(2, 'missing'));
    await m.receive({ ...snapshotQ8(99, 'installed'), catalog });
    await m.settle();
    expect(m.h.window.document.activeElement === m.button('cancel', q8)).toBeTrue();
    const progress = () => [...m.h.target.querySelectorAll('progress')].map(node =>
      [node.getAttribute('aria-label'), node.getAttribute('value'), node.getAttribute('max')]);
    const expected = [['Parakeet Q4_K_M download', '41000', String(catalog.bytes)], ['Parakeet Q8_0 download', '30000', String(catalogQ8.bytes)]];
    expect(progress()).toEqual(expected);
    expect([...m.h.target.querySelectorAll('progress')].map(node => node.id)).toEqual([q4 + '-progress', q8 + '-progress']);
    m.respond(q4Progress);
    await m.settings();
    await m.local();
    expect(progress()).toEqual(expected);
    for (const name of [event, engineEvent, appleEvent]) {
      expect(m.subscriptions.filter(([, id]) => name === id).map(([command]) => command))
        .toEqual(['plugin:event|listen', 'plugin:event|unlisten', 'plugin:event|listen']);
    }
    m.respond(snapshotQ8(4, 'missing'), q8);
    await m.choose('cancel', q8);
    expect(m.calls.at(-1)).toEqual(['cancel_local_model_download', { modelId: q8, operationId: 'job8' }]);
    expect(progress()).toEqual(expected.slice(0, 1));
    await m.receive(snapshotQ8(5, 'partial', { downloadedBytes: 91 }));
    expect(m.button('download', q8).textContent).toBe('Resume');
    m.respond(snapshotQ8(6, 'missing'), q8);
    await m.choose('discard', q8);
    expect(m.calls.at(-1)).toEqual(['discard_local_model_partial', { modelId: q8, generation: 'q8-5' }]);
    await m.receive(snapshotQ8(7, 'present_unverified'));
    m.respond(snapshot(100, 'installed'), q8);
    await m.choose('verify', q8);
    expect(m.calls.at(-1)).toEqual(['verify_local_model', { modelId: q8 }]);
    expect(!!m.button('local', q8)).toBeFalse();
    expect(progress()).toEqual(expected.slice(0, 1));
    m.respond({ ...snapshotQ8(100, 'installed'), catalog }, q8);
    await m.choose('verify', q8);
    expect(!!m.button('local', q8)).toBeFalse();
    await m.receive(snapshotQ8(8, 'installed'));
    await m.receive(snapshot(42, 'installed'));
    expect(progress()).toEqual([]);
    expect(m.h.target.querySelector('[data-section="local"]')?.textContent).toContain('2 installed');
    await m.choose('remove', q8);
    expect(m.h.target.querySelector('dialog[open]')?.textContent).toContain('Q8_0');
    await m.receive(snapshot(43, 'missing'));
    expect(m.focus()).toBe('Cancel');
    await m.receive(snapshotQ8(9, 'installed'));
    expect(!!m.h.target.querySelector('dialog[open]')).toBeFalse();
    expect(m.h.window.document.activeElement === m.button('remove', q8)).toBeTrue();
    await m.choose('remove', q8);
    m.respond(snapshotQ8(10, 'missing'), q8);
    await m.click(confirm);
    expect(m.calls.at(-1)).toEqual(['remove_local_model', { modelId: q8, generation: 'q8-9' }]);
    expect(m.h.window.document.activeElement === m.button('download', q8)).toBeTrue();
    expect(m.writes).toEqual([]);
    expect(m.credentials).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('Setup selects Q8 explicitly and Transcription fences activation and Stop by variant and generation', async () => {
  const m = await mount(snapshot(1, 'installed'));
  try {
    expect(m.credentials).toEqual(['provider_api_key_presence']);
    m.credentials.length = 0;
    m.respond(snapshotQ8(1, 'installed'), q8);
    await m.click('.first-launch .primary');
    expect(m.h.target.querySelectorAll('.sources')).toHaveLength(1);
    expect(m.h.target.querySelectorAll('[data-action="hosted"]')).toHaveLength(1);
    expect(m.h.target.querySelectorAll('[data-action="local"]')).toHaveLength(2);
    expect(m.writes).toEqual([]);
    await m.choose('local', q8);
    expect(m.writes).toEqual([{ expectedRevision: 1, patch: { transcriptionSource: 'local', localModel: q8 } }]);
    expect(m.button('local', q8).getAttribute('aria-pressed')).toBe('true');
    expect(m.text(q8)).toContain('Q8_0 selected');
    expect(m.text()).not.toContain('Q4_K_M selected');
    await m.click('.first-launch .primary');
    await m.local();
    await m.engine({ sequence: 2, modelId: q8, state: 'idle', idleGeneration: 18, footprintBytes: 1024 ** 2 });
    const old = m.button('stop', q8);
    expect(m.text(q8)).toContain('1 MiB');
    expect(m.text()).not.toContain('MiB');
    expect(m.text()).toContain('Not loaded');
    await m.engine({ sequence: 3, modelId: q8, state: 'idle', idleGeneration: 19, footprintBytes: 2 * 1024 ** 2 });
    old.click();
    await m.settle();
    expect(m.stops).toEqual([]);
    await m.choose('stop', q8);
    expect(m.stops).toEqual([{ modelId: q8, idleGeneration: 19 }]);
    expect(m.text(q8)).not.toContain('MiB');
    expect(m.text(q8)).toContain('Stopped');
    expect(m.text()).not.toContain('Stopped');
    expect(m.h.target.querySelectorAll('[data-action="hosted"]')).toHaveLength(1);
    await m.choose('local');
    await m.receive(snapshot(2, 'installed'));
    await m.click(confirm);
    expect(m.writes).toHaveLength(1);
    await m.choose('local');
    await m.click(confirm);
    await m.choose('local', q8);
    expect(m.h.target.querySelector('dialog[open]')?.textContent).toContain('Q4_K_M');
    expect(m.h.target.querySelector(confirm)?.textContent).toContain('Q8_0');
    await m.click(confirm);
    expect(m.writes.at(-1)).toEqual({ expectedRevision: 3, patch: { transcriptionSource: 'local', localModel: q8 },
      consent: { revision: 3, from: 'local', fromLocalModel: q4, to: 'local', toLocalModel: q8, discardRetries: true } });
    expect(m.read()).toMatchObject({ language: 'pt-BR', customPrompt: 'Preserve', localModel: q8 });
    expect(m.credentials).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('selected Q8 reports file and helper failures without falling back or blocking keyless Hosted', async () => {
  const m = await mount(snapshot(1, 'installed'), 'local', false, q8);
  try {
    await m.local();
    const health = () => m.h.target.querySelector('[data-section="local"]')?.textContent;
    expect(health()).toContain('Q8_0 · Not installed');
    await m.receive(snapshotQ8(2, 'invalid', { error: 'checksum' }));
    expect(health()).toContain('Q8_0 · Invalid');
    await m.receive({ ...snapshotQ8(3, 'installed'), engineAvailable: false });
    expect(health()).toContain('Engine unavailable');
    expect(m.text(q8)).toContain('Engine unavailable');
    expect(m.text(q8)).toContain('Switch to Hosted');
    expect(m.text(q8)).not.toContain('Groq');
    expect(m.text()).not.toContain('Switch to Hosted');
    expect(!!m.button('remove', q8)).toBeFalse();
    expect(!!m.button('remove')).toBeTrue();
    expect(m.writes).toEqual([]);
    expect(m.credentials).toEqual([]);
    await m.choose('hosted');
    expect(m.h.target.querySelector('dialog[open]')?.textContent).toContain('No API key');
    await m.click(confirm);
    expect(m.read()).toMatchObject({ transcriptionSource: 'hosted', localModel: q8 });
  } finally { await m.h.cleanup(); }
});

test('Setup isolates a crossed Q8 snapshot and keeps both live downloads separate from selection', async () => {
  const m = await mount(snapshot(4, 'downloading', { operationId: 'q4-job', downloadedBytes: 78 }));
  try {
    m.respond({ ...snapshotQ8(100, 'installed'), catalog }, q8);
    await m.click('.first-launch .primary');
    expect(m.h.target.querySelectorAll('.sources')).toHaveLength(1);
    expect(m.button('local', q8).disabled).toBeTrue();
    expect(m.text(q8)).not.toContain(catalog.filename);
    expect(m.text()).toContain(catalog.filename);
    const read = Promise.withResolvers<ModelEnvelope>();
    m.intercept(() => read.promise, q8);
    await m.choose('read', q8);
    await m.receive(snapshotQ8(9, 'downloading', { operationId: 'q8-job', downloadedBytes: 123 }));
    await m.receive(snapshot(5, 'downloading', { operationId: 'q4-job', downloadedBytes: 89 }));
    m.button('cancel').focus();
    read.resolve(snapshotQ8(8, 'installed'));
    await m.settle();
    expect(m.h.window.document.activeElement === m.button('cancel')).toBeTrue();
    expect(m.h.target.querySelector('#' + q8 + '-progress')?.getAttribute('value')).toBe('123');
    expect(m.h.target.querySelector('#' + q4 + '-progress')?.getAttribute('value')).toBe('89');
    expect(m.button('local', q8).disabled).toBeTrue();
    await m.receive(snapshotQ8(10, 'installed'));
    expect(m.button('local', q8).disabled).toBeFalse();
    expect(m.button('local').disabled).toBeTrue();
    expect(m.button('hosted').getAttribute('aria-pressed')).toBe('true');
    expect(m.calls).toEqual([...initialReads, [getStatus, { modelId: q8 }]]);
    expect(m.speechCalls).toEqual([['plugin:event|listen', appleEvent], [appleRead, {}]]);
    expect(m.credentials).toEqual(['provider_api_key_presence']);
    expect(m.writes).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('shared Languages keeps the legacy tag and ordered favorites through failed saves, lost replies and remount', async () => {
  const m = await mount();
  try {
    await m.settings();
    const field = (id: string) => m.h.target.querySelector<HTMLSelectElement>('#' + id)!;
    const change = async (id: string, value: string) => {
      const select = field(id);
      select.focus();
      select.value = value;
      select.dispatchEvent(new m.h.window.Event('change', { bubbles: true }));
      await m.settle();
    };
    expect(field('language-mode').value).toBe('fixed');
    expect(field('language-mode').querySelector('option[value=dynamic]')?.hasAttribute('disabled')).toBe(true);
    await change('favorite-language', 'es');
    await change('favorite-language', 'en');
    m.reject(true);
    await change('language-mode', 'dynamic');
    expect(field('language-mode').value).toBe('fixed');
    expect(m.h.target.querySelector('#language-error')?.textContent).toContain('could not be saved');
    expect(m.h.target.textContent).not.toContain('private native detail');
    m.reject('engine_shutdown_failed');
    await change('language-mode', 'dynamic');
    expect(field('language-mode').value).toBe('dynamic');
    expect(m.h.target.querySelector('#language-error')).toBeNull();
    expect(m.read()).toMatchObject({ languageMode: 'dynamic', favoriteLanguages: ['es','en'], unlistedLanguage: 'pt-BR', language: null });
    expect(m.h.target.querySelector('button[aria-label="Remove English"]')?.hasAttribute('disabled')).toBe(true);
    m.reject(false);
    await m.providers();
    await m.settings();
    await change('language-mode', 'fixed');
    expect(m.patches).toHaveLength(3);
    expect(field('transcription-language').value).toBe('');
    expect(m.h.window.document.activeElement?.id).toBe('transcription-language');
    await m.click('#cancel-fixed');
    expect(field('language-mode').value).toBe('dynamic');
    await change('language-mode', 'fixed');
    await change('transcription-language', 'pt-BR');
    expect(m.read()).toMatchObject({ languageMode: 'fixed', language: 'pt-BR', unlistedLanguage: null, favoriteLanguages: ['es','en'] });
    expect(m.patches).toHaveLength(4);
    await m.click('button[aria-label="Remove English"]');
    expect(m.read().favoriteLanguages).toEqual(['es']);
    const release = m.hold();
    m.reject(true);
    await change('language-mode', 'automatic');
    await m.providers();
    await m.settings();
    release();
    await m.settle();
    expect(m.h.target.querySelector('#language-error')).toBeNull();
    expect(field('language-mode').value).toBe('fixed');
    expect(m.patches).toHaveLength(5);
  } finally { await m.h.cleanup(); }
});

// Keep: the first favorite is the main language, so choosing one is a reorder of saved favorites.
test('Main language reorders favorites in Dynamic only, and a refused choice resets the select', async () => {
  const m = await mount(snapshot(1, 'missing'), 'hosted', true, q4,
    { languageMode: 'dynamic', language: undefined, favoriteLanguages: ['es', 'en', 'pt'] });
  const field = (id: string) => m.h.target.querySelector<HTMLSelectElement>('#' + id);
  const change = async (id: string, value: string) => {
    const select = field(id)!;
    select.focus();
    select.value = value;
    select.dispatchEvent(new m.h.window.Event('change', { bubbles: true }));
    await m.settle();
  };
  const main = () => {
    const select = field('main-language')!;
    return { value: select.value, options: [...select.querySelectorAll('option')].map(option => option.textContent) };
  };
  try {
    await m.settings();
    expect(m.h.target.querySelector('label[for="main-language"]')?.textContent).toBe('Main language');
    expect(main()).toEqual({ value: 'es', options: ['Spanish', 'English', 'Portuguese'] });
    await change('main-language', 'pt');
    expect(m.patches).toEqual([{ languageMode: 'dynamic', language: null, favoriteLanguages: ['pt', 'es', 'en'], unlistedLanguage: null }]);
    expect(main().value).toBe('pt');
    expect(m.h.window.document.activeElement?.id).toBe('main-language');
    m.reject(true);
    await change('main-language', 'en');
    expect(main().value).toBe('pt');
    expect(m.h.window.document.activeElement?.id).toBe('main-language');
    expect(m.h.target.querySelector('#language-error')?.textContent).toContain('could not be saved');
    m.reject(false);
    await m.providers();
    await m.settings();
    expect(main()).toEqual({ value: 'pt', options: ['Portuguese', 'Spanish', 'English'] });
    await m.click('button[aria-label="Remove Portuguese"]');
    expect(m.read().favoriteLanguages).toEqual(['es', 'en']);
    expect(main()).toEqual({ value: 'es', options: ['Spanish', 'English'] });
    await change('language-mode', 'fixed');
    expect(field('main-language')).toBeNull();
    expect(field('transcription-language')).not.toBeNull();
    await change('language-mode', 'automatic');
    expect(field('main-language')).toBeNull();
    expect(field('transcription-language')).toBeNull();
  } finally { await m.h.cleanup(); }
});
