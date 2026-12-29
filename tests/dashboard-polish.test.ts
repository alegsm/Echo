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
const grant = { modelId: 'gpt', provider: 'groq', active: true, drafts: false,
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
    /** An event as native never sends it. */
    emitRaw: (value: unknown) => emit(event, value),
    timing: () => h.target.querySelector<HTMLInputElement>('input[name=correction-timing]:checked')?.value,
    choose: (timing: 'final' | 'live') => click('#timing-' + timing),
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
  const fields = () => m.h.target.querySelectorAll<HTMLInputElement>('.cost input');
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
    const known = keys(1, { provider: oldProvider, presence: 'saved' });
    // Looking up one key leaves the row of the other as it is.
    const found = keys(2, { provider, presence: 'saved' });
    found.entries = found.entries.map((entry, index) => entry.provider === provider ? entry : known.entries[index]);
    const m = await mount({
      keys: async command => command === keyRead ? known : found,
      reply: async command => command === 'use_hosted_polish' ? { ...status(2, 'unavailable'), hosted }
        : { ...status(1, 'unavailable'), hosted: old }
    }, { providerKeySaved: { [groq]: true, [openai]: true } });
    try {
      await m.open();
      expect(m.active()).toBe('polish-' + oldId);
      expect(m.summary()).toBe('On · ' + oldModel);
      await m.inspect(modelId);
      expect(m.detail()).toContain(`${oldModel} · ${oldName} · Final only · Active`);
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
      expect(m.detail()).toContain(`${model} · ${name} · Final only · Active`);
      expect(m.detail()).not.toContain(oldName);
      expect(m.button('#polish-' + oldId).querySelector('.active-label')).toBeNull();
      await m.inspect(oldId);
      expect(m.detail()).not.toContain(oldModel + ' · ' + oldName);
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
    expect(m.detail()).toContain('GPT-6 Luna · OpenAI · Final only · Active');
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
    expect(m.detail()).toContain('GPT-6 Luna · OpenAI · Final only · Inactive');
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

const changeTo = (sequence: number, hosted: unknown) => ({ ...status(sequence, 'unavailable'), hosted }) as PolishEnvelope;

for (const [modelId, provider, name, model] of hostedModels) {
  test(`Live on ${model} needs its own choice, Allow and Use, and Final only replaces it the same way`, async () => {
    const credentialGeneration = uuid(2, '9');
    const live = { ...grant, modelId, provider, credentialGeneration, drafts: true };
    let current = changeTo(0, null);
    const m = await mount({
      keys: async command => command === keyRead ? keys() : keys(2, { provider, presence: 'saved' }),
      reply: async () => current
    }, { providerKeySaved: { [groq]: true, [openai]: true } });
    const described = (label: string) => m.action(label)!.getAttribute('aria-describedby')!.split(' ')
      .map(id => m.h.target.querySelector('#' + id)!.textContent.replace(/\s+/g, ' ')).join(' ');
    const expectCharge = (label: string) => {
      expect(described(label)).toContain(`For this session, ${name} receives full drafts and the final text after Replacements for ${model}, even when transcription is local.`);
      expect(described(label)).toContain('Correction timing: Live');
      expect(described(label)).toContain(kept[modelId]);
      expect(described(label)).toContain('AI Correction sends no audio.');
      expect(described(label)).toContain('Without words before Stop, Echo checks only the final text.');
      expect(described(label)).toContain('Send the full changed draft while you speak, at most once every 5 seconds, starting after 5 seconds and 12 words. '
        + 'Echo may also send the final text. Each request may cost money, even if you cancel.');
    };
    try {
      await m.open();
      await m.inspect(modelId);
      expect(m.timing()).toBe('final');
      expect(m.detail()).toContain('Send final text after Stop.');
      const before = m.calls.length;
      // The button still belongs to Final only until the page repaints.
      m.button('#timing-live').click();
      m.action('Allow ' + model)!.click();
      await m.settle();
      expect(m.keyCalls.at(-1)?.[0]).toBe(keyRead);
      expect(m.timing()).toBe('live');
      expectCharge('Allow drafts and final text');
      await m.press('Allow drafts and final text');
      expectCharge(`Use ${model} · Live`);
      expect(m.calls.slice(before)).toEqual([]);
      expect(m.active()).toBe('polish-off');

      // The other timing takes the permission back, and choosing Live again does not return it.
      m.button('#timing-final').click();
      m.action('Use')!.click();
      await m.settle();
      expect(m.action('Use')).toBeUndefined();
      await m.choose('live');
      expect(m.action('Use')).toBeUndefined();
      expect(m.calls.slice(before)).toEqual([]);

      await m.press('Allow drafts and final text');
      current = changeTo(1, live);
      const twice = m.action('Use')!;
      twice.click();
      twice.click();
      await m.settle();
      expect(m.calls.slice(before)).toEqual([['use_hosted_polish', {
        modelId, provider, generation: uuid(0), credentialGeneration, consent: true, timing: 'live', draftConsent: true
      }]]);
      expect(m.active()).toBe('polish-' + modelId);
      expect(m.detail()).toContain(`${model} · ${name} · Live · Active`);
      expect(m.action('Allow') ?? m.action('Use')).toBeUndefined();

      // Another timing is only a proposal until its own Use.
      await m.press('Change timing');
      expect(m.timing()).toBe('live');
      expect(m.focus()?.id).toBe('timing-live');
      expect(m.action('Allow')).toBeUndefined();
      await m.choose('final');
      expect(m.detail()).toContain(`${model} stays on Live until you allow and use another timing.`);
      await m.press('Cancel');
      expect(m.timing()).toBeUndefined();
      expect(m.focus()?.id).toBe('change-timing');
      await m.press('Change timing');
      await m.choose('final');
      await m.press('Allow ' + model);
      expect(m.detail()).toContain(`${model} · ${name} · Live · Active`);
      expect(m.calls).toHaveLength(before + 1);
      current = changeTo(2, { ...live, drafts: false, grantId: uuid(2, 'a') });
      await m.press('Use ' + model);
      expect(m.calls.slice(before + 1)).toEqual([['use_hosted_polish', {
        modelId, provider, generation: uuid(1), credentialGeneration, consent: true
      }]]);
      expect(m.detail()).toContain(`${model} · ${name} · Final only · Active`);
    } finally { await m.h.cleanup(); }
  });
}

test('whatever ends a proposal while its key is inspected also discards that Allow', async () => {
  let seq = 0, version = 0;
  let pending = Promise.withResolvers<CredentialSnapshot>();
  const m = await mount({
    keys: async command => command === keyRead ? keys(seq) : pending.promise,
    reply: async () => status(version, 'unavailable')
  });
  const inspected = () => m.keyCalls.filter(([c]) => c === 'inspect_provider_credential').map(([, args]) => args);
  try {
    await m.open();
    await m.inspect('gpt');
    const ends: Record<string, () => unknown> = {
      nothing: () => {},
      model: async () => { await m.inspect('haiku'); await m.inspect('gpt'); },
      page: async () => { await m.settings(); await m.open(); },
      hidden: () => { m.h.hidden(true); m.h.hidden(false); },
      recording: () => { m.state('recording'); m.state('idle'); },
      status: () => m.publish(status(++version, 'unavailable')),
      settings: () => m.commit({ language: version % 2 ? 'en' : 'es' }),
      malformed: () => m.emitRaw({ ...status(++version, 'unavailable'), hosted: { ...grant, drafts: undefined } })
    };
    for (const [reason, end] of Object.entries(ends)) {
      pending = Promise.withResolvers();
      const generation = seq ? uuid(seq, '9') : uuid(0, '4');
      await m.choose('live');
      await m.press('Allow drafts');
      expect(inspected().at(-1)).toEqual({ provider: 'groq', generation });
      await end();
      await m.settle();
      pending.resolve(keys(++seq, { presence: 'saved' }));
      await m.settle();
      expect([reason, !!m.action('Use')]).toEqual([reason, reason === 'nothing']);
      // The next round needs a key that Echo has not looked up.
      m.emitKeys(keys(++seq));
      await m.settle();
      expect(m.action('Use')).toBeUndefined();
      if (m.timing() === 'live') await m.choose('final');
    }
    expect(m.commands).not.toContain('use_hosted_polish');
  } finally { await m.h.cleanup(); }
});

test('leaving or hiding the page drops the proposal, and coming back shows what native has', async () => {
  let seq = 0;
  let current = changeTo(1, null);
  const m = await mount({
    keys: async command => keys(command === keyRead ? seq : ++seq, { presence: 'saved' }),
    reply: async () => current
  });
  const allowLive = async () => {
    await m.choose('live');
    await m.press('Allow drafts');
    return m.action('Use')!;
  };
  try {
    await m.open();
    await m.inspect('gpt');
    await m.press('Manage key');
    let use = await allowLive();
    const draft = m.draft('fixture');
    use.click();
    await m.settle();
    expect(m.action('Use')).toBeUndefined();
    use = await allowLive();
    const reads = m.calls.filter(([c]) => c === read).length;
    m.h.hidden(true);
    use.click();
    await m.settle();
    expect(m.timing()).toBe('final');
    expect(m.calls.filter(([c]) => c === read)).toHaveLength(reads);
    // Another window turned Live on meanwhile, and its event never came.
    current = changeTo(2, { ...grant, drafts: true });
    m.h.hidden(false);
    await m.settle();
    expect(m.calls.filter(([c]) => c === read)).toHaveLength(reads + 1);
    expect(draft.value).toHaveLength(7);
    expect(m.detail()).toContain('GPT-OSS 20B · Groq · Live · Active');

    await m.settings();
    await m.open();
    expect(m.detail()).toContain('GPT-OSS 20B · Groq · Live · Active');
    await m.h.unmount();
    m.h.mount({ initialState: { tab: 'polish' } });
    await m.settle();
    expect(m.active()).toBe('polish-gpt');
    await m.inspect('haiku');
    // The model in use says nothing about another one.
    expect(m.timing()).toBe('final');
    expect(m.detail()).toContain('GPT-OSS 20B · Groq · Live · Active');

    // Off and Revoke work during a recording. Off keeps the permission without using it.
    m.state('recording');
    await m.settle();
    current = changeTo(3, { ...grant, drafts: true, active: false });
    await m.press('Turn off');
    expect(m.detail()).toContain('GPT-OSS 20B · Groq · Live · Inactive');
    expect(m.active()).toBe('polish-off');
    current = changeTo(4, null);
    await m.press('Revoke');
    expect(m.detail()).not.toContain('Live · Inactive');
    m.state('idle');
    await m.settle();
    await m.inspect('gpt');
    expect(m.timing()).toBe('final');
    expect(m.commands).not.toContain('use_hosted_polish');

    // Echo restarted. Native numbers its statuses from the start again and has no permission.
    await m.h.unmount();
    current = unsupported;
    m.h.mount({ initialState: { tab: 'polish' } });
    await m.settle();
    await m.inspect('gpt');
    expect(m.active()).toBe('polish-off');
    expect(m.timing()).toBe('final');
    expect(m.action('Use') ?? m.action('Revoke')).toBeUndefined();
  } finally { await m.h.cleanup(); }
});

test('a Use that fails or gets another permission than the one asked for needs a new Allow', async () => {
  let version = 1, seq = 1;
  const live = { ...grant, drafts: true };
  let current = changeTo(version, null);
  let answer: () => unknown = () => current;
  const m = await mount({
    keys: async () => keys(seq, { presence: 'saved' }),
    reply: async command => (command === 'use_hosted_polish' ? answer() : current) as PolishEnvelope,
    verify: async () => current
  });
  const start = async () => {
    await m.choose('live');
    await m.press('Allow drafts');
    await m.press('Use');
  };
  const reads = () => m.calls.filter(([c]) => c === read).length;
  try {
    await m.open();
    await m.inspect('gpt');
    const wrong: (() => unknown)[] = [
      () => { throw 'stale_generation'; },
      () => changeTo(++version, { ...live, drafts: undefined }),
      () => changeTo(++version, { ...live, drafts: false }),
      () => changeTo(++version, { ...live, active: false }),
      () => changeTo(++version, { ...live, credentialGeneration: uuid(7, '9') }),
      () => changeTo(++version, { ...live, modelId: 'haiku', provider: 'anthropic' }),
      () => changeTo(++version, null)
    ];
    for (const reply of wrong) {
      answer = () => {
        const value = reply();
        // Native never answers a read with less than it has already said.
        current = changeTo(version, null);
        return value;
      };
      const before = reads();
      await start();
      expect(m.h.target.querySelector('#polish-details [role=alert]')?.textContent).toMatch(/allow access again/i);
      expect(m.action('Use')).toBeUndefined();
      expect(reads()).toBe(before + 1);
      expect(m.active()).toBe('polish-off');
      await m.publish(current = changeTo(++version, null));
    }
    // What native says after its reply counts, and the reply cannot replace it.
    const late = Promise.withResolvers<PolishEnvelope>();
    answer = () => late.promise;
    await start();
    const reply = changeTo(++version, live);
    await m.publish(current = changeTo(++version, null));
    late.resolve(reply);
    await m.settle();
    expect(m.active()).toBe('polish-off');
    expect(m.action('Use')).toBeUndefined();
    // The event can also come first with the very permission that was asked for.
    const second = Promise.withResolvers<PolishEnvelope>();
    answer = () => second.promise;
    await start();
    current = changeTo(++version, live);
    await m.publish(current);
    second.resolve(current);
    await m.settle();
    expect(m.detail()).toContain('GPT-OSS 20B · Groq · Live · Active');
    expect(m.h.target.querySelector('#polish-details [role=alert]')).toBeNull();
  } finally { await m.h.cleanup(); }
});

test('a permission that native describes wrongly is never shown or used, and the next read settles it', async () => {
  const live = { ...grant, drafts: true };
  const wrong: Record<string, unknown> = {
    'no drafts': { ...live, drafts: undefined }, 'drafts as text': { ...live, drafts: 'true' }, 'no active': { ...live, active: undefined },
    'another provider': { ...live, provider: 'openai' }, 'unknown model': { ...live, modelId: 'toString' },
    'a bad grant': { ...live, grantId: 'grant' }, 'a bad key generation': { ...live, credentialGeneration: uuid(1, '9').replace('-4000-', '-1000-') },
    'nothing at all': undefined
  };
  let version = 1;
  let current: unknown = changeTo(version, null);
  let pending: PromiseWithResolvers<PolishEnvelope> | undefined;
  const m = await mount({
    keys: async () => keys(1, { presence: 'saved' }),
    reply: async () => pending ? pending.promise : current as PolishEnvelope
  });
  try {
    await m.open();
    await m.inspect('gpt');
    for (const [reason, hosted] of Object.entries(wrong)) {
      await m.choose('live');
      await m.press('Allow drafts');
      const use = m.action('Use')!;
      pending = Promise.withResolvers();
      m.emitRaw(changeTo(++version, hosted));
      use.click();
      await m.settle();
      expect([reason, m.summary()]).toEqual([reason, 'Checking…']);
      expect(m.action('Use') ?? m.action('Allow')).toBeUndefined();
      const asked = pending;
      pending = undefined;
      asked.resolve(changeTo(++version, null));
      await m.settle();
      expect([reason, m.summary()]).toEqual([reason, 'Off']);
      expect(m.timing()).toBe('final');
    }
    // An old status is old even when it is malformed.
    await m.choose('live');
    await m.press('Allow drafts');
    m.emitRaw({ ...changeTo(version - 1, live), generation: 'x' });
    await m.settle();
    expect(m.action('Use')).toBeTruthy();
    // Without a sequence it can be the newest there is. Native answers a read with the last status it had.
    current = changeTo(version, null);
    m.emitRaw({ ...changeTo(0, live), sequence: '9' });
    await m.settle();
    expect(m.action('Use')).toBeUndefined();

    await m.publish(changeTo(++version, live));
    expect(m.detail()).toContain('Live · Active');
    current = changeTo(++version, { ...live, drafts: undefined });
    m.emitRaw(current);
    await m.settle();
    expect(m.summary()).toBe('Unavailable');
    expect(m.detail()).toContain('GPT-OSS 20B · Groq · Status unconfirmed');
    expect(m.detail()).not.toContain('Live · Active');
    expect(m.action('Allow') ?? m.action('Use') ?? m.action('Change timing')).toBeUndefined();
    // Turning off stays possible while the status is in doubt.
    expect(m.action('Turn off')?.disabled).toBeFalse();
    current = changeTo(version, { ...live, drafts: false });
    await m.press('Retry connection');
    expect(m.detail()).toContain('GPT-OSS 20B · Groq · Final only · Active');
    expect(m.commands).not.toContain('use_hosted_polish');
  } finally { await m.h.cleanup(); }
});

test('Custom instructions for a model in use are confirmed for the timing it has, not the one inspected', async () => {
  let current = changeTo(1, { ...grant, drafts: true });
  const custom = 'Keep all names.';
  const m = await mount({
    reply: async () => current,
    preferences: async () => ({ revision: 3, strength: 'medium', custom }),
    save: async () => ({ revision: 4, strength: 'custom', custom })
  });
  const warning = () => m.h.target.querySelector('#confirm-transfer')?.textContent;
  try {
    await m.open();
    await m.inspect('haiku');
    expect(m.timing()).toBe('final');
    await m.click('#strength-custom');
    await m.click('#save-strength');
    expect(warning()).toContain('GPT-OSS 20B');
    expect(warning()).toContain('Correction timing: Live');
    expect(warning()).toContain('Each request may cost money, even if you cancel.');
    expect(warning()).toContain(custom);
    const confirm = m.button('#confirm-strength');
    m.h.hidden(true);
    confirm.click();
    m.h.hidden(false);
    await m.settle();
    expect(warning()).toBeUndefined();
    await m.click('#save-strength');
    // The same model with another timing receives the words at other moments.
    const stale = m.button('#confirm-strength');
    current = changeTo(2, { ...grant, grantId: uuid(2, 'a') });
    m.emitStatus(current);
    stale.click();
    await m.settle();
    expect(m.correctionCalls.some(([command]) => command === 'save_polish_preferences')).toBeFalse();
    await m.click('#save-strength');
    expect(warning()).toContain('Correction timing: Final only');
    await m.click('#confirm-strength');
    expect(m.correctionCalls.find(([command]) => command === 'save_polish_preferences')?.[1])
      .toMatchObject({ generation: uuid(2), confirmedGrantId: uuid(2, 'a'), custom });
  } finally { await m.h.cleanup(); }
});

for (const drafts of [true, false]) {
  test(`a Custom confirmation says ${drafts ? 'Live' : 'Final only'} everywhere while the other timing is only proposed`, async () => {
    const custom = 'Keep all names.';
    const m = await mount({
      reply: async () => changeTo(1, { ...grant, drafts }),
      preferences: async () => ({ revision: 3, strength: 'medium', custom })
    });
    const exact = () => m.h.target.querySelector('#correction-strength details')!.textContent;
    const sent = { live: 'Full draft or final text', final: 'Final text only' };
    const [now, proposed] = drafts ? ['live', 'final'] as const : ['final', 'live'] as const;
    try {
      await m.open();
      await m.inspect('gpt');
      await m.press('Change timing');
      await m.choose(proposed);
      expect(exact()).toContain(sent[proposed]);
      await m.click('#strength-custom');
      await m.click('#save-strength');
      expect(m.h.target.querySelector('#confirm-transfer')!.textContent)
        .toContain(`Correction timing: ${drafts ? 'Live' : 'Final only'}`);
      expect(exact()).toContain(sent[now]);
      expect(exact()).not.toContain(sent[proposed]);
      // Without the question, the preview describes the proposal again.
      await m.click('#confirm-transfer + div button');
      expect(exact()).toContain(sent[proposed]);
    } finally { await m.h.cleanup(); }
  });
}

/** Every way a malformed status can reach the page. Each one makes 12 the newest sequence known. */
const malformedSources = ['event', 'read', 'verification', 'Turn off', 'Revoke', 'Download', 'Use'] as const;
for (const source of malformedSources) for (const active of [true, false]) {
  if (source === 'Turn off' && !active) continue;
  test(`a valid ${active ? 'active' : 'inactive'} status below a malformed one settles nothing: ${source}`, async () => {
    const live = { ...grant, drafts: true, active };
    const at = (sequence: number, hosted: unknown) => ({ ...status(sequence, 'missing'), hosted }) as PolishEnvelope;
    const broken = at(12, { ...live, drafts: undefined });
    // Use needs a page without a permission in use.
    let current = at(10, source === 'Use' ? null : live);
    let malformed = '';
    const native: Native = {
      keys: async () => keys(1, { presence: 'saved' }),
      reply: async command => command === read && malformed !== 'read' ? current : malformed ? broken : current,
      verify: async () => malformed === 'verification' ? broken : current
    };
    const m = await mount(native);
    const reads = () => m.calls.filter(([command]) => command === read).length;
    const reopen = async () => { m.h.hidden(true); m.h.hidden(false); await m.settle(); };
    const expectDoubt = () => {
      expect(m.summary()).toBe('Unavailable');
      expect(m.detail()).not.toMatch(/Live · (Active|Inactive)/);
      for (const label of ['Allow', 'Use', 'Change timing', 'Download']) expect(m.action(label)).toBeUndefined();
      expect(m.active()).toBeUndefined();
    };
    try {
      await m.open();
      await m.inspect(source === 'Download' ? 'onivo' : 'gpt');
      if (source === 'Use') {
        await m.choose('live');
        await m.press('Allow drafts');
      }
      malformed = source;
      const before = reads();
      if (source === 'event') {
        current = at(11, live);
        m.emitRaw(broken);
        await m.settle();
      } else if (source === 'read' || source === 'verification') await reopen();
      else {
        current = at(11, live);
        await m.press(source);
      }
      // One read may follow, and a stale answer to it asks for no other.
      expect(reads() - before).toBe(1);
      expectDoubt();
      malformed = '';
      current = at(11, live);
      await m.press('Retry connection');
      expect(reads() - before).toBe(2);
      expectDoubt();
      await m.publish(at(11, live));
      expectDoubt();
      if (source !== 'Use') {
        expect(m.action('Revoke')?.disabled).toBeFalse();
        expect(m.action('Turn off')?.disabled).toBe(active ? false : undefined);
      }

      // Native reaches the sequence, and the page follows.
      current = at(12, live);
      await m.press('Retry connection');
      expect(m.detail()).toContain(`GPT-OSS 20B · Groq · Live · ${active ? 'Active' : 'Inactive'}`);
      expect(m.summary()).toBe(active ? 'On · GPT-OSS 20B' : 'Off');
    } finally { await m.h.cleanup(); }
  });
}

test('overlapping reads cannot settle a malformed status, and what arrived meanwhile still counts', async () => {
  const live = { ...grant, drafts: true };
  const answers: PromiseWithResolvers<PolishEnvelope>[] = [];
  let last = changeTo(10, live);
  let waits = false;
  const m = await mount({
    keys: async () => keys(1, { presence: 'saved' }),
    reply: async () => {
      if (!waits) return last;
      answers.push(Promise.withResolvers());
      return answers.at(-1)!.promise;
    },
    verify: async () => last
  });
  const answer = async (value: PolishEnvelope) => { answers.at(-1)!.resolve(last = value); await m.settle(); };
  try {
    await m.open();
    await m.inspect('gpt');
    expect(m.detail()).toContain('Live · Active');
    waits = true;
    // This read began before the malformed status, so it needs another one after it.
    m.h.hidden(true);
    m.h.hidden(false);
    await m.settle();
    expect(answers).toHaveLength(1);
    m.emitRaw(changeTo(12, undefined));
    await answer(changeTo(11, live));
    expect(answers).toHaveLength(2);
    expect(m.detail()).toContain('Status unconfirmed');
    await answer(changeTo(12, live));
    expect(m.detail()).toContain('Live · Active');
    expect(answers).toHaveLength(2);

    // Nobody knows where this one belongs, and Off arrives before the read that shall tell.
    m.emitRaw({ ...changeTo(0, live), sequence: '13' });
    await m.settle();
    expect(answers).toHaveLength(3);
    await m.publish(changeTo(14, null));
    await answer(changeTo(13, live));
    expect(m.detail()).not.toContain('Live · Active');
    expect(m.action('Change timing')).toBeUndefined();
    expect(answers).toHaveLength(4);
    await answer(changeTo(14, null));
    expect(m.summary()).toBe('Off');
    expect(answers).toHaveLength(4);

    // An equal sequence settles it as well, because the read began later.
    m.emitRaw(null);
    await m.settle();
    expect(m.action('Allow')).toBeUndefined();
    await answer(changeTo(14, null));
    expect(m.action('Allow')).toBeTruthy();
    expect(answers).toHaveLength(5);
  } finally { await m.h.cleanup(); }
});

/** What puts a status at 10 in doubt while a command is still on its way, and a read that settles nothing. */
const doubtful: Record<string, { sequence?: unknown; read: number | null; settled: number }> = {
  'a malformed status': { sequence: 12, read: 11, settled: 12 },
  'a malformed status without a sequence': { sequence: '12', read: 9, settled: 10 },
  'a failed read': { read: null, settled: 10 }
};
for (const [cause, { sequence, read: stale, settled }] of Object.entries(doubtful)) {
  for (const order of ['before the read', 'after the read', 'after recovery'] as const) {
    test(`a local command refused ${order} cannot end the doubt from ${cause}`, async () => {
      const live = { ...grant, drafts: true };
      const at = (sequence: number) => ({ ...status(sequence, 'missing'), hosted: live }) as PolishEnvelope;
      const refused = Promise.withResolvers<PolishEnvelope>();
      let reading: PromiseWithResolvers<PolishEnvelope> | undefined;
      let current = at(10);
      const m = await mount({
        keys: async () => keys(1, { presence: 'saved' }),
        reply: async command => command === 'download_polish_model' ? refused.promise : reading ? reading.promise : current,
        verify: async () => current
      });
      const reads = () => m.calls.filter(([command]) => command === read).length;
      const refuse = async () => { refused.reject('busy'); await m.settle(); };
      const expectDoubt = async () => {
        expect(m.summary()).toBe('Unavailable');
        // The refused model, another hosted model and the one in use.
        for (const id of ['onivo', 'haiku', 'gpt']) {
          await m.inspect(id);
          const offered = ['Allow', 'Use', 'Change timing', 'Download'].filter(label => m.action(label));
          expect([id, offered]).toEqual([id, []]);
        }
        expect(m.detail()).toContain('Status unconfirmed');
        for (const label of ['Turn off', 'Revoke']) expect(m.action(label)?.disabled).toBeFalse();
      };
      const recover = async () => {
        current = at(settled);
        await m.press('Retry connection');
      };
      try {
        await m.open();
        await m.inspect('onivo');
        await m.press('Download');
        await m.inspect('gpt');
        const before = reads();
        const asked = reading = Promise.withResolvers();
        if (sequence === undefined) { m.h.hidden(true); m.h.hidden(false); }
        else m.emitRaw({ ...at(12), sequence, hosted: { ...live, drafts: undefined } });
        await m.settle();
        if (order === 'before the read') await refuse();
        reading = undefined;
        if (stale === null) asked.reject('unreachable');
        else asked.resolve(at(stale));
        await m.settle();
        if (order === 'after the read') await refuse();
        await expectDoubt();
        expect(reads() - before).toBe(1);

        await recover();
        if (order === 'after recovery') await refuse();
        expect(m.detail()).toContain('GPT-OSS 20B · Groq · Live · Active');
        expect(m.action('Change timing')?.disabled).toBeFalse();
        expect(reads() - before).toBe(2);
      } finally { await m.h.cleanup(); }
    });
  }
}

for (const active of [true, false]) {
  test(`a read below the newest known sequence cannot place an unnumbered malformed status: ${active ? 'active' : 'inactive'}`, async () => {
    const live = { ...grant, drafts: true, active };
    let current = changeTo(10, live);
    const m = await mount({
      keys: async () => keys(1, { presence: 'saved' }), reply: async () => current, verify: async () => current
    });
    const reads = () => m.calls.filter(([command]) => command === read).length;
    const unnumbered = async () => { m.emitRaw({ ...changeTo(0, live), sequence: undefined }); await m.settle(); };
    const expectDoubt = (count: number) => {
      expect(m.summary()).toBe('Unavailable');
      expect(m.action('Allow') ?? m.action('Use') ?? m.action('Change timing')).toBeUndefined();
      expect(m.action('Revoke')?.disabled).toBeFalse();
      // Every status that came asked for one read at most.
      expect(reads()).toBe(count);
    };
    const expectSettled = (count: number) => {
      expect(m.detail()).toContain(`GPT-OSS 20B · Groq · Live · ${active ? 'Active' : 'Inactive'}`);
      expect(m.action(active ? 'Change timing' : 'Allow')?.disabled).toBeFalse();
      expect(reads()).toBe(count);
    };
    try {
      await m.open();
      await m.inspect('gpt');
      const before = reads();
      expectSettled(before);
      current = changeTo(9, live);
      await unnumbered();
      expectDoubt(before + 1);
      // This event may be older than the malformed one. The read it asks for is still below it.
      m.emitRaw(changeTo(11, live));
      await m.settle();
      expectDoubt(before + 2);
      current = changeTo(10, live);
      await m.press('Retry connection');
      expectDoubt(before + 3);
      current = changeTo(11, live);
      await m.press('Retry connection');
      expectSettled(before + 4);

      // The newest known sequence can come from a malformed status as well.
      current = changeTo(12, live);
      m.emitRaw(changeTo(13, undefined));
      await m.settle();
      await unnumbered();
      expectDoubt(before + 6);
      m.emitRaw(changeTo(14, live));
      await m.settle();
      expectDoubt(before + 7);
      // What Revoke answers needs a read too, and that one settles it.
      current = changeTo(15, null);
      await m.press('Revoke');
      expect(m.summary()).toBe('Off');
      expect(m.action('Allow')?.disabled).toBeFalse();
      expect(reads()).toBe(before + 8);
    } finally { await m.h.cleanup(); }
  });
}

test('only the inspection of its own key may change a key while an Allow lasts', async () => {
  let seq = 0;
  let others = 0;
  let pending = Promise.withResolvers<CredentialSnapshot>();
  /** The rows as they are now. Every step has a later sequence. */
  const now = (own: number, changes: Partial<CredentialSnapshot> = {}): CredentialSnapshot => {
    const next = keys(own, { presence: changes.operation ? 'unknown' : 'saved' });
    if (others) next.entries.find(e => e.provider === 'openai')!.generation = uuid(others, '8');
    return { ...next, ...changes, sequence: ++seq };
  };
  const inspecting = { operation: operation(1, 'checking').operation };
  const m = await mount({ keys: async command => command === keyRead ? keys() : pending.promise });
  let own = 0;
  /** Another key each time, which Echo has not looked up. */
  const fresh = async () => {
    const next = now(++own);
    next.entries.find(e => e.provider === 'groq')!.presence = 'unknown';
    m.emitKeys(next);
    await m.settle();
    pending = Promise.withResolvers();
    await m.press('Allow');
    expect(m.action('Use')).toBeUndefined();
  };
  try {
    await m.open();
    await m.inspect('gpt');
    const during: Record<string, () => void> = {
      'its own start': () => m.emitKeys(now(++own, inspecting)),
      'the same rows again': () => { m.emitKeys(now(++own, inspecting)); m.emitKeys(now(own, inspecting)); },
      'its own finish': () => {
        m.emitKeys(now(++own, inspecting));
        const finished = now(++own);
        m.emitKeys(finished);
        pending.resolve(finished);
      },
      'another key': () => { others++; m.emitKeys(now(++own, inspecting)); },
      'another key in the reply': () => { m.emitKeys(now(++own, inspecting)); others++; },
      'its own key outside the inspection': () => { m.emitKeys(now(++own, inspecting)); m.emitKeys(now(++own)); },
      'a second start': () => { m.emitKeys(now(++own, inspecting)); m.emitKeys(now(++own, inspecting)); }
    };
    const allowed = ['its own start', 'the same rows again', 'its own finish'];
    for (const [reason, change] of Object.entries(during)) {
      await fresh();
      change();
      await m.settle();
      pending.resolve(now(++own));
      await m.settle();
      expect([reason, !!m.action('Use')]).toEqual([reason, allowed.includes(reason)]);
    }

    // After Allow, the same rows keep it and another key ends it, also before the page repaints.
    await m.press('Allow');
    m.emitKeys(now(own));
    await m.settle();
    const use = m.action('Use')!;
    others++;
    m.emitKeys(now(own));
    use.click();
    await m.settle();
    expect(m.action('Use')).toBeUndefined();
    expect(m.commands).not.toContain('use_hosted_polish');
    await m.press('Allow');
    await m.press('Use');
    expect(m.commands).toContain('use_hosted_polish');
  } finally { await m.h.cleanup(); }
});

for (const editing of [false, true]) {
  test(`Cancel ${editing ? 'in the key editor' : 'beside the key'} ends the Allow at once, whatever native answers`, async () => {
    let seq = 0;
    let inspection = Promise.withResolvers<CredentialSnapshot>();
    let cancelling = Promise.withResolvers<CredentialSnapshot>();
    const m = await mount({ keys: async command => command === keyRead ? keys()
      : command === 'cancel_provider_credential' ? cancelling.promise : inspection.promise });
    const found = () => keys(++seq, { presence: 'saved' });
    try {
      await m.open();
      await m.inspect('gpt');
      if (editing) await m.press('Manage key');
      const orders: Record<string, (cancel: HTMLButtonElement) => Promise<void>> = {
        'the inspection answers first': async cancel => {
          cancel.click();
          inspection.resolve(found());
          await m.settle();
          expect(!!m.action('Use')).toBeFalse();
          cancelling.resolve(operation(seq, 'cancelling'));
        },
        'the cancellation fails': async cancel => {
          cancel.click();
          cancelling.reject('committed');
          await m.settle();
          inspection.resolve(found());
        },
        'the inspection had finished': async cancel => {
          // The operation is over, but the page still shows its Cancel.
          const finished = found();
          m.emitKeys(finished);
          cancel.click();
          inspection.resolve(finished);
        },
        'the cancellation works': async cancel => {
          cancel.click();
          cancelling.resolve(operation(++seq, 'cancelling'));
          await m.settle();
          inspection.resolve({ ...keys(++seq), errorCode: 'cancelled' });
        }
      };
      for (const [order, run] of Object.entries(orders)) {
        inspection = Promise.withResolvers();
        cancelling = Promise.withResolvers();
        m.emitKeys(keys(++seq));
        await m.settle();
        await m.choose('live');
        await m.press('Allow drafts');
        m.emitKeys(operation(++seq, 'checking'));
        await m.settle();
        const cancel = m.h.target.querySelector<HTMLButtonElement>(`${editing ? '.key-editor ' : ''}[data-operation]`)!;
        await run(cancel);
        await m.settle();
        expect([order, !!m.action('Use')]).toEqual([order, false]);
        expect(m.h.target.querySelector('#polish-details [role=alert]')?.textContent)
          .toBe(order === 'the cancellation works' ? 'Cancelled. The key didn’t change.' : undefined);
        // The user can allow it again.
        if (order === 'the cancellation works') continue;
        await m.press('Allow drafts');
        expect(m.action('Use')).toBeTruthy();
      }
      expect(m.commands).not.toContain('use_hosted_polish');
    } finally { await m.h.cleanup(); }
  });
}
