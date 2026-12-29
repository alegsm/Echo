import { expect, test } from 'bun:test';
import type { HTMLButtonElement, HTMLElement, HTMLInputElement } from 'happy-dom';
import { defaultSettings, keyAccount, providerOptions, type EchoSettings } from '../src/lib/core/settings';
import type { HostedModelId, PolishEnvelope } from '../src/lib/runtime/desktop/polish-client';
import type { GroqItem } from '../src/lib/runtime/desktop/provider-credentials-client';
import { hostedProviders } from '../src/lib/ui/dashboard/panels/polish-catalog';
import { clientHarness } from './helpers/mount-svelte';
import { nativeKeys, speechModels, type Item } from './helpers/native-keys';

const id = (sequence: number) => `00000000-0000-4000-8000-${String(sequence).padStart(12, '0')}`;
const row = { state: 'unavailable', installed: false, downloadedBytes: 0, totalBytes: 0, modelBytes: 1, runtimeBytes: 1,
  errorCode: 'unsupported_platform' } as const;
const off: PolishEnvelope = {
  ...row, sequence: 0, hosted: null, generation: id(1), operationId: null, operationModelId: null, selectedModelId: null,
  activeModelId: null, models: { onivo: { ...row, generation: id(2) }, s1: { ...row, generation: id(3) } }, archiveBytes: 0,
  selected: false, progress: null, importLocation: null
};
const legacyOf = { speech: 'groq', legacy: 'polish-groq' } as const satisfies Record<GroqItem, Item>;

/** The mounted dashboard, client and runtime over key commands in memory. */
async function open({ items, item, allowed, ...saved }: Partial<EchoSettings> & {
  items?: Partial<Record<Item, string>>; item?: GroqItem; allowed?: HostedModelId;
} = {}) {
  const h = await clientHarness(new URL('../src/lib/ui/dashboard/DashboardApp.svelte', import.meta.url));
  const callbacks = new Map<number, (value: unknown) => void>();
  const listeners = new Map<string, number>();
  const commands: [string, any][] = [];
  let callbackId = 0, revision = 1, desktop = 1;
  let settings: EchoSettings = { ...defaultSettings, languageMode: 'fixed', language: 'en', ...saved };
  const emit = (event: string, payload: unknown) => callbacks.get(listeners.get(event)!)?.({ payload });
  let polish: PolishEnvelope = { ...off, hosted: allowed ? {
    modelId: allowed, provider: hostedProviders[allowed], credentialGeneration: id(4), grantId: id(5), active: true, drafts: false
  } : null };
  const native = nativeKeys({ items, item, settings: () => settings, emit,
    endPermission(company) {
      if (polish.hosted?.provider !== company) return;
      polish = { ...polish, sequence: polish.sequence + 1, generation: id(6), hosted: null };
      emit('echo-polish-status', polish);
    },
    commit(patch) {
      settings = { ...settings, ...patch };
      emit('echo-settings-committed', { revision: ++revision, changedFields: Object.keys(patch) });
    } });
  const snapshot = { mode: 'desktop', state: 'idle', activeProviderId: settings.providerId, activeShortcut: 'Fn' };
  const granted = { granted: true, status: 'authorized', message: '' };
  Object.assign(h.window, {
    __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener() {} },
    __TAURI_INTERNALS__: {
      metadata: { currentWindow: { label: 'dashboard' } },
      transformCallback(fn: (value: unknown) => void) { callbacks.set(++callbackId, fn); return callbackId; },
      unregisterCallback(key: number) { callbacks.delete(key); },
      async invoke(command: string, args: any) {
        if (command.startsWith('plugin:event|')) {
          if (command.endsWith('|listen')) listeners.set(args.event, args.handler);
          return args.handler;
        }
        commands.push([command, args]);
        if (native.handles(command)) return native.invoke(command, args);
        switch (command) {
          case 'plugin:window|is_maximized': return false;
          case 'get_desktop_runtime_snapshot': return { sequence: desktop, snapshot };
          case 'get_persisted_settings': return { revision, settings };
          case 'list_microphone_inputs': return [];
          case 'get_desktop_permissions': return { platform: 'macos', microphone: granted, accessibility: granted, input_monitoring: granted };
          case 'get_launch_at_login_status': return { registered: false };
          case 'get_diagnostic_context': return { logFilePath: 'fixture' };
          case 'list_persisted_history': return { records: [], totalCount: 0, revision: 1, cleanupStatus: 'complete' };
          case 'get_polish_status': return polish;
          case 'get_polish_preferences': return { revision: 0, strength: 'low', custom: null };
          case 'preview_polish_prompt': return { low: 'Low', medium: 'Medium', customCapacity: 300, language: 'english',
            eligible: true, system: 'Low', userTemplate: '<dictation>' };
          case 'update_persisted_settings': {
            const previous = { revision, settings };
            settings = { ...settings, ...args.patch };
            return { previous, current: { revision: ++revision, settings }, changedFields: Object.keys(args.patch), cleanupStatus: 'complete' };
          }
          default: throw new Error('Unavailable');
        }
      }
    }
  });
  async function settle() {
    for (let round = 0; round < 4; round++) {
      h.settleEvents();
      for (let i = 0; i < 60; i++) await Promise.resolve();
      h.flush();
    }
  }
  const dialog = () => h.target.querySelector<HTMLElement>('dialog[open]');
  const editor = () => h.target.querySelector<HTMLElement>('.key-editor')!;
  const button = (label: string) => [...(dialog() ?? h.target.querySelector('main')!).querySelectorAll<HTMLButtonElement>('button')]
    .find(node => (node.getAttribute('aria-label') ?? node.textContent.trim()) === label);
  async function click(node: HTMLButtonElement) {
    node.focus();
    node.click();
    await settle();
  }
  async function press(label: string) {
    const node = button(label);
    if (!node || node.disabled) throw new Error(`No usable control "${label}" in ${(dialog() ?? editor())?.textContent}`);
    await click(node);
  }
  const at = (selector: string) => click(h.target.querySelector<HTMLButtonElement>(selector)!);
  h.mount({ initialState: { tab: 'settings' } });
  await settle();
  return {
    h, native, commands, settle, press, button, dialog, editor, at,
    permission: () => polish.hosted?.provider,
    settings: () => settings,
    names: () => commands.map(([name]) => name),
    text: () => h.target.querySelector('main')!.textContent,
    status: () => h.target.querySelector('.check-result')!.textContent,
    focus: () => h.window.document.activeElement,
    /** What the key editor or the model card says about the key. */
    key: () => editor().querySelector('.key-state')!.textContent,
    choices: () => [...dialog()!.querySelectorAll('button')].map(node => node.textContent.trim()),
    field: () => h.target.querySelector<HTMLInputElement>('#provider-key'),
    async type(value: string) {
      const field = h.target.querySelector<HTMLInputElement>('#provider-key')!;
      field.value = value;
      field.dispatchEvent(new h.window.Event('input', { bubbles: true }));
      await settle();
      return field;
    },
    async transcription() {
      await at('nav [aria-label="Transcription"]');
      await at('[data-section="hosted"]');
    },
    async correction(model: HostedModelId) {
      await at('nav [aria-label="AI Correction"]');
      await at(`#polish-${model}`);
    },
    async phase(state: string) {
      emit('echo-desktop-state', { sequence: ++desktop, snapshot: { ...snapshot, state } });
      await settle();
    }
  };
}
type Dashboard = Awaited<ReturnType<typeof open>>;

