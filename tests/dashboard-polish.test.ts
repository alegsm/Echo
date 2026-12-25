import { expect, test } from 'bun:test';
import type { Element, HTMLButtonElement, HTMLInputElement } from 'happy-dom';
import { defaultSettings, type EchoSettings } from '../src/lib/core/settings';
import type { LocalModelId, PolishEnvelope, PolishRow } from '../src/lib/runtime/desktop/polish-client';
import type { CredentialSnapshot, CredentialEntry } from '../src/lib/runtime/desktop/provider-credentials-client';
import { hostedProviders } from '../src/lib/ui/dashboard/panels/polish-catalog';
import { clientHarness } from './helpers/mount-svelte';
import { companies } from './helpers/native-keys';

const groq = 'groq-whisper-turbo';
const openai = 'openai-gpt-4o-mini-transcribe';
const storage = 'Echo asks OpenAI not to store the request. OpenAI may still keep it in abuse-monitoring logs for up to 30 days.';
/** What each hosted model's disclosure says its provider may keep. */
const kept = {
  gpt: 'Groq says it does not keep this text by default, but may log it for up to 30 days to fix errors or investigate abuse.',
  haiku: 'Anthropic says it deletes this text within 30 days, but may keep it for up to 2 years to enforce its usage policy.',
  luna: storage
} as const;
const event = 'echo-polish-status';
const read = 'get_polish_status';
const importLocation = '~/Library/Application Support/app.echostt.desktop/polish/import';
function uuid(sequence: number, prefix = '0') {
  return `00000000-0000-4000-8000-${prefix}${String(sequence).padStart(11, '0')}`;
}

type Options = Partial<PolishRow> & {
  id?: LocalModelId;
  other?: Partial<PolishRow>;
  selected?: boolean;
  operationId?: string;
  archiveBytes?: number;
};
function status(sequence: number, state: PolishRow['state'], options: Options = {}): PolishEnvelope {
  const { id = 'onivo', other = {}, selected = state === 'active', operationId = null,
    archiveBytes = state === 'unavailable' ? 0 : 17281988, ...changes } = options;
  function row(model: LocalModelId): PolishRow {
    const phase = model === id ? state : other.state ?? (state === 'unavailable' ? state : 'missing');
    return {
      generation: uuid(sequence, model === 'onivo' ? '2' : '3'), state: phase,
      installed: ['installed', 'starting', 'active', 'stopping', 'removing'].includes(phase),
      downloadedBytes: 0, totalBytes: 0, modelBytes: model === 'onivo' ? 529289408 : 484219808,
      runtimeBytes: 35006808, errorCode: phase === 'unavailable' ? 'unsupported_platform' : null,
      ...(model === id ? changes : other)
    };
  }
  const models = { onivo: row('onivo'), s1: row('s1') };
  const onivo = models.onivo;
  const activeModelId = onivo.state === 'active' ? 'onivo' : models.s1.state === 'active' ? 's1' : null;
  const selectedModelId = selected ? id : activeModelId;
  const phase = onivo.state;
  const setup = phase === 'verifying' || phase === 'downloading';
  return {
    sequence, hosted: null, generation: uuid(sequence), models, selectedModelId, activeModelId, archiveBytes,
    operationId, operationModelId: operationId ? id : null,
    state: setup ? 'setting_up' : phase === 'partial' ? 'missing' : phase,
    selected: selectedModelId === 'onivo', installed: onivo.installed,
    progress: setup ? Math.floor(100 * onivo.downloadedBytes / onivo.totalBytes) : null,
    modelBytes: onivo.modelBytes, runtimeBytes: onivo.runtimeBytes,
    importLocation: state === 'unavailable' ? null : importLocation,
    errorCode: onivo.errorCode === 'download_invalid' ? 'invalid_files' : onivo.errorCode
  };
}
function transfer(sequence: number, percent: number, operationId: string) {
  return status(sequence, percent === 100 ? 'verifying' : 'downloading', {
    operationId, downloadedBytes: percent * 5_000_000, totalBytes: 500_000_000
  });
}
const unsupported = status(0, 'unavailable');
type Native = {
  tab?: 'history' | 'settings' | 'polish';
  preferences?: () => Promise<unknown>;
  save?: (args: Record<string, unknown>) => Promise<unknown>;
  preview?: (args: Record<string, unknown>) => Promise<unknown>;
  verify?: () => Promise<PolishEnvelope>;
  listen?: () => Promise<void>;
  listenKeys?: () => Promise<void>;
  keys?: (command: string, args: Record<string, unknown>) => Promise<CredentialSnapshot>;
  reply?: (command: string) => Promise<PolishEnvelope>;
};
const keyEvent = 'echo-provider-credentials';
const keyRead = 'get_provider_credentials';
/** The user has chosen the Transcription item, and both providers have a saved key. */
function keys(sequence = 0, changes: Partial<CredentialEntry> = {}): CredentialSnapshot {
  const entries = companies.map((provider, index): CredentialEntry => ({
    provider, presence: 'unknown', generation: uuid(index, '4'), access: 'unchecked',
    saved: provider === 'groq' || provider === 'anthropic'
  }));
  const row = entries.find(e => e.provider === (changes.provider ?? 'groq'))!;
  Object.assign(row, changes, sequence ? { generation: uuid(sequence, '9') } : {});
  return { sequence, entries, groqItem: 'speech', comparison: null, operation: null, errorCode: null };
}
const grant = { modelId: 'gpt', provider: 'groq', active: true,
  credentialGeneration: uuid(1, '9'), grantId: uuid(1, 'a') } as const;

function promptFixture(args: Record<string, unknown>) {
  const eligible = args.modelId !== 's1' || args.language === 'en';
  return {
    low: 'Keep the original words.', medium: 'Honor explicit repairs.', customCapacity: 337,
    language: args.language === 'en' ? 'english' : 'spanish', eligible,
    system: eligible ? String(args.custom ?? args.strength) + ' / ' + args.language : null,
    userTemplate: !eligible ? null : args.modelId === 's1'
      ? '[Styling: formal] [Structure: prose] [Context: general]\n<dictation>' : '{"dictation":"<dictation>"}'
  };
}

async function mount(native: Native = {}, initial: Partial<EchoSettings> = {}) {
  const h = await clientHarness(new URL('../src/lib/ui/dashboard/DashboardApp.svelte', import.meta.url));
  const callbacks = new Map<number, (value: unknown) => void>();
  const listeners = new Map<string, number>();
  const calls: [string, unknown][] = [];
  const commands: string[] = [];
  const correctionCalls: [string, Record<string, unknown>][] = [];
  let currentStatus = unsupported;
  let verifying = false;
  function observe(next: PolishEnvelope) {
    if (next.sequence >= currentStatus.sequence) currentStatus = next;
    return next;
  }
  const keyCalls: [string, unknown][] = [];
  let sequence = 1, revision = 1, callbackId = 0;
  let settings: EchoSettings = { ...defaultSettings, languageMode: 'fixed', language: 'es', providerKeySaved: { [groq]: true }, ...initial };
  let presence: Promise<Record<string, boolean>> | undefined;
  const snapshot = { mode: 'desktop', state: 'idle', activeProviderId: settings.providerId, activeShortcut: 'Fn' };
  const granted = { granted: true, status: 'authorized', message: '' };
  Object.assign(h.window, {
    __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener() {} },
    __TAURI_INTERNALS__: {
      metadata: { currentWindow: { label: 'dashboard' } },
      transformCallback(fn: (value: unknown) => void) { callbacks.set(++callbackId, fn); return callbackId; },
      unregisterCallback(id: number) { callbacks.delete(id); },
      async invoke(command: string, args: { event: string; handler: number }) {
        if (command.startsWith('plugin:event|')) {
          if (args.event === keyEvent) {
            keyCalls.push([command, keyEvent]);
            if (command.endsWith('|listen')) await native.listenKeys?.();
          }
          if (args.event === event) {
            calls.push([command, event]);
            if (command.endsWith('|listen')) {
              currentStatus = unsupported;
              verifying = false;
              await native.listen?.();
            }
          }
          if (command.endsWith('|listen')) listeners.set(args.event, args.handler);
          return args.handler;
        }
        // Track the preference read and its closing status snapshot separately
        // from model setup. Older command replies cannot roll back native status.
        if (command === 'get_polish_preferences') {
          correctionCalls.push([command, args]);
          const preferences = native.preferences ? await native.preferences() : { revision: 0, strength: 'low', custom: null };
          verifying = true;
          return preferences;
        }
        if (command === read && verifying) {
          verifying = false;
          correctionCalls.push([command, args]);
          return native.verify ? observe(await native.verify()) : currentStatus;
        }
        if (command === 'preview_polish_prompt' || command === 'save_polish_preferences') {
          correctionCalls.push([command, args]);
          if (command === 'save_polish_preferences') return native.save?.(args);
          return native.preview ? native.preview(args) : promptFixture(args);
        }
        commands.push(command);
        if (/provider_credential|groq_key|probe_correction_model/.test(command)) {
          keyCalls.push([command, 'apiKey' in args ? { ...args, apiKey: '<redacted>' } : args]);
          return native.keys ? native.keys(command, args) : keys();
        }
        if (/polish|onivo/.test(command)) {
          calls.push([command, args]);
          return observe(native.reply ? await native.reply(command) : unsupported);
        }
        switch (command) {
          case 'plugin:window|is_maximized': return false;
          case 'get_desktop_runtime_snapshot': return { sequence, snapshot };
          case 'get_persisted_settings': return { revision, settings };
          case 'list_microphone_inputs': return [];
          case 'get_desktop_permissions': return { platform: 'macos', microphone: granted, accessibility: granted, input_monitoring: granted };
          case 'get_launch_at_login_status': return { registered: false };
          case 'get_diagnostic_context': return { logFilePath: 'fixture' };
          case 'provider_api_key_presence': return presence ?? settings.providerKeySaved;
          case 'list_persisted_history': return { records: [], totalCount: 0, revision: 1, cleanupStatus: 'complete' };
          default: throw new Error('Unavailable');
        }
      }
    }
  });
  async function settle() {
    h.settleEvents();
    for (let i = 0; i < 60; i++) await Promise.resolve();
    h.flush();
  }
  function emit(event: string, payload: unknown) {
    callbacks.get(listeners.get(event)!)!({ payload });
  }
  const button = (selector: string) => h.target.querySelector<HTMLButtonElement>(selector)!;
  const action = (text: string) => [...h.target.querySelectorAll<HTMLButtonElement>('#polish-details button')]
    .find(node => node.textContent.trim().startsWith(text));
  async function click(selector: string) {
    const node = selector.startsWith('!') ? action(selector.slice(1)) : button(selector);
    if (!node) throw new Error('Missing control ' + selector + ' in ' + h.target.querySelector('main')?.textContent);
    node.focus();
    node.click();
    await settle();
  }
  /** Answers the open dialog. */
  async function answer(text: string) {
    const node = [...h.target.querySelectorAll<HTMLButtonElement>('dialog[open] button')].find(b => b.textContent.trim() === text);
    if (!node) throw new Error('Missing answer ' + text);
    node.focus();
    node.click();
    await settle();
  }
  h.mount({ initialState: { tab: native.tab ?? 'settings' } });
  await settle();
  return {
    h, answer, question: () => h.target.querySelector('dialog[open] #key-dialog-text')?.textContent, commands, calls, keyCalls, correctionCalls, settle, click, button, action,
    emitKeys: (value: CredentialSnapshot) => emit(keyEvent, value),
    draft(value: string) {
      const field = h.target.querySelector<HTMLInputElement>('input[type=password]')!;
      field.value = value;
      field.dispatchEvent(new h.window.Event('input', { bubbles: true }));
      return field;
    },
    emitStatus: (value: PolishEnvelope) => emit(event, observe(value)),
    async publish(value: PolishEnvelope) { emit(event, observe(value)); await settle(); },
    open: () => click('nav [aria-label="AI Correction"]'),
    settings: () => click('nav [aria-label="Settings"]'),
    summary: () => h.target.querySelector('.page-header [role=status]')!.textContent,
    orbs: () => h.target.querySelectorAll('.page-header [role=status] [aria-hidden=true] canvas:not(.shell-light)').length,
    inspect: (id: string) => click('#polish-' + id),
    press: (text: string) => click('!' + text),
    detail: () => h.target.querySelector('#polish-details')!.textContent,
    active: () => h.target.querySelector('button:has(.active-label)')?.id,
    focus: () => h.window.document.activeElement,
    expectStatusFocus() {
      expect(h.window.document.activeElement?.matches('#polish-details [role=status]')).toBeTrue();
    },
    state(state: string) { emit('echo-desktop-state', { sequence: ++sequence, snapshot: { ...snapshot, state } }); },
    credentials(next?: typeof presence) { presence = next; emit('echo-credentials-updated', {}); },
    async commit(patch: Partial<EchoSettings>) {
      settings = { ...settings, ...patch };
      emit('echo-settings-committed', { revision: ++revision, changedFields: Object.keys(patch) });
      await settle();
    }
  };
}

