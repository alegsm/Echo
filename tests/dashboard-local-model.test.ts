import { expect, test } from 'bun:test';
import type { HTMLButtonElement } from 'happy-dom';
import type { ModelCatalog, ModelEnvelope, ModelStatus } from '../src/lib/runtime/desktop/local-model-client';
import { defaultSettings } from '../src/lib/core/settings';
import { clientHarness } from './helpers/mount-svelte';

const catalog: ModelCatalog = {
  bytes: 485425504, filename: 'parakeet-tdt-0.6b-v3-Q4_K_M.gguf',
  languages: ['Bulgarian', 'Croatian', 'Czech', 'Danish', 'Dutch', 'English', 'Estonian', 'Finnish', 'French', 'German', 'Greek', 'Hungarian', 'Italian', 'Latvian', 'Lithuanian', 'Maltese', 'Polish', 'Portuguese', 'Romanian', 'Russian', 'Slovak', 'Slovenian', 'Spanish', 'Swedish', 'Ukrainian'],
  source: 'https://huggingface.co/handy-computer/parakeet-tdt-0.6b-v3-gguf',
  revision: 'd8d8c32cb2017c57e5307767343e97870f8a7f53',
  sha256: 'b68557be1e3c40207fd7c4bd9d63f1d3316b963f15325bfb0cc16a8bb0ffd181',
  notice: 'NVIDIA nvidia/parakeet-tdt-0.6b-v3 converted by handy-computer',
  license: 'Attribution 4.0 International'
};

function snapshot(sequence: number, state: ModelStatus['state'], extra: Partial<ModelStatus> = {}): ModelEnvelope {
  return { sequence, engineAvailable: true, status: { state, totalBytes: catalog.bytes, downloadedBytes: 0, error: null,
    operationId: null, generation: String(sequence), ...extra } };
}

const getStatus = 'get_local_model_status';
const event = 'echo-local-model-status';