async function add(m: Dashboard, key: string) {
  await m.type(key);
  await m.press('Save key');
  await m.press('Save to Keychain');
}

/** Opens the prompt, agrees to the read and returns what the result says. */
async function compare(m: Dashboard) {
  await m.press('Compare Groq keys');
  expect(m.dialog()!.textContent).toContain('Compare the Groq keys saved for Transcription and AI Correction? Echo reads both keys on this device. It won’t copy or delete either key.');
  expect(m.native.reads).toEqual([]);
  await m.press('Compare Groq keys');
  return m.dialog()?.querySelector('#key-dialog-text')?.textContent.trim();
}

test.each(['groq', 'openai', 'elevenlabs', 'deepgram'] as const)('the %s card saves, reopens, checks, replaces and removes its key and keeps the recording destination', async company => {
  const model = speechModels[company];
  const provider = providerOptions.find(option => option.id === model)!;
  const destination = company === 'groq' ? 'openai-gpt-4o-mini-transcribe' : 'groq-whisper-turbo';
  const m = await open({ providerId: destination });
  const open_ = (label: string) => m.press(`${label} key for ${provider.label}`);
  try {
    await m.transcription();
    expect(m.text().match(/Key: Missing/g)).toHaveLength(4);
    await open_('Add');
    expect(m.key()).toBe('Key: Missing');
    expect(m.button('Remove key')).toBeUndefined();
    await add(m, 'first-key');
    expect(m.key()).toBe('Key: Saved · unchecked');
    expect(m.status()).toBe(`${provider.label} key saved. Select Check key to test it.`);
    expect(m.focus()?.textContent.trim()).toBe('Check key');
    expect(m.native.requests).toEqual([]);
    expect(m.native.store.get(company)).toBe('first-key');

    // Reopening shows that a key is there and never what it is.
    await open_('Manage');
    await open_('Manage');
    expect(m.field()!.value).toBe('');
    expect(m.h.target.innerHTML).not.toContain('first-key');
    await m.press('Check key');
    expect(m.native.requests).toEqual([`speech ${model} ${company}`]);
    expect(m.key()).toBe('Key: Valid');

    await m.type('second-key');
    await m.press('Replace key');
    expect(m.dialog()!.textContent).toContain(`Replace the saved ${provider.label} key in Keychain? Echo can’t restore the old key. This ends any AI Correction permission that uses it.`);
    expect(m.dialog()!.textContent.includes('This is the Groq key from Transcription.')).toBe(company === 'groq');
    expect(m.native.writes).toEqual([`create ${company}`]);
    await m.press('Replace saved key');
    expect(m.native.store.get(company)).toBe('second-key');
    expect(m.key()).toBe('Key: Saved · unchecked');

    await m.press('Remove key');
    expect(m.dialog()!.textContent).toContain(`Remove the saved ${provider.label} key from Keychain? You can’t undo this. This ends any AI Correction permission that uses it.`);
    await m.press('Cancel');
    expect(m.native.store.has(company)).toBeTrue();
    await m.press('Remove key');
    await m.press('Remove saved key');
    expect(m.native.store.has(company)).toBeFalse();
    expect(m.key()).toBe('Key: Missing');
    expect(m.native.writes).toEqual([`create ${company}`, `replace ${company}`, `delete ${company}`]);
    expect(m.native.requests).toHaveLength(1);
    expect(m.settings().providerId).toBe(destination);
    expect(m.names()).not.toContain('update_persisted_settings');
  } finally { await m.h.cleanup(); }
}, 30_000);