test('AI Correction has its own destination and passive catalog with keyboard access to details and Transcription', async () => {
  const m = await mount();
  try {
    expect(m.calls).toEqual([]);
    await m.open();
    const before = [...m.commands];
    expect(m.focus() === m.button('nav [aria-label="AI Correction"]')).toBeTrue();
    expect(m.button('nav [aria-current="page"]').getAttribute('aria-label')).toBe('AI Correction');
    expect(m.h.target.querySelector('main h1')?.textContent).toBe('AI Correction');
    expect(m.h.target.querySelector('main')?.textContent).not.toContain('Back to Settings');
    const models = ['Off', 'ONIVO v2', 'S1-mini by Superwhisper', 'GPT-OSS 20B', 'Haiku 5.5', 'GPT-6 Luna'];
    const rows = [...m.h.target.querySelectorAll<HTMLButtonElement>('button[aria-controls="polish-details"]')];
    expect(rows).toHaveLength(6);
    expect(rows.filter(row => row.textContent.includes('Later'))).toHaveLength(0);
    expect(m.h.target.querySelector('.intro')?.textContent).toMatch(/after Replacements.*local.*live preview.*hosted.*final text/i);
    for (const [index, row] of rows.entries()) {
      expect(row.textContent).toContain(models[index]);
      await m.click('#' + row.id);
      expect(m.h.target.querySelectorAll('[aria-pressed=true]')).toHaveLength(1);
      expect(row.getAttribute('aria-pressed')).toBe('true');
      expect(m.active()).toBe('polish-off');
      expect(m.detail()).toContain(models[index]);
      if (index >= 1 && index <= 2) expect(m.detail()).toContain('unavailable');
      if (index < 3) expect(m.detail()).toContain('$0');
      if (index >= 3) expect(m.action(row.id === 'polish-luna' ? 'Add key' : 'Manage key')).toBeTruthy();
      expect(m.detail()).not.toMatch(/Download|Use ONIVO|Set up ONIVO|Allow Groq|Use GPT-OSS|Revoke consent/);
    }
    await m.inspect('haiku');
    await m.click('#polish-haiku + button');
    expect(m.focus()?.id).toBe('polish-title');
    await m.press('↑ Back');
    expect(m.focus()?.id).toBe('polish-haiku');
    expect(m.commands).toEqual(before);
    expect(m.summary()).toContain('Off');
    await m.settings();
    expect(m.focus() === m.button('nav [aria-label="Settings"]')).toBeTrue();
    expect(m.h.target.querySelector<import('happy-dom').HTMLSelectElement>('select#transcription-language')?.value).toBe('es');
    await m.open();
    await m.click('.dashboard-status');
    expect(m.focus()?.id).toBe('settings-permissions');
    const main = m.h.target.querySelector('main')!;
    main.scrollTop = 200;
    await m.open();
    expect(main.scrollTop).toBe(0);
    await m.inspect('gpt');
    expect(m.detail()).toContain('Key: Saved · unchecked');
    await m.press('Open Transcription');
    expect(m.focus()?.textContent).toBe('Transcription');
    expect(m.button('nav [aria-current="page"]').getAttribute('aria-label')).toBe('Transcription');
    await m.click('.dashboard-status');
    expect(m.focus()?.id).toBe('settings-permissions');
    for (const label of ['History', 'Phrasebook', 'Settings']) {
      await m.click('nav [aria-label="' + label + '"]');
      expect(m.h.target.querySelector('main h1')?.textContent).toBe(label);
      expect(m.h.target.querySelectorAll('nav [aria-current]')).toHaveLength(1);
      expect(m.button('nav [aria-current="page"]').getAttribute('aria-label')).toBe(label);
    }
    await m.click('.setup-entry');
    expect(m.h.target.querySelector('nav [aria-current]')).toBeNull();
    expect(m.focus()?.textContent).toBe('Welcome to Echo');
    // Coming back in a new window reads the same metadata and nothing else.
    await m.h.unmount();
    m.h.mount({ initialState: { tab: 'polish' } });
    await m.settle();
    await m.inspect('gpt');
    await m.press('Manage key');
    await m.inspect('haiku');
    await m.press('Manage key');
    expect(m.commands).toContain('provider_api_key_presence');
    expect(m.keyCalls.filter(([command]) => !command.startsWith('plugin:'))
      .every(([command]) => command === keyRead)).toBeTrue();
    expect(m.commands.filter(command =>
      /update_persisted_settings|probe_|download|install_|find_|inspect_|save_|remove_|compare_|choose_|use_hosted/.test(command))).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('sample estimates share edits, preserve fractional cents and reject unsafe calculations', async () => {
  const m = await mount();
  const amount = () => m.h.target.querySelector('output')?.textContent;
  const fields = () => m.h.target.querySelectorAll<HTMLInputElement>('#polish-details input');
  function expectInvalid(...indices: number[]) {
    expect(fields()).toHaveLength(3);
    fields().forEach((field, index) => {
      const invalid = indices.includes(index);
      expect(field.getAttribute('aria-invalid') === 'true').toBe(invalid);
      expect(field.getAttribute('aria-describedby')).toBe(invalid ? 'sample-error' : null);
    });
  }
  async function edit(index: number, value: string) {
    const input = fields()[index];
    input.value = value;
    input.dispatchEvent(new m.h.window.Event('input', { bubbles: true }));
    await m.settle();
  }
  try {
    await m.open();
    const before = [...m.commands];
    const prices = {
      gpt: ['0.087', 'Groq pricing · Dec 19, 2026 USD per 1M tokens · $0.17 in / $0.36 out'],
      haiku: ['0.08', 'Anthropic pricing · Dec 19, 2026 · Short prompts USD per 1M tokens · $0.10 in / $0.50 out'],
      luna: ['0.08', 'OpenAI pricing · Dec 22, 2026 USD per 1M tokens · $0.10 in / $0.50 out']
    };
    expect(Object.keys(prices)).toEqual(Object.keys(hostedProviders));
    for (const [model, [usd, note]] of Object.entries(prices)) {
      await m.inspect(model);
      expect(amount()).toBe('$' + usd);
      expect(m.h.target.querySelector('.cost > p:last-child')!.textContent.replace(/\s+/g, ' ')).toBe(note);
    }
    await edit(0, '1');
    await edit(1, '1');
    await edit(2, '0');
    await m.inspect('onivo');
    expect(amount()).toBe('$0');
    await m.inspect('gpt');
    expect(amount()).toBe('$0.00000017');
    for (const value of ['', '-1', '1.2', 'Infinity', '1e6', '9007199254740992']) {
      await edit(0, value);
      expect(amount()).toBeUndefined();
      expect(m.h.target.querySelector('#sample-error')).toBeTruthy();
      expectInvalid(0);
    }
    await edit(1, '-1');
    expectInvalid(0, 1);
    await edit(0, '9007199254740991');
    expectInvalid(1);
    await edit(1, '1');
    expect(amount()).toBeUndefined();
    expect(m.h.target.querySelector('#sample-error')).toBeTruthy();
    expectInvalid(0, 1, 2);
    await edit(0, '0');
    expectInvalid();
    expect(m.h.target.querySelector('#sample-error')).toBeNull();
    expect(amount()).toBe('$0.00');
    expect(m.commands).toEqual(before);
    await m.settings();
    await m.open();
    expect(m.button('#polish-gpt').getAttribute('aria-pressed')).toBe('true');
    expect(fields()[0].value).toBe('0');
    expect(amount()).toBe('$0.00');
  } finally { await m.h.cleanup(); }
});

test('installation, verification, selection, Stop and confirmed removal are independent', async () => {
  const native: Native = { reply: async () => status(0, 'missing') };
  const m = await mount(native);
  const publish = m.emitStatus;
  try {
    await m.open();
    const before = [...m.commands];
    await m.inspect('onivo');
    native.reply = async () => transfer(1, 57, 'setup');
    await m.press('Download');
    expect(m.detail()).toContain('57%');
    m.expectStatusFocus();
    native.reply = async () => status(2, 'missing');
    await m.press('Cancel');
    m.expectStatusFocus();
    native.reply = async () => { throw new Error('private'); };
    await m.press('Download');
    expect(m.detail()).toContain('unavailable');
    expect(m.detail()).not.toContain('private');
    native.reply = async () => ({ ...status(3, 'missing'), hosted: grant });
    await m.press('Retry');
    expect(m.active()).toBe('polish-gpt');
    native.reply = async () => ({ ...transfer(4, 100, 'setup2'), hosted: grant });
    await m.press('Download');
    expect(m.detail()).toContain('Verifying');
    const summary = m.h.target.querySelector('#polish-details [role=status]')!.textContent;
    expect(summary).toContain('GPT-OSS 20B');
    expect(summary).toContain('Verifying');
    expect(m.summary()).toContain('GPT-OSS 20B');
    expect(m.summary()).toContain('Verifying');
    await m.inspect('gpt');
    native.reply = async () => ({ ...transfer(5, 100, 'setup2'), hosted: { ...grant, active: false } });
    await m.press('Turn off');
    expect(m.active()).toBe('polish-off');
    await m.inspect('onivo');
    expect(m.action('Cancel')).toBeTruthy();
    publish(status(6, 'failed', { errorCode: 'invalid_files' }));
    await m.settle();
    expect(m.detail()).toContain('Verification failed');
    expect(m.action('Use')).toBeUndefined();
    native.reply = async () => status(7, 'missing');
    await m.press('Recheck');
    native.reply = async () => status(8, 'installed');
    await m.press('Download');
    expect(m.active()).toBe('polish-off');
    native.reply = async () => status(9, 'active');
    await m.press('Use');
    expect(m.active()).toBe('polish-onivo');
    native.reply = async () => status(10, 'installed', { selected: true });
    await m.press('Stop');
    expect(m.active()).toBe('polish-onivo');
    expect(m.detail()).toContain('Verified');
    expect(m.action('Remove')).toBeUndefined();
    expect(m.commands.slice(before.length)).toEqual(['download_polish_model', 'cancel_polish', 'download_polish_model', read, keyRead,
      'download_polish_model', 'turn_off_polish', read, keyRead, 'download_polish_model', 'use_polish_model', 'stop_polish_model']);
    expect(m.summary()).toContain('ONIVO stopped');
    const previous = m.commands.length;
    await m.settings();
    const afterBack = [...m.commands];
    // Settings may repeat its initial reads on remount.
    const remountReads = afterBack.slice(previous);
    expect(remountReads).toContain('list_microphone_inputs');
    for (const command of remountReads) {
      if (command !== 'list_microphone_inputs') expect(command).toStartWith('get_');
      expect(before).toContain(command);
    }
    await m.open();
    await m.inspect('off');
    expect(m.active()).toBe('polish-onivo');
    native.reply = async () => status(11, 'installed');
    await m.press('Turn off');
    await m.inspect('onivo');
    await m.press('Remove');
    m.state('requesting_microphone');
    m.state('idle');
    await m.settle();
    expect(m.action('Confirm removal')).toBeUndefined();
    await m.press('Remove');
    native.reply = async () => status(12, 'missing');
    await m.press('Confirm removal');
    publish(transfer(3, 92, 'old'));
    await m.settle();
    expect(m.action('Download')).toBeTruthy();
    expect(m.calls.at(-1)).toEqual(['remove_polish_model', proof(11)]);
    expect(m.detail()).not.toMatch(/92%|Verified/);
    expect(m.commands.slice(afterBack.length)).toEqual([read, keyRead, 'turn_off_polish', 'remove_polish_model']);
  } finally { await m.h.cleanup(); }
});

test('a missing key leaves setup available without a local engine', async () => {
  const m = await mount({ keys: async () => ({ ...keys(), groqItem: null }) }, { transcriptionSource: 'local', providerKeySaved: {} });
  try {
    await m.open();
    await m.inspect('onivo');
    expect(m.action('Download')).toBeUndefined();
    expect(m.detail()).toContain('engine is unavailable');
    await m.inspect('gpt');
    expect(m.detail()).toContain('Key: Missing');
    expect(m.action('Allow')).toBeUndefined();
    expect(m.action('Add key')?.disabled).toBeFalse();
    expect(m.commands).not.toContain('provider_api_key_presence');
  } finally { await m.h.cleanup(); }
});

test('dictation locks every phase and stale results stay discarded across idle and remount', async () => {
  const late = Promise.withResolvers<PolishEnvelope>();
  const m = await mount({ reply: async command => command === read ? status(0, 'missing') : late.promise });
  const publish = m.emitStatus;
  try {
    await m.open();
    await m.inspect('onivo');
    await m.press('Download');
    publish(transfer(1, 0, 'setup'));
    for (const phase of ['requesting_microphone', 'recording', 'stopping', 'transcribing', 'inserting']) {
      m.state(phase);
      await m.settle();
      expect(m.action('Cancel')?.disabled).toBe(true);
      await m.inspect('gpt');
      expect(m.action('Manage key')?.disabled).toBe(true);
      expect(m.action('Allow')?.disabled).toBe(true);
      await m.inspect('onivo');
    }
    m.state('idle');
    publish(status(2, 'missing'));
    await m.settle();
    expect(m.action('Download')?.disabled).toBe(false);
    await m.settings();
    await m.open();
    late.reject(new Error('stale failure'));
    await m.settle();
    expect(m.detail()).not.toContain('failed');
    await m.inspect('gpt');
    expect(m.action('Manage key')?.disabled).toBeFalse();
  } finally { await m.h.cleanup(); }
});

test('only AI Correction subscribes to native AI Correction before reading, and browsing never mutates it', async () => {
  const m = await mount({ tab: 'history', reply: async () => status(0, 'missing') });
  try {
    expect(m.calls).toEqual([]);
    await m.settings();
    expect(m.calls).toEqual([]);
    await m.open();
    expect(m.calls).toEqual([['plugin:event|listen', event], [read, {}]]);
    const before = [...m.commands];
    await m.open();
    await m.inspect('onivo');
    for (const [id, transfer, installed] of [['onivo', '546.6 MB', '564 MB'], ['s1', '501.5 MB', '519 MB']]) {
      await m.inspect(id);
      expect(m.detail()).not.toMatch(/Finder|import|Set up|gguf|b13171/i);
      expect(m.action('Download')?.textContent).toContain(transfer);
      expect(m.action('Use')).toBeUndefined();
      for (const text of [installed, '1.08 GB', 'engine', 'IP address', 'huggingface.co', 'us.aws.cdn.hf.co',
        'github.com', 'release-assets.githubusercontent.com']) expect(m.detail()).toContain(text);
    }
    expect(m.detail()).toMatch(/English only/i);
    expect(m.detail()).toMatch(/automatic/i);
    expect(m.detail()).toMatch(/skip/i);
    expect(m.commands).toEqual(before);
    await m.settings();
    await m.open();
    await m.h.unmount();
    expect(m.calls).toEqual([['plugin:event|listen', event], [read, {}], [read, {}], ['plugin:event|unlisten', event]]);
  } finally { await m.h.cleanup(); }
});

const operationId = '00000000-0000-4000-8000-100000000001';
function proof(sequence: number, modelId: LocalModelId = 'onivo') {
  return { modelId, generation: status(sequence, 'installed').models[modelId].generation };
}

test('buttons cannot target a new generation before the dashboard repaints', async () => {
  const m = await mount({ reply: async () => status(0, 'installed') });
  try {
    await m.open();
    await m.inspect('onivo');
    const before = [...m.calls];
    for (const [label, next] of [
      ['Use', status(1, 'installed')],
      ['Remove', status(2, 'installed')]
    ] as const) {
      const button = m.action(label)!;
      m.emitStatus(next);
      button.click();
      await m.settle();
      // A held control must not be retargeted to a different installation.
      button.click();
      await m.settle();
      expect(m.calls).toEqual(before);
      expect(m.action('Confirm removal')).toBeUndefined();
    }
    await m.publish(status(3, 'active'));
    await m.inspect('off');
    const off = m.action('Turn off')!;
    m.emitStatus(status(4, 'active'));
    off.click();
    await m.settle();
    expect(m.calls).toEqual(before);
  } finally { await m.h.cleanup(); }
});

test('Cancel follows progress but cannot target a replacement operation before repaint', async () => {
  const m = await mount({ reply: async () => status(0, 'starting', { operationId }) });
  try {
    await m.open();
    await m.inspect('onivo');
    const before = [...m.calls];
    const stale = m.action('Cancel')!;
    const next = transfer(1, 10, proof(1).generation);
    m.emitStatus(next);
    stale.click();
    await m.settle();
    expect(m.calls).toEqual(before);
    const current = m.action('Cancel')!;
    m.emitStatus(transfer(2, 20, next.operationId!));
    current.click();
    await m.settle();
    expect(m.calls).toEqual([...before, ['cancel_polish', { operationId: next.operationId }]]);
  } finally { await m.h.cleanup(); }
});

test('progress survives navigation and Cancel targets the current operation before download or startup replies', async () => {
  const setup = Promise.withResolvers<PolishEnvelope>();
  const start = Promise.withResolvers<PolishEnvelope>();
  const cancel = Promise.withResolvers<PolishEnvelope>();
  let cancellingSetup = true;
  const m = await mount({ reply: async command => {
    if (command === 'download_polish_model') return setup.promise;
    if (command === 'use_polish_model') return start.promise;
    if (command === 'cancel_polish') return cancellingSetup ? cancel.promise : status(12, 'stopping', { operationId: proof(11).generation });
    return status(0, 'missing');
  } });
  try {
    await m.open();
    await m.inspect('onivo');
    await m.press('Download');
    expect(m.action('Download')?.disabled).toBeTrue();
    m.expectStatusFocus();
    await m.publish(transfer(1, 12, operationId));
    m.expectStatusFocus();
    expect(m.summary()).toContain('Downloading ONIVO');
    expect(m.orbs()).toBe(0);
    expect(m.detail()).toContain('12%');
    await m.settings();
    await m.publish(transfer(2, 60, operationId));
    expect(m.focus() === m.button('nav [aria-label="Settings"]')).toBeTrue();
    await m.click('nav [aria-label="History"]');
    await m.click('nav [aria-label="Settings"]');
    await m.open();
    expect(m.detail()).toContain('60%');
    await m.publish(status(2, 'installed'));
    await m.publish(status(1, 'missing'));
    expect(m.detail()).toContain('60%');
    m.action('Cancel')!.focus();
    await m.publish(transfer(3, 100, operationId));
    expect(m.focus() === m.action('Cancel')).toBeTrue();
    expect(m.detail()).toContain('Verifying');
    expect(m.orbs()).toBe(0);
    expect(m.action('Use')).toBeUndefined();
    const cancelling = m.action('Cancel')!;
    cancelling.click();
    cancelling.click();
    await m.settle();
    m.expectStatusFocus();
    setup.reject(new Error('stale error'));
    await m.settle();
    expect(m.action('Cancel')?.disabled).toBeTrue();
    await m.publish(transfer(4, 100, operationId));
    m.action('Cancel')!.click();
    expect(m.action('Cancel')?.disabled).toBeTrue();
    m.button('#polish-onivo').focus();
    cancel.resolve(status(8, 'stopping', { operationId, installed: false }));
    cancellingSetup = false;
    await m.settle();
    expect(m.action('Cancel')).toBeUndefined();
    expect(m.detail()).toContain('Stopping');
    await m.publish(status(9, 'missing'));
    expect(m.focus()?.id).toBe('polish-onivo');
    expect(m.action('Download')?.disabled).toBeFalse();
    await m.publish(status(10, 'installed'));
    expect(m.active()).toBe('polish-off');
    m.state('recording');
    m.action('Use')!.click();
    await m.settle();
    expect(m.action('Use')?.disabled).toBeTrue();
    expect(m.action('Remove')?.disabled).toBeTrue();
    m.state('idle');
    await m.settle();
    await m.press('Use');
    expect(m.orbs()).toBe(0);
    const startup = status(11, 'starting', { operationId: proof(11).generation });
    await m.publish(startup);
    m.expectStatusFocus();
    expect(m.summary()).toContain('Starting');
    expect(m.orbs()).toBe(1);
    await m.click('nav [aria-label="History"]');
    expect(m.orbs()).toBe(0);
    await m.click('nav [aria-label="Settings"]');
    await m.open();
    expect(m.summary()).toContain('Starting');
    expect(m.orbs()).toBe(1);
    expect(m.active()).toBe('polish-off');
    await m.press('Cancel');
    expect(m.orbs()).toBe(0);
    expect(m.detail()).toContain('Stopping');
    await m.publish(status(13, 'installed'));
    start.resolve(startup);
    await m.settle();
    expect(m.orbs()).toBe(0);
    expect(m.action('Use')?.disabled).toBeFalse();
    expect(m.calls).toEqual([
      ['plugin:event|listen', event], [read, {}], ['download_polish_model', proof(0)], [read, {}],
      ['cancel_polish', { operationId }], ['use_polish_model', proof(10)], [read, {}],
      ['cancel_polish', { operationId: startup.operationId }]
    ]);
    expect(m.commands.filter(c => /provider|settings|permission|download|install/.test(c)
      && c !== 'download_polish_model' && !c.startsWith('get_') && c !== 'provider_api_key_presence')).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('Use keeps one startup orb beside the visible status when the session header scrolls away', async () => {
  const m = await mount({ reply: async command => command === 'use_polish_model'
    ? status(1, 'starting', { operationId }) : status(0, 'installed') });
  const { window, target } = m.h;
  const original = window.IntersectionObserver;
  let headerVisibility: ((visible: boolean) => void) | undefined;
  Object.assign(window, {
    IntersectionObserver: class {
      constructor(private notify: (entries: { isIntersecting: boolean }[]) => void) {}
      observe(node: Element) {
        if (node.matches('[aria-label="AI Correction session"]')) {
          headerVisibility = visible => this.notify([{ isIntersecting: visible }]);
        }
      }
      disconnect() { headerVisibility = undefined; }
    }
  });
  try {
    await m.open();
    await m.inspect('onivo');
    headerVisibility?.(false);
    await m.press('Use');
    const line = m.focus()!;
    m.expectStatusFocus();
    const orbs = () => target.querySelectorAll('.polish-page canvas:not(.shell-light)');
    expect(orbs()).toHaveLength(1);
    expect(line.contains(orbs()[0])).toBeTrue();
    expect(line.textContent).toContain('Starting ONIVO');
    expect(line.getAttribute('aria-live')).toBe('off');
    headerVisibility?.(true);
    await m.settle();
    expect(m.orbs()).toBe(1);
    expect(orbs()).toHaveLength(1);
    expect(m.focus() === line).toBeTrue();
    headerVisibility?.(false);
    await m.settle();
    expect(line.contains(orbs()[0])).toBeTrue();
    await m.publish(status(2, 'active'));
    expect(orbs()).toHaveLength(0);
    await m.settings();
    expect(headerVisibility).toBeUndefined();
  } finally {
    Object.assign(window, { IntersectionObserver: original });
    await m.h.cleanup();
  }
});

test('startup motion follows visibility and reduced motion only while AI Correction is mounted', async () => {
  const native: Native = { tab: 'polish', reply: async () => status(0, 'installed') };
  const m = await mount(native);
  const h = m.h;
  try {
    await m.inspect('onivo');
    expect(m.orbs()).toBe(0);
    await m.publish(status(1, 'setting_up', { operationId }));
    expect(m.orbs()).toBe(0);
    h.frame(0);
    const listeners = h.listeners.size;
    const subscriptions = h.subscriptions.size;
    const startup = status(2, 'starting', { id: 's1', operationId });
    await m.publish(startup);
    expect(m.summary()).toContain('Starting S1-mini');
    expect(m.orbs()).toBe(1);
    h.frame(250);
    expect(h.frames.size).toBe(1);
    h.hidden(true);
    expect(h.frames.size).toBe(0);
    h.reduced(true);
    h.hidden(false);
    expect(m.orbs()).toBe(1);
    expect(h.frames.size).toBe(0);
    h.reduced(false);
    expect(h.frames.size).toBe(1);
    await m.inspect('gpt');
    expect(m.orbs()).toBe(1);
    await m.publish(status(3, 'failed', { id: 's1', installed: true, errorCode: 'start_failed' }));
    await m.publish(startup);
    expect(m.orbs()).toBe(0);
    await m.inspect('onivo');
    h.frame(500);
    expect(h.frames.size).toBe(0);
    expect(h.listeners.size).toBe(listeners);
    expect(h.subscriptions.size).toBe(subscriptions);
    await m.publish(status(4, 'starting', { operationId }));
    expect(m.orbs()).toBe(1);
    await m.settings();
    native.reply = async () => { throw new Error('unreachable'); };
    await m.open();
    expect(m.summary()).toContain('Unavailable');
    expect(m.orbs()).toBe(0);
    await m.publish(status(5, 'starting', { operationId }));
    expect(m.orbs()).toBe(1);
    await h.unmount();
    expect(h.frames.size + h.listeners.size + h.subscriptions.size).toBe(0);
  } finally { await h.cleanup(); }
});

test('finishing verification and startup preserves the keyboard return position while the dashboard is unfocused', async () => {
  const setup = transfer(1, 60, operationId);
  const m = await mount({ reply: async () => setup });
  const elements = m.h.window.Element.prototype;
  const query = elements.querySelector;
  try {
    await m.open();
    await m.inspect('onivo');
    const cancel = m.action('Cancel')!;
    cancel.focus();
    m.h.focus(false);
    // WebKit drops :focus in a non-key window. Happy DOM still matches the active element.
    elements.querySelector = new Proxy(query, {
      apply(target, node, args) {
        if (!m.h.window.document.hasFocus() && args[0].includes(':focus')) return null;
        return Reflect.apply(target, node, args);
      }
    });
    await m.publish(transfer(2, 100, operationId));
    expect(m.focus() === cancel).toBeTrue();
    await m.publish(status(3, 'installed'));
    expect(m.h.window.document.hasFocus()).toBeFalse();
    m.h.focus(true);
    m.expectStatusFocus();
    await m.publish(status(4, 'starting', { operationId }));
    m.action('Cancel')!.focus();
    m.h.focus(false);
    await m.publish(status(5, 'failed', { installed: true, errorCode: 'start_failed' }));
    m.h.focus(true);
    m.expectStatusFocus();
    expect(m.orbs()).toBe(0);
  } finally {
    elements.querySelector = query;
    await m.h.cleanup();
  }
});

test('native active, Stop, explicit restart, Off and removal follow the current generation', async () => {
  let current = status(20, 'active');
  const m = await mount({ reply: async () => current });
  try {
    await m.open();
    expect(m.summary()).toContain('On · ONIVO');
    await m.inspect('onivo');
    expect(m.action('Remove')).toBeUndefined();
    current = status(21, 'stopping', { selected: true, operationId });
    await m.press('Stop');
    m.expectStatusFocus();
    await m.h.unmount();
    m.h.mount({ initialState: { tab: 'polish' } });
    await m.settle();
    expect(m.summary()).toContain('Stopping');
    await m.open();
    await m.inspect('onivo');
    expect(m.action('Cancel') ?? m.action('Use') ?? m.action('Turn off')).toBeUndefined();
    await m.publish(status(22, 'installed', { selected: true }));
    expect(m.detail()).toContain('ONIVO stopped');
    expect(m.active()).toBe('polish-onivo');
    expect(m.action('Remove')).toBeUndefined();
    expect(m.summary()).toContain('ONIVO stopped');
    await m.settings();
    expect(m.h.target.querySelector<import('happy-dom').HTMLSelectElement>('select#transcription-language')?.value).toBe('es');
    await m.open();
    current = status(23, 'starting', { selected: true, operationId });
    await m.press('Use');
    expect(m.detail()).toContain('Starting');
    m.expectStatusFocus();
    m.action('Cancel')!.focus();
    await m.publish(status(24, 'active'));
    m.expectStatusFocus();
    expect(m.detail()).toContain('On · ONIVO v2');
    await m.inspect('off');
    current = status(25, 'stopping', { operationId });
    await m.press('Turn off');
    await m.publish(status(26, 'installed'));
    m.expectStatusFocus();
    await m.inspect('onivo');
    expect(m.active()).toBe('polish-off');
    await m.press('Remove');
    expect(m.focus()?.id).toBe('keep-onivo');
    expect(m.detail()).toContain('Only Echo’s copy will be removed.');
    await m.press('Cancel');
    expect(m.focus()?.id).toBe('remove-onivo');
    for (const change of ['record', 'inspect', 'settings', 'permissions', 'sequence', 'generation']) {
      await m.press('Remove');
      expect(m.action('Confirm removal')).toBeTruthy();
      if (change === 'record') {
        m.state('recording');
        m.state('idle');
        m.action('Confirm removal')?.click();
        await m.settle();
      } else if (change === 'inspect') {
        await m.inspect('gpt');
        await m.inspect('onivo');
      } else if (change === 'settings' || change === 'permissions') {
        if (change === 'permissions') await m.click('.dashboard-status');
        else await m.settings();
        await m.open();
      } else if (change === 'sequence') await m.publish(status(27, 'installed', { generation: proof(26).generation }));
      else await m.publish(status(28, 'installed'));
      expect(m.action('Confirm removal')).toBeUndefined();
      if (change === 'sequence' || change === 'generation' || change === 'record') m.expectStatusFocus();
    }
    await m.press('Remove');
    current = status(29, 'removing', { operationId });
    await m.press('Confirm removal');
    m.expectStatusFocus();
    expect(m.detail()).toContain('Removing');
    expect(m.action('Use') ?? m.action('Cancel')).toBeUndefined();
    await m.publish(status(30, 'missing'));
    m.expectStatusFocus();
    expect(m.action('Download')).toBeTruthy();
    expect(m.calls).toEqual([
      ['plugin:event|listen', event], [read, {}], ['stop_polish_model', proof(20)], ['plugin:event|unlisten', event],
      ['plugin:event|listen', event], [read, {}], [read, {}],
      ['use_polish_model', proof(22)], ['turn_off_polish', { generation: uuid(24) }], [read, {}], [read, {}], ['remove_polish_model', proof(28)]
    ]);
  } finally { await m.h.cleanup(); }
});

test('native failures give safe recovery, never replay refused commands and never expose raw errors', async () => {
  const native: Native = { reply: async () => status(0, 'missing') };
  const m = await mount(native);
  try {
    await m.open();
    await m.inspect('onivo');
    native.reply = async () => status(2, 'failed', { errorCode: 'import_missing' });
    await m.press('Download');
    expect(m.detail()).toContain('files are missing');
    native.reply = async () => status(4, 'failed', { errorCode: 'invalid_files' });
    await m.press('Download');
    expect(m.detail()).toContain('Verification failed');
    expect(m.detail()).toContain('quit Echo');
    expect(m.detail()).toContain('safekeeping');
    await m.press('Recheck');
    expect(m.h.target.querySelector('#polish-details [role=alert]')?.textContent).toContain('Recheck');
    expect(m.action('Use') ?? m.action('Remove')).toBeUndefined();
    native.reply = async () => status(5, 'installed');
    await m.press('Recheck');
    m.expectStatusFocus();
    expect(m.h.target.querySelector('#polish-details [role=alert]')).toBeNull();
    native.reply = async () => { throw 'busy'; };
    await m.press('Use');
    expect(m.detail()).toContain('busy');
    native.reply = async () => { throw 'stale_generation'; };
    await m.press('Use');
    expect(m.action('Use') ?? m.action('Remove')).toBeUndefined();
    native.reply = async () => status(6, 'failed', { errorCode: 'installation_changed' });
    await m.press('Recheck');
    expect(m.detail()).toContain('installation changed');
    await m.press('Recheck');
    expect(m.h.target.querySelector('#polish-details [role=alert]')?.textContent).toContain('Recheck');
    expect(m.action('Use') ?? m.action('Remove')).toBeUndefined();
    expect(m.calls.filter(([command]) => command === 'use_polish_model')).toEqual([
      ['use_polish_model', proof(5)], ['use_polish_model', proof(5)]
    ]);
    await m.publish(status(7, 'installed'));
    native.reply = async () => status(8, 'failed', { installed: true, errorCode: 'start_failed' });
    await m.press('Use');
    expect(m.detail()).toContain('couldn’t start');
    expect(m.active()).toBe('polish-off');
    native.reply = async () => status(9, 'active');
    await m.press('Use');
    expect(m.detail()).not.toContain('couldn’t start');
    await m.publish(status(10, 'failed', { installed: true, selected: true, errorCode: 'engine_lost' }));
    expect(m.detail()).toContain('stopped unexpectedly');
    expect(m.action('Remove')).toBeUndefined();
    native.reply = async () => status(11, 'active');
    await m.press('Use');
    native.reply = async () => { throw new Error('private failure'); };
    await m.press('Stop');
    expect(m.detail()).not.toContain('private failure');
    expect(m.action('Stop')).toBeUndefined();
    native.reply = async () => status(11, 'missing');
    await m.press('Retry');
    m.expectStatusFocus();
    expect(m.detail()).toContain('On · ONIVO v2');
    expect(m.action('Stop')).toBeTruthy();
    expect(m.h.target.querySelector('#polish-details [role=alert]')).toBeNull();
  } finally { await m.h.cleanup(); }
});

test('subscription retries precede reads, remount coalesces pending reads and newer events win', async () => {
  const native: Native = {
    listen: async () => { throw new Error('private'); },
    reply: async () => { throw new Error('private'); }
  };
  const m = await mount(native);
  try {
    await m.open();
    expect(m.summary()).toContain('Unavailable');
    await m.inspect('onivo');
    expect(m.detail()).not.toContain('private');
    expect(m.calls).toEqual([['plugin:event|listen', event]]);
    native.listen = async () => {};
    await m.press('Retry');
    expect(m.action('Retry')).toBeTruthy();
    const pending = Promise.withResolvers<PolishEnvelope>();
    native.reply = () => pending.promise;
    await m.press('Retry');
    await m.click('nav [aria-label="History"]');
    await m.click('nav [aria-label="Settings"]');
    await m.open();
    await m.publish(status(3, 'active'));
    pending.reject(new Error('private'));
    await m.settle();
    expect(m.detail()).toContain('On · ONIVO v2');
    expect(m.action('Retry')).toBeUndefined();
    expect(m.calls).toEqual([['plugin:event|listen', event], ['plugin:event|listen', event], [read, {}], [read, {}]]);
  } finally { await m.h.cleanup(); }
});

test('a registration that resolves after disposal is released without reading', async () => {
  const registration = Promise.withResolvers<void>();
  const m = await mount({ tab: 'polish', listen: () => registration.promise });
  try {
    expect(m.summary()).toContain('Checking');
    await m.h.unmount();
    registration.resolve();
    await m.settle();
    expect(m.calls).toEqual([['plugin:event|listen', event], ['plugin:event|unlisten', event]]);
  } finally { await m.h.cleanup(); }
});

for (const failed of [true, false]) {
  test(`local startup disables hosted even after ${failed ? 'failure' : 'cancellation'}`, async () => {
    const inactive = { ...grant, active: false };
    const m = await mount({ reply: async command => command === read ? { ...status(0, 'installed'), hosted: grant }
      : { ...status(1, 'starting', { operationId }), hosted: inactive } });
    try {
      await m.open();
      expect(m.active()).toBe('polish-gpt');
      await m.inspect('onivo');
      await m.press('Use');
      expect(m.summary()).toContain('Starting ONIVO');
      expect(m.summary()).not.toContain('GPT-OSS');
      if (!failed) {
        await m.press('Cancel');
        await m.publish({ ...status(2, 'stopping', { operationId }), hosted: inactive });
        expect(m.summary()).toContain('Stopping ONIVO');
      }
      await m.publish({ ...status(3, failed ? 'failed' : 'installed',
        { installed: true, errorCode: failed ? 'start_failed' : null }), hosted: inactive });
      expect(m.active()).toBe('polish-off');
      expect(m.action('Revoke')).toBeTruthy();
      await m.publish({ ...status(4, 'removing', { operationId }), hosted: inactive });
      expect(m.detail()).toContain('Removing ONIVO');
      await m.inspect('haiku');
      expect(m.summary()).toContain('Removing ONIVO');
      expect(m.summary()).not.toContain('GPT-OSS');
    } finally { await m.h.cleanup(); }
  });
}

for (const first of ['onivo', 's1'] as const) {
  const second = first === 's1' ? 'onivo' : 's1';
  test(`installing ${first} first reuses its engine, keeps the session and permits independent removal`, async () => {
    let current = status(0, 'missing', { archiveBytes: 10_000_000 });
    const m = await mount({ reply: async () => current }, { transcriptionSource: 'local' });
    const firstName = first === 's1' ? 'S1-mini' : 'ONIVO';
    const secondName = second === 's1' ? 'S1-mini' : 'ONIVO';
    const running = { state: 'active' } as const;
    try {
      await m.open();
      await m.inspect(first);
      expect(m.action('Download')?.textContent).toContain(first === 's1' ? '494.2 MB' : '539.3 MB');
      current = status(1, 'installed', { id: first });
      await m.press('Download');
      expect(m.active()).toBe('polish-off');
      current = status(2, 'active', { id: first });
      await m.press('Use');
      await m.inspect(second);
      expect(m.action('Download')?.textContent).toContain(second === 's1' ? '484.2 MB' : '529.3 MB');
      current = status(3, 'downloading', { id: second, other: running, operationId,
        downloadedBytes: 300_000_000, totalBytes: 500_000_000 });
      await m.press('Download');
      expect(m.summary()).toContain('On · ' + firstName);
      expect(m.summary()).toContain('Downloading ' + secondName);
      expect(m.detail()).toContain('300.0 / 500.0 MB · 60%');
      const progress = () => m.h.target.querySelector('progress')!;
      expect(progress().getAttribute('aria-label')).toContain(secondName);
      await m.inspect(first);
      expect(m.action('Stop') ?? m.action('Cancel') ?? m.action('Turn off')).toBeUndefined();
      await m.inspect(second);
      await m.publish(status(4, 'downloading', { id: second, other: running, operationId,
        downloadedBytes: 0, totalBytes: 517_000_000 }));
      expect(m.detail()).toContain('0.0 / 517.0 MB · 0%');
      expect(progress().getAttribute('max')).toBe('517000000');
      await m.publish(status(5, 'verifying', { id: second, other: running, operationId,
        downloadedBytes: 517_000_000, totalBytes: 517_000_000 }));
      expect(progress().getAttribute('aria-label')).toContain('Verifying ' + secondName);
      expect(progress().hasAttribute('value')).toBeFalse();
      current = status(6, 'installed', { id: second, other: running });
      await m.publish(current);
      expect(m.action('Use')).toBeUndefined();
      expect(m.detail()).toContain('Stop ' + firstName);
      await m.press('Remove');
      expect(m.detail()).toContain('Remove ' + secondName);
      expect(m.detail()).not.toMatch(/import/i);
      expect(m.focus()?.id).toBe('keep-' + second);
      current = status(7, 'missing', { id: second, other: running });
      const confirm = m.action('Confirm removal')!;
      confirm.click();
      confirm.click();
      await m.settle();
      expect(m.active()).toBe('polish-' + first);
      current = status(8, 'installed', { id: second, other: running });
      await m.press('Download');
      await m.inspect(first);
      current = status(9, 'installed', { id: first, selected: true, other: { state: 'installed' } });
      await m.press('Stop');
      expect(m.active()).toBe('polish-' + first);
      await m.inspect(second);
      current = status(10, 'starting', { id: second, operationId, other: { state: 'installed' } });
      current.selectedModelId = first;
      await m.press('Use');
      expect(m.active()).toBe('polish-' + first);
      expect(m.summary()).toContain('Starting ' + secondName);
      expect(m.orbs()).toBe(1);
      await m.publish(status(11, 'active', { id: second, other: { state: 'installed' } }));
      expect(m.orbs()).toBe(0);
      expect(m.active()).toBe('polish-' + second);
      current = status(12, 'installed', { id: second, other: { state: 'installed' } });
      await m.press('Turn off');
      expect(m.active()).toBe('polish-off');
      expect(m.calls.slice(2)).toEqual([
        ['download_polish_model', proof(0, first)], ['use_polish_model', proof(1, first)],
        ['download_polish_model', proof(2, second)], ['remove_polish_model', proof(6, second)],
        ['download_polish_model', proof(7, second)], ['stop_polish_model', proof(8, first)],
        ['use_polish_model', proof(9, second)], ['turn_off_polish', { generation: uuid(11) }]
      ]);
      expect(m.commands.filter(c => /update_persisted_settings|local_model|probe|setup_onivo/.test(c))).toEqual([]);
    } finally { await m.h.cleanup(); }
  });
}

test('saved progress stays visible while another local model downloads', async () => {
  const other = { state: 'partial', downloadedBytes: 100_000_000, totalBytes: 500_000_000 } as const;
  const current = status(1, 'downloading', { operationId, totalBytes: 546_571_396, other });
  const m = await mount({ reply: async () => current });
  try {
    await m.open();
    await m.inspect('s1');
    expect(m.detail()).toContain('100.0 / 500.0 MB · 20%');
    expect(m.h.target.querySelector('progress')?.getAttribute('aria-label')).toContain('S1-mini');
    expect(m.action('Resume') ?? m.action('Remove') ?? m.action('Cancel')).toBeUndefined();
    await m.publish(status(2, 'failed', { id: 's1', downloadedBytes: other.downloadedBytes, totalBytes: other.totalBytes, errorCode: 'network_failed' }));
    expect(m.action('Resume')?.textContent).toContain('400.0 MB');
  } finally { await m.h.cleanup(); }
});

test('retained totals override reuse, including zero and complete partials and retryable failures', async () => {
  const partial = { id: 's1', other: { state: 'installed' }, totalBytes: 501501796 } as const;
  let current = status(0, 'partial', partial);
  const m = await mount({ reply: async () => current });
  try {
    await m.open();
    await m.inspect('s1');
    expect(m.action('Resume')?.textContent).toContain('501.5 MB');
    current = status(1, 'failed', { ...partial, downloadedBytes: 300000000, errorCode: 'network_failed' });
    await m.press('Resume');
    expect(m.detail()).toMatch(/connection/i);
    expect(m.action('Resume')?.textContent).toContain('201.5 MB');
    current = status(2, 'failed', { ...partial, errorCode: 'insufficient_space' });
    await m.press('Resume');
    expect(m.detail()).toMatch(/free space/i);
    expect(m.action('Resume')?.textContent).toContain('501.5 MB');
    current = status(3, 'failed', { id: 's1', errorCode: 'download_invalid' });
    await m.press('Resume');
    expect(m.detail()).toMatch(/verification failed/i);
    expect(m.action('Use') ?? m.action('Remove')).toBeUndefined();
    current = status(4, 'partial', { ...partial, downloadedBytes: partial.totalBytes });
    await m.press('Download');
    await m.settings();
    await m.open();
    expect(m.detail()).toMatch(/verify/i);
    expect(m.action('Resume')).toBeTruthy();
    current = status(5, 'verifying', { ...partial, downloadedBytes: partial.totalBytes, operationId });
    await m.press('Resume');
    current = status(6, 'stopping', { ...partial, operationId, installed: false });
    await m.press('Cancel');
    expect(m.detail()).toContain('Stopping S1-mini');
    await m.publish(status(7, 'partial', { ...partial, downloadedBytes: partial.totalBytes }));
    await m.press('Remove');
    expect(m.detail()).toMatch(/partial download/i);
    current = status(8, 'missing', { id: 's1', other: partial.other });
    await m.press('Confirm removal');
    expect(m.action('Download')?.textContent).toContain('484.2 MB');
    expect(m.calls.slice(2)).toEqual([
      ...[0, 1, 2, 3].map<[string, unknown]>(sequence => ['download_polish_model', proof(sequence, 's1')]),
      [read, {}], ['download_polish_model', proof(4, 's1')], ['cancel_polish', { operationId }],
      ['remove_polish_model', proof(7, 's1')]
    ]);
  } finally { await m.h.cleanup(); }
});

test('rendered model, operation and confirmation cannot follow a new inspection, event or navigation', async () => {
  const m = await mount({ reply: async () => status(0, 'missing') });
  try {
    await m.open();
    await m.inspect('s1');
    const before = [...m.calls];
    const stale = m.action('Download')!;
    m.button('#polish-onivo').click();
    stale.click();
    await m.settle();
    const download = m.action('Download')!;
    m.emitStatus(status(1, 'missing'));
    download.click();
    await m.settle();
    await m.publish(transfer(2, 50, operationId));
    const cancel = m.action('Cancel')!;
    m.emitStatus(status(3, 'starting', { id: 's1', operationId: uuid(3) }));
    cancel.click();
    await m.settle();
    await m.inspect('s1');
    await m.publish(status(4, 'installed', { id: 's1' }));
    await m.press('Remove');
    const confirm = m.action('Confirm removal')!;
    m.emitStatus(status(5, 'installed', { id: 's1', generation: proof(4, 's1').generation }));
    confirm.click();
    await m.settle();
    m.expectStatusFocus();
    m.action('Remove')!.click();
    const settings = m.button('nav [aria-label="Settings"]');
    settings.focus();
    settings.click();
    await m.settle();
    expect(m.focus() === settings).toBeTrue();
    expect(m.calls).toEqual(before);
  } finally { await m.h.cleanup(); }
});

test('a rejected model command stays scoped to its row and newer observations supersede it', async () => {
  const denied = Promise.withResolvers<PolishEnvelope>();
  const m = await mount({ reply: command => command === read
    ? Promise.resolve(status(0, 'missing')) : denied.promise });
  try {
    await m.open();
    await m.inspect('s1');
    await m.press('Download');
    await m.inspect('onivo');
    denied.reject('network_failed');
    await m.settle();
    expect(m.h.target.querySelector('#polish-details [role=alert]')).toBeNull();
    await m.inspect('s1');
    expect(m.h.target.querySelector('#polish-details [role=alert]')?.textContent).toMatch(/connection/i);
    await m.publish(status(1, 'installed', { id: 's1' }));
    expect(m.h.target.querySelector('#polish-details [role=alert]')).toBeNull();
    expect(m.action('Use')).toBeTruthy();
  } finally { await m.h.cleanup(); }
});

const hostedModels = [
  ['gpt', 'groq', 'Groq', 'GPT-OSS 20B'], ['haiku', 'anthropic', 'Anthropic', 'Haiku 5.5'],
  ['luna', 'openai', 'OpenAI', 'GPT-6 Luna']
] as const;
for (const [modelId, provider, name, model] of hostedModels) for (const transcriptionSource of ['hosted', 'local'] as const) {
  test(`each hosted model requires its selected provider key, Allow and Use: ${model} with ${transcriptionSource} speech`, async () => {
    expect(Object.keys(hostedProviders)).toEqual(hostedModels.map(([id]) => id));
    const entry = keys().entries.find(e => e.provider === provider)!;
    const credentialGeneration = uuid(2, '9');
    const hosted = { ...grant, modelId, provider, credentialGeneration };
    const m = await mount({
      // The Groq key that transcribes is saved from the start, and nobody has chosen it for AI Correction.
      keys: async command => command === keyRead ? { ...keys(0, { provider: 'anthropic', saved: false }), groqItem: null }
        : keys(2, { provider, presence: 'saved' }),
      reply: async command => command === read ? unsupported : { ...status(1, 'unavailable'), hosted }
    }, { transcriptionSource, providerKeySaved: { [groq]: true } });
    try {
      await m.open();
      await m.inspect(modelId);
      expect(m.keyCalls).toEqual([['plugin:event|listen', keyEvent], [keyRead, {}]]);
      expect(m.action('Allow') ?? m.action('Use')).toBeUndefined();
      m.emitKeys({ ...keys(1), entries: keys().entries });
      await m.settle();
      if (modelId === 'luna') {
        // A Groq key that is saved and chosen is no key for OpenAI.
        expect(m.detail()).toContain('Key: Missing');
        expect(m.action('Add key')).toBeTruthy();
        expect(m.action('Allow')).toBeUndefined();
        await m.commit({ providerKeySaved: { [groq]: true, [openai]: true } });
      }
      expect(m.action('Use')).toBeUndefined();
      expect(m.h.target.querySelector('#disclosure p')?.textContent).toBe(`${name} · ${model}`);
      expect(m.h.target.querySelector('#disclosure')?.textContent.replace(/\s+/g, ' ')).toContain(
        `For this session, ${name} receives final text after Replacements for ${model}, even when transcription is local. `
        + 'Echo sends the recording language (Spanish) and Low instructions. AI Correction sends no audio or previews. The provider may charge for tokens.');
      expect(m.h.target.querySelector('#disclosure')!.textContent.includes(storage)).toBe(modelId === 'luna');
      expect(m.action('Allow')?.getAttribute('aria-describedby')).toBe('disclosure');
      const expectKept = (button: string) => {
        // The button names the disclosure, and a whole paragraph of it is this model's sentence.
        const described = m.h.target.querySelector('#' + m.action(button)!.getAttribute('aria-describedby'))!;
        expect([...described.querySelectorAll('p')].filter(line => line.textContent === kept[modelId])).toHaveLength(1);
        const page = m.h.target.ownerDocument.body.textContent;
        expect(Object.values(kept).filter(sentence => page.includes(sentence))).toEqual([kept[modelId]]);
      };
      expectKept('Allow');
      await m.press('Allow ' + model);
      expectKept('Use');
      expect(m.keyCalls.at(-1)).toEqual(['inspect_provider_credential', { provider, generation: entry.generation }]);
      expect(m.active()).toBe('polish-off');
      expect(m.commands).not.toContain('use_hosted_polish');
      const use = m.action('Use')!;
      use.click();
      use.click();
      await m.settle();
      expect(m.calls.slice(2)).toEqual([['use_hosted_polish', {
        modelId, provider, generation: uuid(0), credentialGeneration, consent: true
      }]]);
      expect(m.active()).toBe('polish-' + modelId);
      expect(m.summary()).toContain(model);
      expect(m.commands.filter(c => /probe|update_persisted_settings|download|save_|compare_|choose_/.test(c))).toEqual([]);
    } finally { await m.h.cleanup(); }
  });
}

test.each([
  ['gpt', 'groq', 'Groq'], ['haiku', 'anthropic', 'Anthropic'], ['luna', 'openai', 'OpenAI']
] as const)('%s names the %s key before replacing or removing it', async (modelId, provider, name) => {
  const m = await mount({ keys: async command => command === keyRead ? keys() : keys(1, { provider, presence: 'saved' }) },
    { providerKeySaved: { [groq]: true, [openai]: true } });
  const item = provider === 'groq' ? ' This is the Groq key from Transcription.' : '';
  try {
    await m.open();
    await m.inspect(modelId);
    await m.press('Manage key');
    expect(m.detail()).toContain(name + ' API key');
    m.draft('fixture');
    await m.settle();
    await m.press('Replace key');
    const dialog = m.h.target.querySelector('dialog[open]')!;
    expect(dialog.getAttribute('aria-describedby')).toBe('key-dialog-text');
    expect(m.question()?.trim()).toBe(`Replace the saved ${name} key in Keychain? Echo can’t restore the old key. This ends any AI Correction permission that uses it.${item}`);
    await m.answer('Cancel');
    await m.press('Remove key');
    expect(m.question()?.trim()).toBe(`Remove the saved ${name} key from Keychain? You can’t undo this. This ends any AI Correction permission that uses it.${item}`);
    await m.answer('Cancel');
    expect(m.keyCalls).toHaveLength(2);
  } finally { await m.h.cleanup(); }
});

test('shared drafts clear and one inspection permits one mutation', async () => {
  let seq = 0;
  let stored = false;
  let trimmed = false;
  const provider = 'anthropic';
  const m = await mount({ keys: async (command, args) => {
    if (command === 'save_provider_credential') {
      trimmed = args.apiKey === 'é'.repeat(2048);
      stored = true;
    }
    if (command === 'remove_provider_credential') stored = false;
    return keys(command === keyRead ? seq : ++seq, { provider, presence: stored ? 'saved' : 'missing', saved: stored });
  } });
  const mutations = () => m.keyCalls.filter(([name]) => name.startsWith('save_') || name.startsWith('remove_'));
  const inspections = () => m.keyCalls.filter(([name]) => name.startsWith('inspect_')).length;
  try {
    await m.open();
    await m.inspect('haiku');
    await m.press('Add key');
    const first = m.draft('fixture');
    expect(first.autocomplete).toBe('off');
    m.button('nav [aria-label="Settings"]').click();
    expect(first.value.length).toBe(0);
    await m.settle();
    await m.open();
    expect(m.h.target.querySelector('input[type=password]')).toBeNull();
    await m.press('Add key');
    for (const invalid of ['  ', 'é'.repeat(2049)]) {
      m.draft(invalid);
      await m.settle();
      expect(m.action('Save key')?.disabled).toBeTrue();
    }
    const field = m.draft('  ' + 'é'.repeat(2048) + ' ');
    await m.settle();
    await m.press('Save key');
    expect(inspections()).toBe(0);
    const save = [...m.h.target.querySelectorAll<HTMLButtonElement>('dialog[open] button')].at(-1)!;
    save.click();
    save.click();
    await m.settle();
    expect(field.value.length).toBe(0);
    expect(trimmed).toBeTrue();
    expect(inspections()).toBe(1);
    expect(mutations()).toEqual([
      ['save_provider_credential', { provider, generation: uuid(1, '9'), intent: 'create', apiKey: '<redacted>' }]
    ]);
    expect(m.active()).toBe('polish-off');
    await m.press('Allow');
    expect(m.action('Use')).toBeTruthy();
    await m.press('Cancel');
    expect(m.action('Use')).toBeUndefined();

    const replacement = m.draft('fixture');
    await m.settle();
    await m.press('Replace key');
    expect(m.focus()?.textContent).toBe('Cancel');
    await m.answer('Cancel');
    expect(replacement.value.length).toBe(7);
    expect(m.focus() === replacement).toBeTrue();
    await m.press('Replace key');
    await m.answer('Replace saved key');
    expect(replacement.value.length).toBe(0);
    expect(inspections()).toBe(2);
    expect(mutations().at(-1)).toEqual(['save_provider_credential', { provider, generation: uuid(3, '9'), intent: 'replace', apiKey: '<redacted>' }]);
    await m.press('Remove key');
    await m.answer('Remove saved key');
    expect(inspections()).toBe(3);
    expect(mutations().at(-1)).toEqual(['remove_provider_credential', { provider, generation: uuid(5, '9') }]);
    expect(mutations()).toHaveLength(3);
    expect(m.action('Allow') ?? m.action('Remove')).toBeUndefined();
    expect(m.detail()).toContain('Anthropic key removed.');
  } finally { await m.h.cleanup(); }
});

// Keep: a switch is one Use on the new model. Dictated text goes to the company that Settings names at
// that moment, so nothing about the model in use may slip into what the button sends or shows.
const switches = hostedModels.flatMap(from => hostedModels.filter(to => to !== from).map(to => ({ from, to })));
for (const { from: [oldId, oldProvider, oldName, oldModel], to: [modelId, provider, name, model] } of switches) {
  test(`Use on ${model} while ${oldModel} is in use sends one command, for ${model} at ${name}`, async () => {
    expect(new Set(switches.map(({ from, to }) => from[0] + to[0])).size).toBe(6);
    const old = { ...grant, modelId: oldId, provider: oldProvider };
    const credentialGeneration = uuid(2, '9');
    const hosted = { ...grant, modelId, provider, credentialGeneration, grantId: uuid(2, 'a') };
    const m = await mount({
      keys: async command => command === keyRead ? keys(1, { provider: oldProvider, presence: 'saved' })
        : keys(2, { provider, presence: 'saved' }),
      reply: async command => command === 'use_hosted_polish' ? { ...status(2, 'unavailable'), hosted }
        : { ...status(1, 'unavailable'), hosted: old }
    }, { providerKeySaved: { [groq]: true, [openai]: true } });
    try {
      await m.open();
      expect(m.active()).toBe('polish-' + oldId);
      expect(m.summary()).toBe('On · ' + oldModel);
      await m.inspect(modelId);
      expect(m.detail()).toContain(`${oldModel} · ${oldName} · Active`);
      const before = m.calls.length;
      await m.press('Allow ' + model);
      expect(m.active()).toBe('polish-' + oldId);
      expect(m.calls.slice(before)).toEqual([]);
      await m.press('Use ' + model);
      expect(m.calls.slice(before)).toEqual([['use_hosted_polish', {
        modelId, provider, generation: uuid(1), credentialGeneration, consent: true
      }]]);
      // Looking for the saved key is the only other command, and it names the new company alone.
      expect(m.keyCalls.slice(2).map(([command, args]) => [command, (args as { provider: string }).provider]))
        .toEqual([['inspect_provider_credential', provider]]);

      expect(m.active()).toBe('polish-' + modelId);
      expect(m.summary()).toBe('On · ' + model);
      expect(m.button('#polish-' + modelId).textContent).toContain(model + name);
      expect(m.detail()).toContain(`${model} · ${name} · Active`);
      expect(m.detail()).not.toContain(oldName);
      expect(m.button('#polish-' + oldId).querySelector('.active-label')).toBeNull();
      await m.inspect(oldId);
      expect(m.detail()).not.toContain(oldModel + ' · ' + oldName + ' · Active');
      expect(m.action('Allow ' + oldModel)).toBeTruthy();
      expect(m.calls).toHaveLength(before + 1);
    } finally { await m.h.cleanup(); }
  });
}

test('hosted Off and revoke bypass recording, downloads and failed credential reads, and bind the displayed grant', async () => {
  const active = { ...transfer(1, 5, operationId), hosted: grant };
  const inactive = { ...transfer(2, 10, operationId), hosted: { ...grant, active: false } };
  const native: Native = { keys: async () => { throw Error('sensitive'); },
    reply: async command => command === read ? active : command === 'turn_off_polish' ? inactive : transfer(3, 20, operationId) };
  const m = await mount(native);
  try {
    await m.open();
    await m.inspect('onivo');
    m.state('recording');
    await m.settle();
    expect(m.summary()).toMatch(/GPT-OSS.*Downloading/);
    const revoke = m.action('Revoke')!;
    await m.press('Turn off');
    expect(m.active()).toBe('polish-off');
    revoke.click();
    await m.settle();
    expect(m.calls.slice(2)).toEqual([['turn_off_polish', { generation: uuid(1) }]]);
    await m.press('Revoke');
    expect(m.calls.at(-1)).toEqual(['revoke_hosted_polish', { generation: uuid(2), grantId: grant.grantId }]);
    expect(m.action('Revoke')).toBeUndefined();
    await m.publish({ ...status(4, 'unavailable'), hosted: grant });
    native.reply = async () => status(5, 'unavailable');
    await m.press('Revoke');
    expect(m.calls.at(-1)).toEqual(['revoke_hosted_polish', { generation: uuid(4), grantId: grant.grantId }]);
    expect(m.active()).toBe('polish-off');
  } finally { await m.h.cleanup(); }
});

test('a refused Groq key stops new consent and names the check that can clear it', async () => {
  const m = await mount({}, { transcriptionSource: 'hosted' });
  try {
    await m.open();
    await m.inspect('gpt');
    expect(m.action('Allow')).toBeDefined();
    await m.commit({ providerKeyStatuses: { [groq]: 'invalid' } });
    expect(m.detail()).toContain('Key: Invalid');
    // Only a Transcription check can clear this. The one on this page asks about GPT-OSS.
    expect(m.detail()).toContain('Groq refused this key for Transcription. Select Check key in Transcription or replace the key before you allow access.');
    expect(m.detail()).not.toContain('Check or replace the Groq key');
    expect(m.action('Allow')).toBeUndefined();
    await m.commit({ providerKeyStatuses: { [groq]: 'valid' } });
    expect(m.detail()).toContain('Key: Valid');
    expect(m.action('Allow')).toBeDefined();
    m.emitKeys(keys(5, { access: 'denied' }));
    await m.settle();
    expect(m.detail()).toContain('Check or replace the Groq key before you allow access.');
    expect(m.action('Allow')).toBeUndefined();
  } finally { await m.h.cleanup(); }
});

// Keep: OpenAI's refusal must not lead to an Allow that is refused again, and the way back is one the
// user takes. A check only answers a question, and Luna's permission is its own.
test('a refused GPT-6 Luna goes Off, names the OpenAI key, and comes back only through Check key, Allow and Use', async () => {
  const provider = 'openai';
  const hosted = { ...grant, modelId: 'luna', provider } as const;
  let seq = 1, access: CredentialEntry['access'] = 'unchecked', turn = 1;
  const native: Native = {
    keys: async command => {
      if (command === 'probe_correction_model') access = 'confirmed';
      return keys(command === keyRead ? seq : ++seq, { provider, presence: 'saved', saved: true, access });
    },
    reply: async command => command === read ? { ...status(1, 'unavailable'), hosted }
      : { ...status(++turn, 'unavailable'), hosted: command === 'revoke_hosted_polish' ? null
        : { ...hosted, active: command !== 'turn_off_polish', credentialGeneration: uuid(seq, '9') } }
  };
  const m = await mount(native, { providerKeySaved: { [groq]: true, [openai]: true }, providerKeyStatuses: { [openai]: 'valid' } });
  const sent = (command: string) => m.commands.filter(name => name === command).length;
  const described = (label: string) => {
    const id = m.action(label)?.getAttribute('aria-describedby');
    return id ? m.h.target.querySelector('#' + id)?.textContent : undefined;
  };
  try {
    await m.open();
    const row = m.button('#polish-luna');
    expect(row.getAttribute('aria-pressed')).toBe('false');
    await m.inspect('luna');
    expect(row.getAttribute('aria-pressed')).toBe('true');
    expect(row.textContent).toContain('GPT-6 LunaOpenAI');
    await m.click('#polish-luna + button');
    expect(m.focus()?.id).toBe('polish-title');
    expect(m.focus()?.textContent).toBe('GPT-6 Luna');
    await m.press('↑ Back');
    expect(m.focus() === row).toBeTrue();
    expect(m.summary()).toBe('On · GPT-6 Luna');
    expect(m.detail()).toContain('GPT-6 Luna · OpenAI · Active');
    expect(m.action('Allow') ?? m.action('Use')).toBeUndefined();

    // Custom instructions go to the same company, so their confirmation says the same.
    await m.click('#strength-custom');
    await m.click('#seed-low');
    await m.click('#save-strength');
    expect(m.button('#confirm-strength').getAttribute('aria-describedby')).toBe('confirm-transfer');
    expect(m.h.target.querySelector('#confirm-transfer')!.textContent).toContain(storage);
    await m.click('#confirm-transfer + div button');
    await m.click('#cancel-strength');

    // OpenAI refused a correction. Rust ended the permission and marked the key's access.
    access = 'denied';
    m.emitKeys(keys(++seq, { provider, presence: 'saved', saved: true, access }));
    await m.publish(status(++turn, 'unavailable'));
    expect(m.active()).toBe('polish-off');
    expect(m.summary()).toBe('Off');
    expect(m.detail()).toContain('Check or replace the OpenAI key before you allow access.');
    expect(m.detail()).toContain('Key: Valid');
    expect(m.action('Allow') ?? m.action('Use')).toBeUndefined();

    await m.press('Manage key');
    expect(m.detail()).toContain('GPT-6 Luna access: Denied');
    await m.press('Check key');
    expect(m.keyCalls.filter(([command]) => command === 'probe_correction_model')).toEqual([
      ['probe_correction_model', { provider, modelId: 'luna', generation: uuid(2, '9') }]
    ]);
    expect(m.detail()).toContain('GPT-6 Luna access: Confirmed');
    expect(m.detail()).toContain('Key: Valid');
    expect(m.active()).toBe('polish-off');
    expect(sent('use_hosted_polish')).toBe(0);

    expect(described('Allow GPT-6 Luna')).toContain(storage);
    await m.press('Allow GPT-6 Luna');
    expect(described('Use GPT-6 Luna')).toContain(storage);
    // A replaced key takes back an Allow that was given for the key before it.
    access = 'unchecked';
    m.emitKeys(keys(++seq, { provider, presence: 'saved', saved: true }));
    m.action('Use')?.click();
    await m.settle();
    expect(m.action('Use')).toBeUndefined();
    expect(sent('use_hosted_polish')).toBe(0);

    const before = m.calls.length;
    await m.press('Allow GPT-6 Luna');
    await m.press('Use GPT-6 Luna');
    expect(m.calls.slice(before)).toEqual([['use_hosted_polish', {
      modelId: 'luna', provider, generation: uuid(2), credentialGeneration: uuid(seq, '9'), consent: true
    }]]);
    expect(m.active()).toBe('polish-luna');

    await m.press('Turn off');
    expect(m.summary()).toBe('Off');
    expect(m.detail()).toContain('GPT-6 Luna · OpenAI · Inactive');
    await m.press('Revoke');
    expect(m.calls.slice(before + 1)).toEqual([
      ['turn_off_polish', { generation: uuid(3) }], ['revoke_hosted_polish', { generation: uuid(4), grantId: grant.grantId }]
    ]);
    expect(m.action('Revoke')).toBeUndefined();
    expect(m.action('Allow')).toBeTruthy();
    expect(sent('use_hosted_polish')).toBe(1);
    expect(sent('probe_correction_model')).toBe(1);
  } finally { await m.h.cleanup(); }
});

for (const saved of [false, true]) {
  test(`unrelated updates preserve the focused key draft while a key is ${saved ? 'saved' : 'missing'}`, async () => {
    const current = keys(1, { provider: 'anthropic', saved });
    const m = await mount({ keys: async () => current });
    try {
      await m.open();
      await m.inspect('haiku');
      await m.press(saved ? 'Manage key' : 'Add key');
      const field = m.draft('fixture');
      field.focus();
      await m.settle();
      const unrelated = structuredClone(current);
      unrelated.sequence++;
      unrelated.entries.find(e => e.provider === 'groq')!.generation = uuid(2, '8');
      m.emitKeys(unrelated);
      await m.settle();
      expect(m.focus() === field).toBeTrue();
      expect(field.value.length).toBe(7);
      await m.publish(status(1, 'installed'));
      expect(m.focus() === field).toBeTrue();
      expect(field.value.length).toBe(7);
      const submit = m.action(saved ? 'Replace key' : 'Save key')!;
      expect(submit.disabled).toBeFalse();
      m.emitKeys(keys(3, { provider: 'anthropic', saved }));
      submit.click();
      expect(field.value.length).toBe(0);
      await m.settle();
      expect(m.question()).toBeUndefined();
      expect(m.keyCalls).toHaveLength(2);
    } finally { await m.h.cleanup(); }
  });
}

test('rotation, recording, model changes and navigation invalidate rendered actions and drafts before repaint', async () => {
  let sequence = 0;
  const presence = 'saved';
  const native: Native = { keys: async command => keys(command === keyRead ? sequence : ++sequence, { presence }) };
  const m = await mount(native);
  const answer = (text: string) => [...m.h.target.querySelectorAll<HTMLButtonElement>('dialog[open] button')].find(b => b.textContent.trim() === text)!;
  try {
    await m.open();
    await m.inspect('gpt');
    await m.press('Manage key');
    const draft = m.draft('fixture');
    await m.settle();
    await m.press('Replace key');
    const replace = answer('Replace saved key');
    m.state('recording');
    m.state('idle');
    replace.click();
    expect(draft.value.length).toBe(0);
    await m.settle();
    await m.press('Remove key');
    const remove = answer('Remove saved key');
    m.emitKeys(keys(++sequence, { presence }));
    remove.click();
    await m.settle();
    expect(m.question()).toBeUndefined();
    expect(m.keyCalls.filter(([c]) => /^(inspect|save|remove)_/.test(c))).toEqual([]);
    for (const reason of ['status', 'key', 'model', 'departure', 'recording']) {
      await m.press('Allow');
      const use = m.action('Use')!;
      if (reason === 'status') m.emitStatus(status(1, 'unavailable'));
      if (reason === 'key') m.emitKeys(keys(++sequence, { presence }));
      if (reason === 'model') m.button('#polish-haiku').click();
      if (reason === 'departure') m.button('nav [aria-label="Settings"]').click();
      if (reason === 'recording') { m.state('recording'); m.state('idle'); }
      use.click();
      await m.settle();
      if (reason === 'departure') await m.open();
      if (reason === 'model') await m.inspect('gpt');
      expect(m.action('Use')).toBeUndefined();
      expect(m.active()).toBe('polish-off');
    }
    expect(m.commands).not.toContain('use_hosted_polish');
  } finally { await m.h.cleanup(); }
});

test('matching grant inspection warns first, and a delayed inspection cannot change the key from another page', async () => {
  const pending = Promise.withResolvers<CredentialSnapshot>();
  const native: Native = {
    keys: async command => command === keyRead ? keys(1, { presence: 'saved' }) : pending.promise,
    reply: async () => ({ ...unsupported, hosted: grant })
  };
  const m = await mount(native);
  try {
    await m.open();
    await m.inspect('gpt');
    // The model is already allowed and active, so there is nothing more to allow.
    expect(m.action('Allow')).toBeUndefined();
    await m.press('Manage key');
    await m.press('Remove key');
    expect(m.question()).toContain('This ends any AI Correction permission that uses it.');
    expect(m.focus()?.textContent).toBe('Cancel');
    await m.answer('Cancel');
    expect(m.keyCalls).toHaveLength(2);
    await m.press('Remove key');
    await m.answer('Remove saved key');
    await m.open();
    expect(m.keyCalls).toHaveLength(3);
    await m.settings();
    await m.publish(status(1, 'unavailable'));
    await m.open();
    pending.resolve(keys(2, { presence: 'saved' }));
    await m.settle();
    expect(m.active()).toBe('polish-off');
    expect(m.action('Use')).toBeUndefined();
    expect(m.commands).not.toContain('remove_provider_credential');
    expect(m.action('Manage')).toBeTruthy();
  } finally { await m.h.cleanup(); }
});

test('inspection errors, invalid items and uncertain changes never create authority or render an exception', async () => {
  let sequence = 0;
  const native: Native = {};
  const m = await mount(native);
  try {
    await m.open();
    await m.inspect('gpt');
    for (const presence of ['unavailable', 'unknown', 'invalid'] as const) {
      native.keys = async () => keys(++sequence, { presence });
      await m.press('Allow');
      expect(m.action('Use')).toBeUndefined();
      expect(m.h.target.querySelector('#polish-details [role=alert]')?.textContent).toMatch(presence === 'invalid' ? /Replace it/ : /couldn’t read/);
      expect(!!m.action('Allow')).toBe(presence !== 'invalid');
    }
    await m.press('Manage key');
    for (const failure of ['busy', 'unverified', 'wrong item', 'rejected']) {
      native.keys = async command => {
        if (command !== 'save_provider_credential') return keys(++sequence, { presence: 'invalid' });
        if (failure === 'rejected') throw new Error('sensitive');
        return { ...keys(++sequence, { provider: failure === 'wrong item' ? 'anthropic' : 'groq',
          presence: failure === 'unverified' ? 'missing' : 'saved' }), errorCode: failure === 'busy' ? 'busy' : null };
      };
      m.draft('fixture');
      await m.settle();
      if (m.action('Save key')) {
        // The last answer said the key was gone, so the new inspection has to ask again.
        await m.press('Save key');
        await m.answer('Save to Keychain');
      } else await m.press('Replace key');
      await m.answer('Replace saved key');
      expect(m.detail()).not.toMatch(/sensitive|fixture/);
      expect(m.detail()).toMatch(/may have changed/i);
      expect(m.action('Use')).toBeUndefined();
    }
    expect(m.commands.filter(c => c === 'save_provider_credential')).toHaveLength(4);
    expect(m.commands).not.toContain('use_hosted_polish');
  } finally { await m.h.cleanup(); }
});

function operation(sequence: number, phase: NonNullable<CredentialSnapshot['operation']>['phase'], id = operationId): CredentialSnapshot {
  return { ...keys(sequence), operation: {
    operationId: id, provider: 'groq', phase, action: phase === 'checking' ? 'inspect' : 'create'
  } };
}

test('only a current checking operation can be cancelled and setup waits for native completion', async () => {
  const pending = Promise.withResolvers<CredentialSnapshot>();
  const m = await mount({
    keys: async command => command === keyRead ? keys() : command === 'cancel_provider_credential'
      ? operation(3, 'cancelling', uuid(2)) : pending.promise, reply: async () => status(0, 'missing')
  });
  try {
    await m.open();
    await m.inspect('gpt');
    await m.press('Allow');
    m.emitKeys(operation(1, 'checking'));
    await m.settle();
    const cancel = m.action('Cancel')!;
    m.emitKeys(operation(2, 'checking', uuid(2)));
    cancel.click();
    await m.settle();
    const current = m.action('Cancel')!;
    current.click();
    current.click();
    await m.settle();
    expect(m.keyCalls.slice(3)).toEqual([['cancel_provider_credential', { operationId: uuid(2) }]]);
    expect(m.action('Cancel')).toBeUndefined();
    await m.inspect('onivo');
    expect(m.action('Download')?.disabled).toBeTrue();
    pending.resolve({ ...keys(4), errorCode: 'cancelled' });
    await m.settle();
    expect(m.action('Download')?.disabled).toBeFalse();
    await m.inspect('gpt');
    expect(m.action('Use')).toBeUndefined();
    for (const [seq, phase, label] of [[5, 'committing', 'Updating Groq key…'], [6, 'verifying', 'Verifying Groq key…']] as const) {
      m.emitKeys(operation(seq, phase));
      await m.settle();
      expect(m.action('Cancel')).toBeUndefined();
      expect(m.action('Allow')?.disabled).toBeTrue();
      expect(m.action('Manage')?.disabled).toBeTrue();
      expect(m.detail()).toContain(label);
    }
    m.emitKeys(keys(7, { presence: 'saved' }));
    await m.settle();
    expect(m.action('Manage')?.disabled).toBeFalse();
    expect(m.action('Use')).toBeUndefined();
  } finally { await m.h.cleanup(); }
});

test('selected credential changes invalidate consent', async () => {
  const pending = Promise.withResolvers<PolishEnvelope>();
  let seq = 0;
  const m = await mount({
    keys: async command => keys(command === keyRead ? seq : ++seq, { presence: 'saved' }),
    reply: async command => command === read ? unsupported : pending.promise
  });
  const inspections = () => m.keyCalls.filter(([c]) => c === 'inspect_provider_credential').length;
  try {
    await m.open();
    await m.inspect('gpt');
    await m.press('Allow');
    await m.press('Cancel');
    expect(m.focus() === m.action('Allow')).toBeTrue();
    // The provider refused the key for Transcription, and then a check accepted it.
    await m.press('Allow');
    await m.commit({ providerKeyStatuses: { [groq]: 'invalid' } });
    expect(m.action('Use') ?? m.action('Allow')).toBeUndefined();
    await m.commit({ providerKeyStatuses: { [groq]: 'valid' } });
    expect(m.action('Use')).toBeUndefined();
    // A saved, replaced or removed key.
    await m.press('Allow');
    m.credentials(Promise.resolve({ [groq]: true }));
    m.action('Use')!.click();
    await m.settle();
    expect(m.commands).not.toContain('use_hosted_polish');
    expect(m.action('Use')).toBeUndefined();
    // Another key, or the other Groq item.
    for (const next of [{ ...keys(++seq, { presence: 'unknown' }) }, { ...keys(++seq, { presence: 'saved' }), groqItem: 'legacy' as const }]) {
      await m.press('Allow');
      const use = m.action('Use')!;
      m.emitKeys({ ...next, sequence: ++seq });
      use.click();
      await m.settle();
      expect(m.action('Use')).toBeUndefined();
    }
    expect(m.commands).not.toContain('use_hosted_polish');
    m.emitKeys(keys(++seq, { presence: 'unknown' }));
    await m.settle();
    const before = inspections();
    await m.press('Allow');
    expect(inspections()).toBe(before + 1);
    await m.press('Use');
    const active = { ...status(1, 'unavailable'), hosted: { ...grant, credentialGeneration: uuid(seq, '9') } };
    await m.publish(active);
    expect(m.active()).toBe('polish-gpt');
    await m.settings();
    m.emitKeys(keys(++seq, { presence: 'missing' }));
    m.credentials(Promise.resolve({ [groq]: false }));
    await m.publish(status(2, 'unavailable'));
    await m.open();
    // The reply to Use arrives after the key and its permission are gone.
    pending.resolve(active);
    await m.settle();
    expect(m.active()).toBe('polish-off');
    expect(m.action('Use') ?? m.action('Allow') ?? m.action('Revoke')).toBeUndefined();
  } finally { await m.h.cleanup(); }
});

test('credential registration retries and stale reads cannot overwrite an event or outlive disposal', async () => {
  const pending = Promise.withResolvers<CredentialSnapshot>();
  const native: Native = { listenKeys: async () => { throw Error('sensitive'); }, keys: () => pending.promise };
  const m = await mount(native);
  try {
    await m.open();
    await m.inspect('gpt');
    expect(m.keyCalls).toEqual([['plugin:event|listen', keyEvent]]);
    expect(m.detail()).not.toContain('sensitive');
    native.listenKeys = async () => {};
    await m.press('Retry');
    await m.settings();
    await m.open();
    m.emitKeys(keys(3, { presence: 'saved' }));
    pending.resolve(keys(1, { presence: 'missing' }));
    await m.settle();
    expect(m.action('Manage')).toBeTruthy();
    expect(m.detail()).toContain('Key: Saved · unchecked');
    expect(m.keyCalls.slice(1)).toEqual([['plugin:event|listen', keyEvent], [keyRead, {}]]);
    await m.h.unmount();
    const registration = Promise.withResolvers<void>();
    native.listenKeys = () => registration.promise;
    m.h.mount({ initialState: { tab: 'polish' } });
    await m.settle();
    await m.h.unmount();
    registration.resolve();
    await m.settle();
    expect(m.keyCalls.slice(3)).toEqual([['plugin:event|unlisten', keyEvent],
      ['plugin:event|listen', keyEvent], ['plugin:event|unlisten', keyEvent]]);
  } finally { await m.h.cleanup(); }
});

test('interrupted verification requires a new inspection, even when the error arrives after recording', async () => {
  const pending = Promise.withResolvers<CredentialSnapshot>();
  const m = await mount({ keys: async command => command === keyRead ? keys(0, { provider: 'anthropic', saved: false })
    : command === 'inspect_provider_credential' ? keys(1, { provider: 'anthropic', presence: 'missing', saved: false }) : pending.promise });
  try {
    await m.open();
    await m.inspect('haiku');
    await m.press('Add key');
    m.draft('fixture');
    await m.settle();
    await m.press('Save key');
    await m.answer('Save to Keychain');
    m.emitKeys({ ...operation(2, 'verifying'), entries: keys(2, { provider: 'anthropic', saved: false }).entries });
    await m.settle();
    expect(m.action('Cancel')).toBeUndefined();
    m.state('recording');
    m.state('idle');
    pending.resolve({ ...keys(3, { provider: 'anthropic', saved: false }), errorCode: 'busy' });
    await m.settle();
    expect(m.detail()).toMatch(/may have changed/i);
    expect(m.action('Allow') ?? m.action('Use')).toBeUndefined();
    expect(m.action('Save key')?.disabled).toBeTrue();
    expect(m.keyCalls.filter(([c]) => c === 'save_provider_credential')).toHaveLength(1);
  } finally { await m.h.cleanup(); }
});

test('a stopped runner, fresh consent and a current grant are required across activation failure and restart', async () => {
  const active = { ...status(3, 'installed'), hosted: grant };
  let seq = 0;
  const native: Native = {
    keys: async command => keys(command === keyRead ? seq : ++seq, { presence: 'saved' }),
    reply: async command => {
      if (command === 'use_hosted_polish') throw Error('sensitive');
      return status(0, 'active');
    }
  };
  const m = await mount(native);
  try {
    await m.open();
    await m.inspect('gpt');
    expect(m.action('Allow')).toBeUndefined();
    expect(m.detail()).toContain('Stop ONIVO v2');
    await m.publish(status(1, 'stopping', { operationId }));
    expect(m.action('Allow')?.disabled).toBeTrue();
    await m.publish(status(2, 'installed', { selected: true }));
    await m.press('Allow');
    await m.press('Use');
    expect(m.detail()).not.toContain('sensitive');
    expect(m.detail()).toMatch(/couldn’t activate/i);
    expect(m.action('Use')).toBeUndefined();
    await m.press('Allow');
    native.reply = async () => active;
    await m.press('Use');
    expect(m.active()).toBe('polish-gpt');
    await m.h.unmount();
    native.reply = async () => unsupported;
    seq = 0;
    m.h.mount({ initialState: { tab: 'polish' } });
    await m.settle();
    expect(m.active()).toBe('polish-off');
    await m.inspect('gpt');
    expect(m.action('Revoke') ?? m.action('Use') ?? m.action('Delete')).toBeUndefined();
  } finally { await m.h.cleanup(); }
});

test('the preview follows the inspected model, language and latest draft without starting a model', async () => {
  const late = Promise.withResolvers<unknown>();
  const native: Native = { preview: async args => args.modelId === 'onivo' ? late.promise : promptFixture(args) };
  const m = await mount(native);
  const strength = () => m.h.target.querySelector('#correction-strength')!.textContent;
  try {
    await m.open();
    expect(m.correctionCalls).toEqual([['get_polish_preferences', {}], [read, {}]]);
    await m.inspect('onivo');
    expect(strength()).toContain('ONIVO may ignore');
    expect(m.correctionCalls.at(-1)).toEqual(['preview_polish_prompt', {
      modelId: 'onivo', strength: 'low', custom: null, language: 'es', languageMode: 'fixed', favoriteLanguages: [],
      localModel: defaultSettings.localModel, transcriptionSource: 'hosted', appleSpeechLocale: null
    }]);
    await m.inspect('s1');
    expect(strength()).toMatch(/more formal.*Medium/);
    expect(strength()).toContain('Spanish');
    expect(strength()).toContain('skips');
    expect(strength()).toMatch(/Preset \(not sent\).*Keep the original words\./s);
    await m.commit({ language: 'en' });
    await m.click('#strength-medium');
    expect(strength()).toContain('[Styling: formal] [Structure: prose] [Context: general]\n<dictation>');
    expect(strength()).toContain('medium / en');
    late.resolve(promptFixture({ modelId: 'onivo', language: 'es' }));
    await m.settle();
    expect(strength()).not.toContain('low / es');
    expect(m.active()).toBe('polish-off');
    await m.click('#correction-languages');
    expect(m.focus()?.id).toBe('settings-languages');
    expect(m.h.target.querySelectorAll('#language-mode')).toHaveLength(1);
  } finally { await m.h.cleanup(); }
});

test.each(['row', 'body'])('only the current inspection reveals its row after preview settlement with focus on the %s', async focus => {
  const native: Native = {};
  const m = await mount(native);
  try {
    await m.open();
    await m.inspect('s1');
    const details = m.h.target.querySelector<import('happy-dom').HTMLDetailsElement>('#correction-strength details')!;
    details.open = true;
    details.dispatchEvent(new m.h.window.Event('toggle'));
    await m.settle();
    const reveals: string[] = [];
    const expectedFocus = (id: string) => focus === 'row' ? m.button('#polish-' + id) : m.h.window.document.body;
    async function inspectLater(id: string) {
      const pending = Promise.withResolvers<unknown>();
      native.preview = () => pending.promise;
      const row = m.button('#polish-' + id);
      row.scrollIntoView = () => { reveals.push(row.id); };
      // WKWebView leaves focus on the body when a pointer activates a button.
      if (focus === 'row') await m.inspect(id);
      else {
        const active = m.focus();
        if (active instanceof m.h.window.HTMLButtonElement) active.blur();
        row.click();
        await m.settle();
      }
      expect(m.focus() === expectedFocus(id)).toBeTrue();
      return pending;
    }
    const late = await inspectLater('haiku');
    const last = await inspectLater('gpt');
    reveals.length = 0;
    late.resolve(promptFixture({ language: 'es' }));
    await m.settle();
    expect(reveals).toEqual([]);
    last.resolve(promptFixture({ language: 'es' }));
    await m.settle();
    expect(m.h.target.querySelector('#correction-strength details[open]')).toBeTruthy();
    expect(reveals).toEqual(['polish-gpt']);
    expect(m.focus() === expectedFocus('gpt')).toBeTrue();
    const failed = await inspectLater('haiku');
    reveals.length = 0;
    failed.reject('io_failed');
    await m.settle();
    expect(m.button('#retry-preview')).toBeTruthy();
    expect(reveals).toEqual(['polish-haiku']);
    expect(m.focus() === expectedFocus('haiku')).toBeTrue();
    const away = await inspectLater('gpt');
    m.button('#correction-languages').focus();
    reveals.length = 0;
    away.resolve(promptFixture({ language: 'es' }));
    await m.settle();
    expect(m.focus()?.id).toBe('correction-languages');
    expect(reveals).toEqual([]);
    const outdated = await inspectLater('haiku');
    reveals.length = 0;
    native.preview = async args => promptFixture(args);
    await m.commit({ language: 'en' });
    outdated.resolve(promptFixture({ language: 'es' }));
    await m.settle();
    expect(m.focus() === expectedFocus('haiku')).toBeTrue();
    expect(reveals).toEqual([]);

    const departed = await inspectLater('gpt');
    const languages = m.button('#correction-languages');
    languages.focus();
    languages.blur();
    if (focus === 'row') m.button('#polish-gpt').focus();
    departed.resolve(promptFixture({ language: 'en' }));
    await m.settle();
    expect(reveals).toEqual([]);
    const interrupted = await inspectLater('haiku');
    m.h.target.querySelector<import('happy-dom').HTMLElement>('.intro')!.click();
    interrupted.resolve(promptFixture({ language: 'en' }));
    await m.settle();
    expect(reveals).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('Custom seeds, escaped capacity, retry and cancel stay independent of key drafts', async () => {
  const native: Native = {
    save: async () => { throw 'busy'; }
  };
  const m = await mount(native);
  const editor = () => m.h.target.querySelector<import('happy-dom').HTMLTextAreaElement>('#correction-custom')!;
  async function type(text: string) {
    editor().value = text;
    editor().dispatchEvent(new m.h.window.Event('input', { bubbles: true }));
    await m.settle();
  }
  try {
    await m.open();
    await m.inspect('gpt');
    await m.press('Manage key');
    const key = m.draft('fixture');
    await m.click('#strength-custom');
    await m.click('#seed-low');
    expect(editor().value).toBe('Keep the original words.');
    await m.click('#seed-medium');
    expect(editor().value).toBe('Honor explicit repairs.');
    const limit = m.h.target.querySelector('#custom-limit')!;
    expect(editor().getAttribute('aria-describedby')).toContain('custom-limit');
    expect(!!limit.closest('[aria-live], [role=status], [role=alert]')).toBeFalse();
    for (const value of ['  ', 'a\u007fb', 'é'.repeat(168) + '"']) {
      await type(value);
      expect(m.button('#save-strength').disabled).toBeTrue();
      expect(editor().value).toBe(value);
      expect(editor().getAttribute('aria-invalid')).toBe('true');
    }
    expect(limit.textContent).toMatch(/337 bytes.*1 byte over/s);
    expect(m.h.target.querySelector('#correction-strength [role=alert]')?.textContent).toContain('Shorten');
    const stale = Promise.withResolvers<unknown>();
    native.preview = () => stale.promise;
    await type('old');
    native.preview = async () => { throw Error('private'); };
    await type('new');
    stale.resolve(promptFixture({ custom: 'old' }));
    await m.settle();
    const panel = m.h.target.querySelector('#correction-strength')!;
    expect(panel.textContent).not.toMatch(/old \/|private/);
    native.preview = async args => promptFixture(args);
    await m.click('#retry-preview');
    expect(panel.textContent).toContain('new / es');
    await m.click('#save-strength');
    expect(panel.textContent).toMatch(/wait/i);
    expect(editor().value).toBe('new');
    expect(key.value.length).toBe(7);
    await m.click('#cancel-strength');
    expect(m.h.target.querySelector<HTMLInputElement>('#strength-low')?.checked).toBeTrue();
    expect(key.value.length).toBe(7);
  } finally { await m.h.cleanup(); }
});

test('an unreadable preference or stale confirmation cannot grant a Custom transfer', async () => {
  let active = { ...unsupported, hosted: grant };
  const native: Native = {
    reply: async () => active,
    preferences: async () => { throw 'io_failed'; },
    save: async () => { throw 'revision_conflict'; }
  };
  const m = await mount(native);
  try {
    await m.open();
    expect(m.action('Turn off')?.disabled).toBeFalse();
    expect(m.action('Revoke')?.disabled).toBeFalse();
    expect(m.button('#strength-low')).toBeNull();
    native.preferences = async () => ({ revision: 3, strength: 'medium', custom: 'Keep all names.' });
    await m.click('#retry-strength');
    await m.inspect('onivo');
    await m.click('#strength-custom');
    expect(m.h.target.querySelector('#correction-strength details')?.textContent).toContain('ONIVO');
    await m.click('#save-strength');
    expect(!!m.h.target.querySelector('#correction-strength details')).toBeFalse();
    expect(m.h.target.querySelector('#confirm-transfer')?.textContent).toContain('GPT-OSS 20B');
    await m.click('#confirm-transfer + div button');
    expect(m.h.target.querySelector('#correction-strength details')?.textContent).toContain('ONIVO');
    await m.inspect('s1');
    await m.click('#strength-custom');
    await m.click('#save-strength');
    const warning = m.h.target.querySelector('#confirm-transfer')!;
    expect(warning.textContent).toMatch(/Groq/);
    expect(warning.textContent).toContain('GPT-OSS 20B');
    expect(warning.textContent).toContain('Keep all names.');
    expect(warning.textContent).not.toContain(storage);
    expect(warning.textContent).toContain(kept.gpt);
    const confirm = m.button('#confirm-strength');
    active = { ...status(1, 'unavailable'), hosted: { ...grant, grantId: uuid(2, 'a') } };
    m.emitStatus(active);
    confirm.click();
    await m.settle();
    expect(m.correctionCalls.some(([command]) => command === 'save_polish_preferences')).toBeFalse();
    await m.click('#save-strength');
    await m.click('#confirm-strength');
    expect(m.correctionCalls.find(([command]) => command === 'save_polish_preferences')?.[1]).toEqual({
      expectedRevision: 3, generation: uuid(1), strength: 'custom', custom: 'Keep all names.', confirmedGrantId: active.hosted.grantId
    });
    expect(m.button('#confirm-strength')).toBeNull();
    expect(m.h.target.querySelector<import('happy-dom').HTMLTextAreaElement>('#correction-custom')?.value).toBe('Keep all names.');
  } finally { await m.h.cleanup(); }
});

test('a changed status between preference reads requires new consent with the saved instructions', async () => {
  let version = 0;
  const native: Native = {
    reply: async () => status(version, 'unavailable'),
    verify: async () => status(version ||= 1, 'unavailable'),
    preferences: async () => ({ revision: version, strength: 'custom', custom: version ? 'Current words' : 'Previous words' }),
    keys: async command => command === keyRead ? keys() : keys(1, { presence: 'saved' })
  };
  const m = await mount(native);
  try {
    await m.open();
    await m.inspect('gpt');
    expect(m.detail()).toContain('Current words');
    expect(m.detail()).not.toContain('Previous words');
    await m.press('Allow');
    expect(m.detail()).toContain('Current words');
    const use = m.action('Use')!;
    await m.commit({ language: 'en' });
    use.click();
    await m.settle();
    expect(m.commands).not.toContain('use_hosted_polish');
    expect(m.action('Use')).toBeUndefined();
  } finally { await m.h.cleanup(); }
});

test('a saved preset retains Custom without sending the inactive text to the prompt composer', async () => {
  let revision = 0;
  const preferences = () => ({ revision, strength: revision ? 'medium' : 'custom', custom: 'Keep proper names.' });
  const m = await mount({
    reply: async () => status(revision, 'missing'),
    preferences: async () => preferences(),
    save: async () => { revision++; return preferences(); }
  });
  try {
    await m.open();
    await m.inspect('onivo');
    await m.click('#strength-medium');
    await m.click('#save-strength');
    expect(m.correctionCalls.find(([command]) => command === 'save_polish_preferences')?.[1]).toEqual({
      expectedRevision: 0, generation: uuid(0), strength: 'medium', custom: null, confirmedGrantId: null
    });
    expect(m.correctionCalls.at(-1)?.[1]).toMatchObject({ modelId: 'onivo', custom: null, strength: 'medium' });
    expect(m.button('#save-strength')).toBeNull();
    await m.settings();
    await m.open();
    await m.click('#strength-custom');
    expect(m.h.target.querySelector<import('happy-dom').HTMLTextAreaElement>('#correction-custom')?.value).toBe('Keep proper names.');
  } finally { await m.h.cleanup(); }
});