async function mount(initial = snapshot(1, 'missing'), transcriptionSource: 'hosted' | 'local' = 'hosted', savedKey = false) {
  const h = await clientHarness(new URL('../src/lib/ui/dashboard/DashboardApp.svelte', import.meta.url));
  const callbacks = new Map<number, (value: unknown) => void>();
  let callbackId = 0, modelListener = 0;
  const calls: [string, unknown][] = [];
  const patches: unknown[] = [];
  let current = initial;
  let handle: (command: string) => Promise<ModelEnvelope> = async () => current;
  const credentials: string[] = [];
  let rejectChange = false;
  let settings = { ...defaultSettings, transcriptionSource, language: 'pt-BR', customPrompt: 'Preserve' };
  if (savedKey) settings.providerKeySaved = { [settings.providerId]: true };
  const desktop = { mode: 'desktop', state: 'idle', activeProviderId: settings.providerId, activeShortcut: 'Fn' };
  (h.window as any).__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: 'dashboard' } },
    transformCallback(callback: (value: unknown) => void) { callbacks.set(++callbackId, callback); return callbackId; },
    unregisterCallback(id: number) { callbacks.delete(id); },
    async invoke(command: string, args: any) {
      if (command.startsWith('plugin:event|')) {
        if (args.event === event) {
          calls.push([command, args.event]);
          if (command.endsWith('|listen')) modelListener = args.handler;
        }
        return args.handler;
      }
      if (command.includes('local_model')) {
        calls.push([command, args]);
        const response = await handle(command);
        return command === getStatus ? { ...response, catalog } : response;
      }
      if (command.includes('provider') || command.includes('key')) credentials.push(command);
      switch (command) {
        case 'plugin:window|is_maximized': return false;
        case 'get_desktop_runtime_snapshot': return { sequence: 1, snapshot: desktop };
        case 'get_persisted_settings': return { revision: 1, settings };
        case 'get_desktop_permissions': return undefined;
        case 'get_launch_at_login_status': return { registered: false };
        case 'get_diagnostic_context': return { logFilePath: 'fixture' };
        case 'provider_api_key_presence': return settings.providerKeySaved;
        case 'delete_provider_api_key': throw new Error('private native detail');
        case 'list_persisted_history': return { records: [], totalCount: 0, revision: 1, cleanupStatus: 'complete' };
        case 'update_persisted_settings':
          expect(args.expectedRevision).toBe(patches.length + 1);
          if (rejectChange) throw new Error('private native detail');
          const previous = { revision: patches.length + 1, settings };
          patches.push(args.patch);
          settings = { ...settings, ...args.patch };
          return { previous, current: { revision: patches.length + 1, settings }, changedFields: Object.keys(args.patch) };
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
  const button = (action: string) => h.target.querySelector<HTMLButtonElement>(`.local-model [data-action="${action}"]`)!;
  async function click(selector: string) {
    const node = h.target.querySelector<HTMLButtonElement>(selector)!;
    node.focus(); node.click();
    await settle();
  }
  return { h, calls, patches, credentials, reject: (reject: boolean) => { rejectChange = reject; }, button, click, settle,
    settings: () => click('nav [aria-label="Settings"]'),
    choose: (action: string) => click(`.local-model [data-action="${action}"]`),
    receive: async (value: ModelEnvelope) => { callbacks.get(modelListener)!({ payload: value }); await settle(); },
    respond: (value: ModelEnvelope) => { current = value; handle = async () => current; },
    intercept: (next: typeof handle) => { handle = next; },
    focus: () => h.window.document.activeElement?.textContent?.trim(),
    text: () => h.target.querySelector('.local-model')!.textContent!
  };
}

test('Local keeps the failed saved-key removal in the status region after the dialog closes', async () => {
  const m = await mount(snapshot(1, 'installed'), 'local', true);
  try {
    await m.settings();
    await m.click('.remove-key');
    const dialog = 'dialog[aria-label="Remove saved key"]';
    expect(m.h.target.querySelector(dialog)?.hasAttribute('open')).toBe(true);
    await m.click(`${dialog} button:last-child`);
    expect(m.h.target.querySelector(dialog)?.hasAttribute('open')).toBe(false);
    expect(m.h.target.querySelector('.check-result[role="status"]')?.textContent).toBe('Key could not be removed. Try again.');
    expect(m.h.target.textContent).not.toContain('private native detail');
    expect(m.credentials.filter(command => command === 'delete_provider_api_key')).toHaveLength(1);
    expect(m.button('local').getAttribute('aria-pressed')).toBe('true');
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
    expect(m.h.target.textContent).toContain('On this device');
    expect(m.h.target.querySelector('select#transcription-language')?.textContent).toContain('pt-BR');
    expect(m.h.target.querySelector('textarea')?.value).toBe('Preserve');
    expect(m.button('download').textContent).toBe('Download');
    for (const summary of m.h.target.querySelectorAll('.local-model summary')) {
      (summary as unknown as HTMLElement).focus();
      (summary as unknown as HTMLElement).click();
      await m.settle();
    }
    for (const item of [...catalog.languages, catalog.notice, catalog.license, catalog.source, catalog.revision,
      catalog.filename, catalog.sha256, '485.4 MB', 'Not installed', 'ignores prompt hints']) expect(m.text()).toContain(item);
    expect(m.calls).toEqual([['plugin:event|listen', event], [getStatus, {}]]);
    expect(m.patches).toEqual([]);
    await m.click('.setup-entry');
    expect(m.calls.at(-1)).toEqual(['plugin:event|unlisten', event]);
    expect(m.h.target.querySelector('.local-model')).toBeNull();
  } finally { await m.h.cleanup(); }
});

test('a late read or command cannot undo progress and remount resumes observation without restarting work', async () => {
  const m = await mount();
  try {
    const active = snapshot(3, 'downloading', { operationId: 'job', downloadedBytes: 23 });
    let release!: (value: ModelEnvelope) => void;
    m.intercept(() => new Promise((resolve) => { release = resolve; }));
    await m.settings();
    await m.receive(active);
    release(snapshot(1, 'missing'));
    await m.settle();
    expect(m.button('download')).toBeNull();
    expect(m.text()).toContain(catalog.filename);
    expect(m.h.target.querySelector('progress')?.getAttribute('value')).toBe('23');
    m.respond(active);
    await m.click('.setup-entry');
    await m.settings();
    expect(m.calls.map(([name]) => name)).toEqual(['plugin:event|listen', getStatus, 'plugin:event|unlisten', 'plugin:event|listen', getStatus]);
    await m.receive(snapshot(2, 'missing'));
    await m.choose('cancel');
    expect(m.calls.at(-1)).toEqual(['cancel_local_model_download', { operationId: 'job' }]);
    await m.receive(snapshot(4, 'missing'));
    m.intercept(() => new Promise((resolve) => { release = resolve; }));
    await m.choose('download');
    expect(m.calls.at(-1)).toEqual(['download_local_model', {}]);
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
    await m.settings();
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
    expect(m.calls.at(-1)).toEqual(['discard_local_model_partial', { generation: '3' }]);
    m.intercept(async () => { throw new Error('private native detail'); });
    await m.choose('download');
    expect(m.text()).not.toContain('private native detail');
    expect(m.h.target.querySelector('.local-model [role="alert"]')).not.toBeNull();
    expect(m.focus()).toBe('Download');
    await m.receive(snapshot(5, 'present_unverified'));
    m.respond(snapshot(6, 'verifying'));
    await m.choose('verify');
    expect(m.calls.at(-1)).toEqual(['verify_local_model', {}]);
    expect(m.button('remove')).toBeNull();
    await m.receive(snapshot(7, 'invalid', { error: 'checksum' }));
    expect(m.button('remove')).not.toBeNull();
  } finally { await m.h.cleanup(); }
});

test('Remove traps focus, cancels on Escape and invalidates a stale confirmation', async () => {
  const m = await mount(snapshot(1, 'installed'));
  try {
    await m.settings();
    const dialog = m.h.target.querySelector('dialog[aria-labelledby="remove-model-title"]')!;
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
    expect(m.calls).toHaveLength(2);
    await m.choose('remove');
    m.respond(snapshot(3, 'missing'));
    await m.click('dialog[open] [data-action="remove"]');
    expect(m.calls.at(-1)).toEqual(['remove_local_model', { generation: '2' }]);
    expect(m.focus()).toBe('Download');
    expect(m.patches).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('unavailable storage leaves the Hosted language and prompt editable and retries only the status read', async () => {
  const m = await mount(snapshot(1, 'unavailable', { error: 'unsafe_path' }));
  try {
    await m.settings();
    expect(m.text()).toContain('storage unavailable');
    expect(m.button('download')).toBeNull();
    const language = m.h.target.querySelector('select')!;
    language.value = 'es';
    language.dispatchEvent(new m.h.window.Event('change', { bubbles: true }));
    await m.settle();
    const prompt = m.h.target.querySelector('textarea')!;
    prompt.focus();
    prompt.value = 'Edited';
    prompt.dispatchEvent(new m.h.window.Event('input', { bubbles: true }));
    prompt.blur();
    await m.settle();
    expect(m.patches).toEqual([{ language: 'es' }, { customPrompt: 'Edited' }]);
    m.respond(snapshot(2, 'missing'));
    await m.choose('read');
    expect(m.calls.slice(1)).toEqual([[getStatus, {}], [getStatus, {}]]);
    expect(m.button('download').textContent).toBe('Download');
    expect(language.value).toBe('es');
    expect(prompt.value).toBe('Edited');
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
    expect(m.h.target.querySelector('.provider-label')?.textContent).toBe('Local');
    await m.settings();
    await m.choose('hosted');
    expect(m.h.target.querySelector('#provider-groq-whisper-turbo')?.getAttribute('aria-pressed')).toBe('true');
    expect(m.h.target.querySelector('textarea')?.value).toBe('Preserve');
    expect(m.patches).toEqual([{ transcriptionSource: 'local' }, { transcriptionSource: 'hosted' }]);
  } finally { await m.h.cleanup(); }
});

test('Local restart stays keyless with missing files or helper until the user switches', async () => {
  const m = await mount({ ...snapshot(1, 'missing'), engineAvailable: false }, 'local');
  try {
    expect(m.h.target.querySelector('.history-panel')).not.toBeNull();
    await m.settings();
    expect(m.button('local').getAttribute('aria-pressed')).toBe('true');
    expect(m.text()).toContain('unavailable');
    expect(m.credentials).toEqual([]);
    expect(m.patches).toEqual([]);
    await m.choose('hosted');
    expect(m.patches).toEqual([{ transcriptionSource: 'hosted' }]);
  } finally { await m.h.cleanup(); }
});