test('browsing, opening the editor and remounting read metadata only, and an existing Anthropic key returns through Find saved key', async () => {
  const m = await open({ items: { anthropic: 'anthropic-key', groq: 'speech-key', 'polish-groq': 'other-key' },
    providerKeySaved: { 'groq-whisper-turbo': true }, providerKeyStatuses: { 'groq-whisper-turbo': 'valid' } });
  try {
    for (let visit = 0; visit < 2; visit++) {
      await m.transcription();
      expect(m.text()).toContain('Key: Valid');
      await m.press('Manage key for Groq');
      await m.correction('gpt');
      await m.press('Manage key for Groq');
      await m.correction('haiku');
      await m.press('Add key for Anthropic');
      expect(m.key()).toBe('Key: Missing');
      if (visit) break;
      await m.h.unmount();
      m.h.mount({ initialState: { tab: 'settings' } });
      await m.settle();
    }
    expect(m.native.reads).toEqual([]);
    expect(m.native.requests).toEqual([]);
    expect(m.names()).toContain('provider_api_key_presence');
    expect(m.names()).toContain('get_provider_credentials');
    await m.press('Find saved key');
    expect(m.native.reads).toEqual(['anthropic']);
    expect(m.key()).toBe('Key: Saved · unchecked');
    expect(m.status()).toBe('Found your saved Anthropic key. Select Check key to test it.');
    expect(m.native.writes).toEqual([]);
    expect(m.native.requests).toEqual([]);
  } finally { await m.h.cleanup(); }
}, 30_000);

const both = { groq: 'speech-key', 'polish-groq': 'other-key' };
test.each([
  { found: 'different', items: both, choice: 'speech', offered: ['Cancel', 'Use Transcription key', 'Use AI Correction key'],
    says: 'The keys differ. Choose one for both Transcription and AI Correction.' },
  { found: 'different', items: both, choice: 'legacy', offered: ['Cancel', 'Use Transcription key', 'Use AI Correction key'],
    says: 'The keys differ. Choose one for both Transcription and AI Correction.' },
  { found: 'equal', items: { groq: 'same-key', 'polish-groq': 'same-key' }, choice: 'speech', offered: ['Cancel', 'Use Transcription key'],
    says: 'The keys match. Use the Transcription key for both features?' },
  { found: 'lone Transcription', items: { groq: 'speech-key' }, choice: 'speech', offered: ['Cancel', 'Use Transcription key'],
    says: 'Only the Transcription key was found. Use it for both features?' },
  { found: 'lone AI Correction', items: { 'polish-groq': 'other-key' }, choice: 'legacy', offered: ['Cancel', 'Use AI Correction key'],
    says: 'Only the AI Correction key was found. Use it for both features?' }
] as const)('$found Groq keys offer a choice, Cancel changes nothing, and choosing $choice directs both features there', async ({ items, choice, offered, says }) => {
  const saved = 'groq' in items;
  const m = await open({ items, providerKeySaved: { 'groq-whisper-turbo': saved } });
  const before = Object.fromEntries(Object.entries(items));
  const chosen = legacyOf[choice];
  const label = choice === 'speech' ? 'Transcription' : 'AI Correction';
  try {
    await m.correction('gpt');
    expect(m.button('Allow GPT-OSS 20B')).toBeUndefined();
    await m.press(`${saved ? 'Manage' : 'Add'} key for Groq`);
    // Nothing here may adopt or create a Groq key for AI Correction before the comparison.
    expect(m.field()).toBeNull();
    expect(m.button('Find saved key') ?? m.button('Check key') ?? m.button('Remove key')).toBeUndefined();
    await m.press('Compare Groq keys');
    await m.press('Cancel');
    expect(m.native.reads).toEqual([]);
    expect(await compare(m)).toBe(says);
    // Choosing ends a permission even when it names the item already in use, so the question says so.
    const warning = m.dialog()!.querySelector('#key-dialog-permission')!;
    expect(warning.textContent).toBe('This ends any AI Correction permission that uses a Groq key.');
    expect(m.dialog()!.getAttribute('aria-describedby')!.split(' ')).toEqual(['key-dialog-text', warning.id]);
    expect(m.choices()).toEqual([...offered]);
    expect(m.focus()?.textContent.trim()).toBe('Cancel');
    expect(m.native.reads).toEqual(['groq', 'polish-groq']);
    await m.press('Cancel');
    expect(m.names()).not.toContain('choose_groq_key');
    expect(m.native.snapshot().groqItem).toBeNull();
    expect(m.settings().providerKeySaved?.['groq-whisper-turbo']).toBe(saved);

    m.native.reads.length = 0;
    await compare(m);
    await m.press(`Use ${label} key`);
    expect(m.native.snapshot().groqItem).toBe(choice);
    expect(m.status()).toBe(`Transcription and AI Correction now use the Groq key from ${label}.`);
    expect(m.key()).toBe('Key: Saved · unchecked');
    expect(m.button('Allow GPT-OSS 20B')).toBeDefined();
    expect(Object.fromEntries(m.native.store)).toEqual(before);
    expect(m.native.requests).toEqual([]);

    // Every later action goes to the chosen item, from either page.
    await m.press('Check key');
    expect(m.native.requests).toEqual([`correction gpt ${chosen}`]);
    await m.transcription();
    await m.press('Manage key for Groq');
    await m.press('Check key');
    expect(m.native.requests.at(-1)).toBe(`speech groq-whisper-turbo ${chosen}`);
    await m.type('new-key');
    await m.press('Replace key');
    expect(m.dialog()!.textContent).toContain(`This is the Groq key from ${label}.`);
    await m.press('Replace saved key');
    await m.press('Remove key');
    expect(m.dialog()!.textContent).toContain(`This is the Groq key from ${label}.`);
    await m.press('Remove saved key');
    expect(m.native.writes).toEqual([`replace ${chosen}`, `delete ${chosen}`]);
    const { [chosen]: _, ...others } = before;
    expect(Object.fromEntries(m.native.store)).toEqual(others);
    expect(m.names()).not.toContain('use_hosted_polish');
  } finally { await m.h.cleanup(); }
}, 30_000);

test('without any Groq key the comparison leads to a first key at the Transcription item', async () => {
  const m = await open();
  try {
    await m.correction('gpt');
    await m.press('Add key for Groq');
    expect(await compare(m)).toBe('No Groq key was found. Add a key to continue.');
    expect(m.dialog()!.querySelector('#key-dialog-permission')).toBeNull();
    expect(m.choices()).toEqual(['Cancel', 'Add key']);
    await m.press('Add key');
    expect(m.focus() === m.field()).toBeTrue();
    expect(m.key()).toBe('Key: Missing');
    expect(m.button('Allow GPT-OSS 20B')).toBeUndefined();
    await add(m, 'first-key');
    expect(m.native.writes).toEqual(['create groq']);
    expect(Object.fromEntries(m.native.store)).toEqual({ groq: 'first-key' });
    expect(m.key()).toBe('Key: Saved · unchecked');
    expect(m.native.requests).toEqual([]);
    await m.transcription();
    expect(m.text()).toContain('Key: Saved · unchecked');
  } finally { await m.h.cleanup(); }
}, 30_000);

test('a lost selection shows Missing without using the other key until a new comparison and choice', async () => {
  const m = await open({ items: both, item: 'legacy', providerKeySaved: { 'groq-whisper-turbo': true } });
  try {
    await m.correction('gpt');
    await m.press('Manage key for Groq');
    expect(m.key()).toBe('Key: Saved · unchecked');
    m.native.rotate('groq');
    await m.settle();
    expect(m.key()).toBe('Key: Missing');
    expect(m.button('Allow GPT-OSS 20B')).toBeUndefined();
    expect(m.native.snapshot().groqItem).toBe('legacy');
    await m.press('Find saved key');
    expect(m.native.reads).toEqual(['polish-groq']);
    expect(m.key()).toBe('Key: Missing');
    m.native.reads.length = 0;
    expect(await compare(m)).toBe('Only the Transcription key was found. Use it for both features?');
    await m.press('Use Transcription key');
    expect(m.native.snapshot().groqItem).toBe('speech');
    expect(m.key()).toBe('Key: Saved · unchecked');
    expect(m.native.writes).toEqual([]);
  } finally { await m.h.cleanup(); }
}, 30_000);

const failed = 'Echo couldn’t compare the Groq keys. Check access and try again.';
test.each(['denied', 'unstable', 'stale', 'rotated', 'cancelled'] as const)('a %s comparison commits no choice', async reason => {
  const m = await open({ items: both, providerKeySaved: { 'groq-whisper-turbo': true } });
  try {
    await m.transcription();
    await m.press('Manage key for Groq');
    if (reason === 'denied') m.native.fail('compare', 'io_failed');
    if (reason === 'unstable') m.native.fail('compare', 'identity_changed');
    if (reason === 'cancelled') {
      const gate = m.native.gate('compare');
      await m.press('Compare Groq keys');
      await m.press('Compare Groq keys');
      expect(m.dialog()).toBeNull();
      await m.press('Cancel');
      gate.release();
      await m.settle();
    } else await compare(m);
    if (reason === 'stale') {
      // The item changes behind Echo's back, so only the native side can notice.
      m.native.store.set('polish-groq', 'newer-key');
      await m.press('Use AI Correction key');
    }
    if (reason === 'rotated') {
      const use = m.button('Use AI Correction key')!;
      m.native.rotate('groq', 'newer-key');
      use.click();
      await m.settle();
      expect(m.names()).not.toContain('choose_groq_key');
    }
    expect(m.dialog()).toBeNull();
    if (reason !== 'rotated') expect(m.status()).toBe(reason === 'cancelled' ? 'Cancelled. The key didn’t change.' : failed);
    expect(m.native.snapshot().groqItem).toBeNull();
    expect(m.native.writes).toEqual([]);
    expect(m.button('Compare Groq keys')!.disabled).toBeFalse();
  } finally { await m.h.cleanup(); }
}, 30_000);

test('each feature sends one disclosed check per press, and a refused correction says nothing about speech', async () => {
  const m = await open({ items: { groq: 'speech-key' }, item: 'speech', providerKeySaved: { 'groq-whisper-turbo': true } });
  const access = () => m.editor().querySelector('.key-access')!.textContent;
  try {
    await m.transcription();
    await m.press('Manage key for Groq');
    expect(m.editor().textContent).toContain('Check key sends 800 milliseconds of silent audio to Groq for Whisper Large v3 Turbo. Provider charges may apply.');
    expect(m.native.requests).toEqual([]);
    await m.press('Check key');
    expect(m.native.requests).toEqual(['speech groq-whisper-turbo groq']);
    expect(m.key()).toBe('Key: Valid');

    await m.correction('gpt');
    await m.press('Manage key for Groq');
    expect(m.editor().textContent).toContain('Check key sends one fixed test sentence to Groq for GPT-OSS 20B. Provider charges may apply. This won’t turn on AI Correction.');
    expect(access()).toBe('GPT-OSS 20B access: Unchecked');
    m.native.denyCorrection();
    const gate = m.native.gate('check');
    const check = m.button('Check key')!;
    check.click();
    check.click();
    await m.settle();
    expect(m.status()).toBe('Checking key with Groq');
    gate.release();
    await m.settle();
    expect(m.commands.filter(([name]) => name === 'probe_correction_model')).toHaveLength(1);
    expect(m.commands.at(-1)![0]).not.toBe('probe_correction_model');
    expect(m.commands.find(([name]) => name === 'probe_correction_model')![1]).toMatchObject({ provider: 'groq', modelId: 'gpt' });
    expect(m.native.requests).toEqual(['speech groq-whisper-turbo groq', 'correction gpt groq']);
    expect(access()).toBe('GPT-OSS 20B access: Denied');
    expect(m.status()).toBe('Groq refused this key for GPT-OSS 20B.');
    expect(m.key()).toBe('Key: Valid');
    m.native.denyCorrection(false);
    await m.press('Check key');
    expect(access()).toBe('GPT-OSS 20B access: Confirmed');
    expect(m.status()).toMatch(/^Key works, checked at /);
    // The answer belongs to that key.
    m.native.rotate('groq', 'another-key');
    await m.settle();
    expect(access()).toBe('GPT-OSS 20B access: Unchecked');
    expect(m.key()).toBe('Key: Saved · unchecked');
    expect(m.names()).not.toContain('use_hosted_polish');
    expect(m.h.target.querySelector('.active-label')!.closest('button')!.id).toBe('polish-off');
  } finally { await m.h.cleanup(); }
}, 30_000);

const openai = keyAccount('openai-gpt-4o-mini-transcribe');
test('the OpenAI key says what each feature found, and a refused GPT-6 Luna says nothing about speech', async () => {
  const m = await open({ items: { openai: 'openai-key' }, providerKeySaved: { [openai]: true } });
  const access = () => m.editor().querySelector('.key-access')?.textContent;
  const checks = () => m.commands.filter(([name]) => name === 'probe_correction_model');
  try {
    await m.transcription();
    await m.press('Manage key for OpenAI');
    expect(access()).toBeUndefined();
    await m.press('Check key');
    expect(m.key()).toBe('Key: Valid');

    await m.correction('luna');
    await m.press('Manage key for OpenAI');
    expect(m.editor().textContent).toContain('Check key sends one fixed test sentence to OpenAI for GPT-6 Luna. Provider charges may apply. This won’t turn on AI Correction.');
    expect(access()).toBe('GPT-6 Luna access: Unchecked');
    expect(m.button('Compare Groq keys')).toBeUndefined();
    m.native.denyCorrection();
    const gate = m.native.gate('check');
    const check = m.button('Check key')!;
    check.click();
    check.click();
    await m.settle();
    expect(m.status()).toBe('Checking key with OpenAI');
    gate.release();
    await m.settle();
    expect(checks()).toHaveLength(1);
    expect(checks()[0][1]).toMatchObject({ provider: 'openai', modelId: 'luna' });
    expect(m.native.requests).toEqual(['speech openai-gpt-4o-mini-transcribe openai', 'correction luna openai']);
    expect(access()).toBe('GPT-6 Luna access: Denied');
    expect(m.status()).toBe('OpenAI refused this key for GPT-6 Luna.');
    expect(m.key()).toBe('Key: Valid');
    expect(m.text()).toContain('Check or replace the OpenAI key before you allow access.');
    expect(m.button('Allow GPT-6 Luna')).toBeUndefined();

    // Speech has its own answer, so its check does not clear this one.
    await m.press('Open Transcription →');
    await m.at('[data-section="hosted"]');
    await m.press('Manage key for OpenAI');
    await m.press('Check key');
    await m.correction('haiku');
    await m.correction('luna');
    await m.press('Manage key for OpenAI');
    expect(access()).toBe('GPT-6 Luna access: Denied');
    m.native.denyCorrection(false);
    await m.press('Check key');
    expect(access()).toBe('GPT-6 Luna access: Confirmed');
    expect(m.button('Allow GPT-6 Luna')).toBeDefined();
    expect(checks()).toHaveLength(2);
    expect(m.names()).not.toContain('use_hosted_polish');
    expect(m.h.target.querySelector('.active-label')!.closest('button')!.id).toBe('polish-off');
  } finally { await m.h.cleanup(); }
}, 30_000);

const generic = 'Key check failed. Try again.';
const limited = 'OpenAI refused the check. The account may be out of credit, over a spending limit, or sending too many requests.';
/** What a limited check of each hosted model says. */
const limits = {
  gpt: 'Groq refused the check. The account may have reached its rate limit.',
  haiku: 'Anthropic refused the check. The account may have a billing problem, have reached the spending cap of its usage tier, or be sending too many requests.',
  luna: limited
} as const;
const shownLimits = (m: Dashboard) => Object.values(limits).filter(sentence => m.h.window.document.body.textContent.includes(sentence));
test.each([
  { model: 'gpt', name: 'Groq', code: 'check_failed', says: generic },
  { model: 'haiku', name: 'Anthropic', code: 'check_failed', says: generic },
  { model: 'luna', name: 'OpenAI', code: 'check_failed', says: generic },
  { model: 'gpt', name: 'Groq', code: 'check_limited', says: limits.gpt },
  { model: 'haiku', name: 'Anthropic', code: 'check_limited', says: limits.haiku },
  { model: 'luna', name: 'OpenAI', code: 'check_limited', says: limited }
] as const)('a $model check that ends as $code keeps the last answer and turns nothing on', async ({ model, name, code, says }) => {
  const m = await open({ items: { groq: 'speech-key', openai: 'openai-key', anthropic: 'anthropic-key' }, item: 'speech',
    providerKeySaved: { 'groq-whisper-turbo': true, [openai]: true },
    providerKeyStatuses: { 'groq-whisper-turbo': 'valid', [openai]: 'valid' } });
  const access = () => m.editor().querySelector('.key-access')?.textContent.split(': ')[1];
  try {
    await m.correction(model);
    await m.at(`[aria-label$="key for ${name}"]`);
    if (model === 'haiku') await m.press('Find saved key');
    await m.press('Check key');
    expect(m.status()).toMatch(/^Key works, checked at /);
    const saved = m.settings();
    m.native.fail('check', code);
    await m.press('Check key');
    expect(m.names().filter(command => command === 'probe_correction_model')).toHaveLength(2);
    expect(m.status()).toBe(says);
    // One live region says it, and says it once.
    expect(m.text().split(says)).toHaveLength(2);
    expect(shownLimits(m)).toEqual(code === 'check_limited' ? [says] : []);
    expect(m.h.target.querySelector('.check-result')!.getAttribute('role')).toBe('status');
    expect(m.key()).toBe('Key: Valid');
    expect(access()).toBe(model === 'haiku' ? undefined : 'Confirmed');
    expect(m.settings()).toEqual(saved);
    expect(m.names()).not.toContain('use_hosted_polish');
    expect(m.h.target.querySelector('.active-label')!.closest('button')!.id).toBe('polish-off');
  } finally { await m.h.cleanup(); }
}, 30_000);

// Keep: a full account says nothing about the permission. A user who presses Check key during a session
// must not find the correction off, or see it off while Rust still sends text.
test('a limited check leaves GPT-6 Luna in use after exactly one request', async () => {
  const m = await open({ items: { openai: 'openai-key' }, allowed: 'luna', providerKeySaved: { [openai]: true } });
  const inUse = () => m.h.target.querySelector('.active-label')!.closest('button')!.id;
  const shown = () => m.h.target.querySelector('.page-header [role=status]')!.textContent;
  try {
    await m.correction('luna');
    expect([inUse(), shown()]).toEqual(['polish-luna', 'On · GPT-6 Luna']);
    await m.press('Manage key for OpenAI');
    m.native.fail('check', 'check_limited');
    await m.press('Check key');
    expect(m.status()).toBe(limited);
    const checks = m.commands.filter(([name]) => name.startsWith('probe_'));
    expect(checks.map(([name, args]) => [name, args.provider, args.modelId])).toEqual([['probe_correction_model', 'openai', 'luna']]);
    expect([inUse(), shown()]).toEqual(['polish-luna', 'On · GPT-6 Luna']);
    expect(m.text()).toContain('GPT-6 Luna · OpenAI · Final only · Active');
    expect(m.permission()).toBe('openai');
    // Coming back reads the same permission again.
    await m.correction('haiku');
    await m.correction('luna');
    expect(inUse()).toBe('polish-luna');
    expect(m.names().filter(name => /use_hosted|turn_off|revoke/.test(name))).toEqual([]);
  } finally { await m.h.cleanup(); }
}, 30_000);

// Keep: the sentence sends the user to one company's account page, so it names the company that was
// asked. Another model in use, or another model opened meanwhile, may not change it.
test.each([
  ['gpt', 'gpt'], ['gpt', 'haiku'], ['gpt', 'luna'], ['haiku', 'gpt'], ['haiku', 'haiku'], ['haiku', 'luna'],
  ['luna', 'gpt'], ['luna', 'haiku']
] as const)('a limited %s check names its own company and leaves %s in use', async (model, allowed) => {
  const m = await open({ items: { groq: 'speech-key', openai: 'openai-key', anthropic: 'anthropic-key' }, item: 'speech', allowed,
    providerKeySaved: { 'groq-whisper-turbo': true, [openai]: true } });
  const inUse = () => m.h.target.querySelector('.active-label')!.closest('button')!.id;
  const access = () => m.native.snapshot().entries.map(entry => entry.access);
  const edit = () => m.at(`[aria-label$="key for ${{ gpt: 'Groq', haiku: 'Anthropic', luna: 'OpenAI' }[model]}"]`);
  try {
    // An Anthropic key has no marker in settings, so the native side has to report it as saved.
    m.native.rotate('anthropic', 'anthropic-key');
    await m.correction(model);
    await edit();
    await m.press('Check key');
    const before = access();
    expect(before).toContain('confirmed');
    m.native.fail('check', 'check_limited');
    await m.press('Check key');
    expect(m.status()).toBe(limits[model]);
    expect(shownLimits(m)).toEqual([limits[model]]);

    // An answer that comes back after the user opened another model belongs to neither page.
    const gate = m.native.gate('check');
    m.button('Check key')!.click();
    await gate.entered;
    const other = model === 'gpt' ? 'haiku' : 'gpt';
    await m.correction(other);
    gate.release();
    await m.settle();
    expect(shownLimits(m)).toEqual([]);
    await m.correction(model);
    await edit();
    expect(shownLimits(m)).toEqual([]);

    const checks = m.commands.filter(([name]) => name.startsWith('probe_'));
    expect(checks.map(([name, args]) => [name, args.provider, args.modelId]))
      .toEqual(Array(3).fill(['probe_correction_model', hostedProviders[model], model]));
    expect(access()).toEqual(before);
    expect(inUse()).toBe(`polish-${allowed}`);
    expect(m.permission()).toBe(hostedProviders[allowed]);
    expect(m.names().filter(name => /use_hosted|turn_off|revoke/.test(name))).toEqual([]);
  } finally { await m.h.cleanup(); }
}, 30_000);

// Keep: dictated text goes to OpenAI only after Allow and Use on Luna. Everything a user does with the
// same key for speech, and a permission for another company, must leave AI Correction as it was.
test.each([
  ['nothing', undefined], ['GPT-OSS 20B', 'gpt'], ['Haiku 5.5', 'haiku']
] as const)('only Allow and Use turn GPT-6 Luna on, with %s allowed', async (_, allowed) => {
  const m = await open({ items: { groq: 'speech-key', anthropic: 'anthropic-key' }, item: 'speech', allowed,
    providerKeySaved: { 'groq-whisper-turbo': true } });
  const expectUnchanged = () => {
    expect(m.names().filter(name => /use_hosted|turn_off|revoke/.test(name))).toEqual([]);
    expect(m.permission()).toBe(allowed && hostedProviders[allowed]);
  };
  const row = () => m.h.target.querySelector('.active-label')!.closest('button')!.id;
  try {
    await m.transcription();
    await m.press('Add key for OpenAI');
    await add(m, 'openai-key');
    await m.press('Check key');
    await m.press('Use model GPT-Transcribe');
    expect(m.settings().providerId).toBe('openai-gpt-4o-mini-transcribe');
    expectUnchanged();
    await m.correction('luna');
    expect(m.button('Allow GPT-6 Luna')).toBeDefined();
    expect(m.button('Use GPT-6 Luna')).toBeUndefined();
    await m.press('Manage key for OpenAI');
    await m.press('Check key');
    expect(m.native.requests).toEqual(['speech openai-gpt-4o-mini-transcribe openai', 'correction luna openai']);
    expect(row()).toBe(`polish-${allowed ?? 'off'}`);
    expectUnchanged();
    await m.h.unmount();
    m.h.mount({ initialState: { tab: 'settings' } });
    await m.settle();
    await m.correction('luna');
    expect(m.button('Use GPT-6 Luna')).toBeUndefined();
    expect(row()).toBe(`polish-${allowed ?? 'off'}`);
    expect(m.native.requests).toHaveLength(2);
    expectUnchanged();
  } finally { await m.h.cleanup(); }
}, 30_000);

test.each([
  ['Confirmed', 'Key: Valid'], ['Denied', 'Key: Invalid']
])('an Anthropic check that comes back %s shows %s, because the key has no other use', async (answer, key) => {
  const m = await open({ items: { anthropic: 'anthropic-key' } });
  try {
    await m.correction('haiku');
    await m.press('Add key for Anthropic');
    await m.press('Find saved key');
    m.native.denyCorrection(answer === 'Denied');
    await m.press('Check key');
    expect(m.key()).toBe(key);
    expect(m.editor().querySelector('.key-access')).toBeNull();
    expect(m.native.requests).toEqual(['correction haiku anthropic']);
    expect(!!m.button('Allow Haiku 5.5')).toBe(answer === 'Confirmed');
  } finally { await m.h.cleanup(); }
}, 30_000);

test('Save asks again when it finds a key Echo did not know about, and Cancel leaves that key', async () => {
  const m = await open({ items: { deepgram: 'existing-key' } });
  try {
    await m.transcription();
    await m.press('Add key for Deepgram');
    await add(m, 'pasted-key');
    expect(m.dialog()!.textContent).toContain('Replace the saved Deepgram key in Keychain?');
    expect(m.native.writes).toEqual([]);
    await m.press('Cancel');
    expect(m.native.store.get('deepgram')).toBe('existing-key');
    expect(m.field()!.value).toBe('pasted-key');
    await m.press('Replace key');
    await m.press('Replace saved key');
    expect(m.native.writes).toEqual(['replace deepgram']);
    expect(m.native.store.get('deepgram')).toBe('pasted-key');
    expect(m.field()!.value).toBe('');
  } finally { await m.h.cleanup(); }
}, 30_000);

test('a key operation can be cancelled before it commits, and a refused or uncertain one says what to do', async () => {
  const m = await open({ items: { openai: 'old-key' }, providerKeySaved: { [keyAccount('openai-gpt-4o-mini-transcribe')]: true } });
  try {
    await m.transcription();
    await m.press('Manage key for OpenAI');
    const gate = m.native.gate('inspect');
    await m.type('new-key');
    await m.press('Replace key');
    await m.press('Replace saved key');
    expect(m.status()).toBe('Checking OpenAI key…');
    await m.press('Cancel');
    expect(m.status()).toBe('Cancelling OpenAI key…');
    gate.release();
    await m.settle();
    expect(m.status()).toBe('Cancelled. The key didn’t change.');
    expect(m.native.writes).toEqual([]);

    m.native.fail('inspect', 'io_failed');
    await m.press('Remove key');
    await m.press('Remove saved key');
    expect(m.key()).toBe('Key: Unavailable');
    expect(m.status()).toBe('Echo couldn’t read the OpenAI key. Check access to Keychain and try again.');
    m.native.heal();
    m.native.fail('remove', 'unconfirmed');
    await m.press('Remove key');
    await m.press('Remove saved key');
    expect(m.status()).toBe('Echo couldn’t confirm deletion of your OpenAI key. Check your system credential store.');
    m.native.heal();
    m.native.fail('save', 'unconfirmed');
    await m.type('new-key');
    await m.press('Replace key');
    await m.press('Replace saved key');
    expect(m.status()).toBe('Echo couldn’t confirm the new OpenAI key. The saved key may have changed. Paste your key and save it again.');
    expect(m.field()!.value).toBe('');
    expect(m.h.target.innerHTML).not.toContain('new-key');
    expect(m.native.store.get('openai')).toBe('old-key');
  } finally { await m.h.cleanup(); }
}, 30_000);

// Keep: Echo ends a permission before a key operation can be cancelled. Cancelled may not read as
// though AI Correction were still on, or name a permission that never ended.
test.each([
  { model: 'gpt', name: 'Groq', other: 'haiku' }, { model: 'haiku', name: 'Anthropic', other: 'gpt' }
] as const)('a cancelled $name change says that its AI Correction permission ended, and only then', async ({ model, name, other }) => {
  const items = { groq: 'speech-key', anthropic: 'anthropic-key' };
  async function cancel(m: Dashboard, step: string, begin: () => Promise<void>) {
    const gate = m.native.gate(step);
    await begin();
    await m.press('Cancel');
    gate.release();
    await m.settle();
    return m.status();
  }
  const unchanged = 'Cancelled. The key didn’t change.';
  const ended = `${unchanged} AI Correction permission for ${name} ended.`;
  for (const allowed of [model, other]) {
    const m = await open({ items, item: 'speech', allowed, providerKeySaved: { 'groq-whisper-turbo': true } });
    const twice = (first: string, second: string) => async () => {
      await m.press(first);
      await m.press(second);
    };
    try {
      await m.correction(model);
      await m.at(`[aria-label$="key for ${name}"]`);
      if (model === 'gpt') {
        // A comparison keeps the permission, also when it is cancelled.
        expect(await cancel(m, 'compare', twice('Compare Groq keys', 'Compare Groq keys'))).toBe(unchanged);
        expect(m.permission()).toBe(hostedProviders[allowed]);
      }
      const change = model === 'gpt' ? twice('Remove key', 'Remove saved key') : () => m.press('Find saved key');
      expect(await cancel(m, 'inspect', change)).toBe(allowed === model ? ended : unchanged);
      expect(m.permission()).toBe(allowed === model ? undefined : hostedProviders[allowed]);
      // Nothing is left to end the next time.
      expect(await cancel(m, 'inspect', change)).toBe(unchanged);
      expect(m.native.writes).toEqual([]);
      expect(Object.fromEntries(m.native.store)).toEqual(items);
    } finally { await m.h.cleanup(); }
  }
}, 30_000);

// Keep: once the choice has committed, both features use it, so a later failure is not a failed comparison.
test('a failure after a Groq choice says that the choice took effect', async () => {
  const m = await open({ items: both, providerKeySaved: { 'groq-whisper-turbo': true } });
  try {
    await m.correction('gpt');
    await m.press('Manage key for Groq');
    await compare(m);
    m.native.failAfter('choose', 'unconfirmed');
    await m.press('Use AI Correction key');
    expect(m.native.snapshot().groqItem).toBe('legacy');
    expect(m.status()).toBe('Transcription and AI Correction now use the Groq key from AI Correction. Echo couldn’t save the key’s status. Select Check key to test it.');
    m.native.heal();
    await m.press('Check key');
    expect(m.native.requests).toEqual(['correction gpt polish-groq']);
  } finally { await m.h.cleanup(); }
}, 30_000);

test('leaving the page or starting a dictation clears the draft and the question it belongs to', async () => {
  const m = await open();
  try {
    for (const reason of ['page', 'card', 'recording'] as const) {
      await m.transcription();
      if (!m.field()) await m.press('Add key for Groq');
      const field = await m.type('draft-key');
      await m.press('Save key');
      const confirm = m.button('Save to Keychain')!;
      if (reason === 'page') m.h.target.querySelector<HTMLButtonElement>('nav [aria-label="Settings"]')!.click();
      if (reason === 'card') {
        await m.press('Cancel');
        expect(field.value).toBe('draft-key');
        m.button('Add key for OpenAI')!.click();
      }
      if (reason === 'recording') await m.phase('recording');
      confirm.click();
      await m.settle();
      expect(field.value).toBe('');
      expect(m.dialog()).toBeNull();
      await m.phase('idle');
    }
    expect(m.native.reads).toEqual([]);
    expect(m.native.writes).toEqual([]);
  } finally { await m.h.cleanup(); }
}, 30_000);
