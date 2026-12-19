import { expect, test } from 'bun:test';
import type { HTMLButtonElement, HTMLInputElement } from 'happy-dom';
import { defaultSettings, type EchoSettings } from '../src/lib/core/settings';
import type { PolishEnvelope } from '../src/lib/runtime/desktop/polish-client';
import type { PolishTestCapabilities } from '../src/lib/ui/dashboard/panels/polish-controller';
import { clientHarness } from './helpers/mount-svelte';

const groq = 'groq-whisper-turbo';
const event = 'echo-polish-status';
const read = 'get_polish_status';
const importLocation = '~/Library/Application Support/app.echostt.desktop/polish/import';
function status(sequence: number, state: PolishEnvelope['state'], extra: Partial<PolishEnvelope> = {}): PolishEnvelope {
  return {
    sequence, generation: `00000000-0000-4000-8000-${String(sequence).padStart(12, '0')}`,
    operationId: null, state, selected: state === 'active', installed: ['installed', 'starting', 'active', 'stopping', 'removing'].includes(state),
    progress: null, modelBytes: 529289408, runtimeBytes: 35006808, importLocation, errorCode: null, ...extra
  };
}
const unsupported = status(0, 'unavailable', { importLocation: null, errorCode: 'unsupported_platform' });
type Native = {
  tab?: 'history' | 'settings' | 'polish';
  listen?: () => Promise<void>;
  reply?: (command: string) => Promise<PolishEnvelope>;
};
function doubles(): Required<PolishTestCapabilities> {
  return {
    onivo: {
      listen: async () => () => {},
      read: async () => status(0, 'missing'),
      setup: async () => status(1, 'setting_up', { progress: 57, operationId: 'setup' }),
      cancel: async () => status(2, 'missing'),
      use: async () => status(7, 'active'),
      stop: async () => status(8, 'installed', { selected: true }),
      off: async () => status(9, 'installed'),
      remove: async () => status(10, 'missing')
    },
    qwen: { async check() { return true; }, async use() {} }
  };
}

async function mount(polishTestCapabilities?: PolishTestCapabilities, initial: Partial<EchoSettings> = {}, native: Native = {}) {
  const h = await clientHarness(new URL('../src/lib/ui/dashboard/DashboardApp.svelte', import.meta.url));
  const callbacks = new Map<number, (value: unknown) => void>();
  const listeners = new Map<string, number>();
  const calls: [string, unknown][] = [];
  const commands: string[] = [];
  let sequence = 1, revision = 1, callbackId = 0;
  let settings: EchoSettings = { ...defaultSettings, language: 'es', providerKeySaved: { [groq]: true }, ...initial };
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
          if (args.event === event) {
            calls.push([command, event]);
            if (command.endsWith('|listen')) await native.listen?.();
          }
          if (command.endsWith('|listen')) listeners.set(args.event, args.handler);
          return args.handler;
        }
        commands.push(command);
        if (/polish|onivo/.test(command)) {
          calls.push([command, args]);
          return native.reply ? native.reply(command) : unsupported;
        }
        switch (command) {
          case 'plugin:window|is_maximized': return false;
          case 'get_desktop_runtime_snapshot': return { sequence, snapshot };
          case 'get_persisted_settings': return { revision, settings };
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
  h.mount({ initialState: { tab: native.tab ?? 'settings' }, polishTestCapabilities });
  await settle();
  return {
    h, commands, calls, settle, click, button, action,
    emitStatus: (value: PolishEnvelope) => emit(event, value),
    async publish(value: PolishEnvelope) { emit(event, value); await settle(); },
    open: () => click('nav [aria-label="Polish"]'),
    settings: () => click('nav [aria-label="Settings"]'),
    summary: () => h.target.querySelector('.page-header [role=status]')!.textContent,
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

test('Polish has its own destination and passive catalog with keyboard access to details and Transcription', async () => {
  const m = await mount();
  try {
    expect(m.calls).toEqual([]);
    await m.open();
    const before = [...m.commands];
    expect(m.focus() === m.button('nav [aria-label="Polish"]')).toBeTrue();
    expect(m.button('nav [aria-current="page"]').getAttribute('aria-label')).toBe('Polish');
    expect(m.h.target.querySelector('main h1')?.textContent).toBe('Polish');
    expect(m.h.target.querySelector('main')?.textContent).not.toContain('Back to Settings');
    const models = ['Off', 'ONIVO v2', 'S1-mini by Superwhisper', 'Qwen 3.8 27B', 'GPT-OSS 20B', 'Haiku 5.5', 'Sonnet 5.5', 'Ministral 3 3B'];
    const rows = [...m.h.target.querySelectorAll<HTMLButtonElement>('button[aria-controls="polish-details"]')];
    expect(rows).toHaveLength(8);
    expect(rows.filter(row => row.textContent.includes('Later'))).toHaveLength(5);
    for (const [index, row] of rows.entries()) {
      expect(row.textContent).toContain(models[index]);
      await m.click('#' + row.id);
      expect(m.h.target.querySelectorAll('[aria-pressed=true]')).toHaveLength(1);
      expect(row.getAttribute('aria-pressed')).toBe('true');
      expect(m.active()).toBe('polish-off');
      expect(m.detail()).toContain(models[index]);
      if (index === 1 || index === 3) expect(m.detail()).toContain('unavailable');
      if (index < 3) expect(m.detail()).toContain('$0');
      if (row.textContent.includes('Later')) expect(m.detail()).toContain('planned');
      expect(m.detail()).not.toMatch(/Use ONIVO|Set up ONIVO|Allow Groq|Use Qwen|Revoke consent/);
    }
    await m.click('#polish-ministral + button');
    expect(m.focus()?.id).toBe('polish-title');
    await m.press('↑ Back');
    expect(m.focus()?.id).toBe('polish-ministral');
    expect(m.commands).toEqual(before);
    expect(m.summary()).toContain('Off');
    await m.settings();
    expect(m.focus() === m.button('nav [aria-label="Settings"]')).toBeTrue();
    expect(m.h.target.querySelector('select')?.value).toBe('es');
    await m.open();
    await m.click('.dashboard-status');
    expect(m.focus()?.id).toBe('settings-permissions');
    const main = m.h.target.querySelector('main')!;
    main.scrollTop = 200;
    await m.open();
    expect(main.scrollTop).toBe(0);
    await m.inspect('qwen');
    expect(m.detail()).toContain('Groq key saved');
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
    expect(m.commands.filter(command => /update_persisted_settings|probe_provider|download|install_|set_provider/.test(command))).toEqual([]);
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
    for (const [model, usd] of Object.entries({ qwen: '0.64', gpt: '0.087', haiku: '0.08', sonnet: '1.60', ministral: '0.04' })) {
      await m.inspect(model);
      expect(amount()).toBe('$' + usd);
      expect(m.detail()).toContain('Dec 19, 2026');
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
  const caps = doubles();
  let publish!: (value: PolishEnvelope) => void;
  caps.onivo.listen = async receive => { publish = receive; return () => {}; };
  caps.onivo.setup = async () => {
    const started = status(1, 'setting_up', { progress: 57, operationId: 'setup' });
    publish(started);
    return started;
  };
  const m = await mount(caps);
  try {
    await m.open();
    const before = [...m.commands];
    await m.inspect('onivo');
    expect(m.h.target.textContent).toContain('Simulation');
    await m.press('Set up');
    expect(m.detail()).toContain('57%');
    m.expectStatusFocus();
    await m.press('Cancel');
    m.expectStatusFocus();
    caps.onivo.setup = async () => { throw new Error('private'); };
    await m.press('Set up');
    expect(m.detail()).toContain('unavailable');
    expect(m.detail()).not.toContain('private');
    await m.inspect('qwen');
    await m.press('Check');
    await m.press('Allow');
    await m.press('Use');
    expect(m.active()).toBe('polish-qwen');
    await m.inspect('onivo');
    caps.onivo.read = async () => status(2, 'missing');
    await m.press('Retry');
    caps.onivo.setup = async () => status(3, 'setting_up', { progress: 100, operationId: 'setup2' });
    await m.press('Set up');
    expect(m.detail()).toContain('Verifying');
    const summary = m.h.target.querySelector('#polish-details [role=status]')!.textContent;
    expect(summary).toContain('Qwen 3.8 27B');
    expect(summary).toContain('100%');
    expect(m.summary()).toContain('Qwen 3.8 27B');
    expect(m.summary()).toContain('100%');
    await m.inspect('qwen');
    await m.press('Turn off');
    expect(m.active()).toBe('polish-off');
    await m.inspect('onivo');
    expect(m.action('Cancel')).toBeTruthy();
    publish(status(4, 'failed', { errorCode: 'invalid_files' }));
    await m.settle();
    expect(m.detail()).toContain('Verification failed');
    expect(m.action('Use')).toBeUndefined();
    caps.onivo.read = async () => status(5, 'missing');
    await m.press('Recheck');
    caps.onivo.setup = async () => status(6, 'installed');
    await m.press('Set up');
    expect(m.active()).toBe('polish-off');
    await m.press('Use');
    expect(m.active()).toBe('polish-onivo');
    await m.press('Stop');
    expect(m.active()).toBe('polish-onivo');
    expect(m.detail()).toContain('Verified');
    expect(m.action('Remove')).toBeUndefined();
    expect(m.commands).toEqual(before);
    expect(m.summary()).toContain('ONIVO stopped');
    await m.settings();
    const afterBack = [...m.commands];
    // Settings may repeat its initial reads on remount.
    for (const command of afterBack.slice(before.length)) {
      expect(command).toStartWith('get_');
      expect(before).toContain(command);
    }
    await m.open();
    await m.inspect('off');
    expect(m.active()).toBe('polish-onivo');
    await m.press('Turn off');
    await m.inspect('onivo');
    await m.press('Remove');
    m.state('requesting_microphone');
    m.state('idle');
    await m.settle();
    expect(m.action('Confirm removal')).toBeUndefined();
    await m.press('Remove');
    await m.press('Confirm removal');
    publish(status(3, 'setting_up', { progress: 92 }));
    await m.settle();
    expect(m.action('Set up')).toBeTruthy();
    expect(m.calls).toEqual([]);
    expect(m.detail()).not.toMatch(/92%|Verified/);
    expect(m.commands).toEqual(afterBack);
  } finally { await m.h.cleanup(); }
});

test('an unavailable local engine and a missing Groq marker block setup even in simulation', async () => {
  const caps = doubles();
  caps.onivo.read = async () => unsupported;
  const m = await mount(caps, { transcriptionSource: 'local', providerKeySaved: {} });
  try {
    await m.open();
    await m.inspect('onivo');
    expect(m.action('Set up')).toBeUndefined();
    expect(m.detail()).toContain('engine is unavailable');
    await m.inspect('qwen');
    expect(m.detail()).toContain('No Groq key');
    expect(m.action('Check')).toBeUndefined();
    expect(m.commands).not.toContain('provider_api_key_presence');
  } finally { await m.h.cleanup(); }
});

test('Qwen requires readiness, separate consent and Use, and loses authority on revoke or marker changes', async () => {
  const caps = doubles();
  caps.qwen.check = async () => false;
  const m = await mount(caps);
  try {
    await m.open();
    await m.inspect('qwen');
    await m.press('Check');
    expect(m.detail()).toContain('Qwen unavailable');
    expect(m.action('Allow')).toBeUndefined();
    caps.qwen.check = async () => true;
    await m.press('Check');
    expect(m.action('Use')).toBeUndefined();
    await m.press('Allow');
    await m.inspect('gpt');
    expect(m.action('Use')).toBeUndefined();
    await m.inspect('qwen');
    expect(m.active()).toBe('polish-off');
    await m.press('Use');
    expect(m.active()).toBe('polish-qwen');
    await m.press('Turn off');
    expect(m.active()).toBe('polish-off');
    await m.press('Use');
    await m.press('Revoke');
    expect(m.active()).toBe('polish-off');
    expect(m.action('Use')).toBeUndefined();
    await m.press('Check');
    await m.press('Allow');
    await m.press('Use');
    await m.commit({ providerKeyStatuses: { [groq]: 'invalid' } });
    expect(m.active()).toBe('polish-off');
    expect(m.action('Check')).toBeUndefined();
    await m.commit({ providerKeyStatuses: { [groq]: 'valid' } });
    expect(m.action('Use')).toBeUndefined();
    await m.press('Check');
    await m.press('Allow');
    await m.press('Use');
    await m.settings();
    await m.open();
    expect(m.summary()).toContain('Qwen');
    expect(m.action('Revoke')).toBeTruthy();
    await m.settings();
    m.credentials(Promise.resolve({ [groq]: false }));
    await m.settle();
    await m.open();
    expect(m.summary()).toContain('Off');
    await m.settings();
    m.credentials(Promise.resolve({ [groq]: true }));
    await m.settle();
    await m.open();
    await m.press('Check');
    await m.press('Allow');
    await m.press('Use');
    await m.commit({ providerKeySaved: { [groq]: false } });
    expect(m.active()).toBe('polish-off');
    expect(m.action('Use')).toBeUndefined();
    expect(m.commands.filter(command => /probe|update_persisted_settings/.test(command))).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('saved-to-saved rotation, revocation and navigation discard pending Qwen activation', async () => {
  const caps = doubles();
  const m = await mount(caps);
  try {
    await m.open();
    await m.inspect('qwen');
    for (const reason of ['rotation', 'revoke', 'navigate']) {
      const late = Promise.withResolvers<void>();
      let signal!: AbortSignal;
      caps.qwen.use = (_, next) => { signal = next; return late.promise; };
      await m.press('Check');
      await m.press('Allow');
      await m.press('Use');
      if (reason === 'rotation') {
        const pending = Promise.withResolvers<Record<string, boolean>>();
        m.credentials(pending.promise);
        await m.settle();
        expect(m.action('Check')).toBeUndefined();
        expect(m.action('Revoke')).toBeUndefined();
        pending.resolve({ [groq]: true });
      } else if (reason === 'revoke') await m.press('Revoke');
      else {
        await m.click('nav [aria-label="Settings"]');
        await m.open();
      }
      expect(signal.aborted).toBeTrue();
      late.resolve();
      await m.settle();
      expect(m.active()).toBe('polish-off');
      expect(m.action('Use')).toBeUndefined();
      expect(m.action('Check')).toBeTruthy();
      if (reason === 'navigate') {
        await m.press('Check');
        expect(m.action('Use')).toBeTruthy();
        expect(m.action('Revoke')).toBeTruthy();
      }
    }
  } finally { await m.h.cleanup(); }
});

test('dictation locks every phase and stale results stay discarded across idle and remount', async () => {
  const caps = doubles();
  const late = Promise.withResolvers<PolishEnvelope>();
  let publish!: (value: PolishEnvelope) => void;
  caps.onivo.listen = async receive => { publish = receive; return () => {}; };
  caps.onivo.setup = () => late.promise;
  const m = await mount(caps);
  try {
    await m.open();
    await m.inspect('onivo');
    await m.press('Set up');
    publish(status(1, 'setting_up', { operationId: 'setup' }));
    for (const phase of ['requesting_microphone', 'recording', 'stopping', 'transcribing', 'inserting']) {
      m.state(phase);
      await m.settle();
      expect(m.action('Cancel')?.disabled).toBe(true);
      await m.inspect('qwen');
      expect(m.action('Check')?.disabled).toBe(true);
      await m.inspect('onivo');
    }
    m.state('idle');
    publish(status(2, 'missing'));
    await m.settle();
    expect(m.action('Set up')?.disabled).toBe(false);
    await m.settings();
    await m.open();
    late.reject(new Error('stale failure'));
    await m.settle();
    expect(m.detail()).not.toContain('failed');
    await m.inspect('qwen');
    const checking = Promise.withResolvers<boolean>();
    caps.qwen.check = () => checking.promise;
    await m.press('Check');
    m.state('requesting_microphone');
    m.state('idle');
    checking.resolve(true);
    await m.settle();
    expect(m.action('Allow')).toBeUndefined();
    expect(m.action('Check')?.disabled).toBe(false);
    caps.qwen.check = async () => true;
    await m.press('Check');
    await m.press('Allow');
    const activation = Promise.withResolvers<void>();
    caps.qwen.use = () => activation.promise;
    await m.press('Use');
    m.state('recording');
    m.state('idle');
    activation.resolve();
    await m.settle();
    expect(m.active()).toBe('polish-off');
  } finally { await m.h.cleanup(); }
});

test('only Polish subscribes to native Polish before reading, and browsing never mutates it', async () => {
  const m = await mount(undefined, {}, { tab: 'history', reply: async () => status(0, 'missing') });
  try {
    expect(m.calls).toEqual([]);
    await m.settings();
    expect(m.calls).toEqual([]);
    await m.open();
    expect(m.calls).toEqual([['plugin:event|listen', event], [read, {}]]);
    const before = [...m.commands];
    await m.open();
    await m.inspect('onivo');
    for (const text of [importLocation + '/', 'ONIVO-Qwen3.5-0.8B-LoRA-Q4_K_M.gguf', 'b13171/', '36 entries',
      'relative aliases', '529 MB', '35 MB', '564 MB']) expect(m.detail()).toContain(text);
    expect(m.action('Set up')).toBeTruthy();
    expect(m.action('Use')).toBeUndefined();
    expect(m.commands).toEqual(before);
    await m.settings();
    await m.open();
    await m.h.unmount();
    expect(m.calls).toEqual([['plugin:event|listen', event], [read, {}], [read, {}], ['plugin:event|unlisten', event]]);
  } finally { await m.h.cleanup(); }
});

const operationId = '00000000-0000-4000-8000-100000000001';
function proof(sequence: number) {
  return { generation: status(sequence, 'installed').generation };
}

test('buttons cannot target a new generation before the dashboard repaints', async () => {
  const m = await mount(undefined, {}, { reply: async () => status(0, 'installed') });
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
  const m = await mount(undefined, {}, { reply: async () => status(0, 'starting', { operationId }) });
  try {
    await m.open();
    await m.inspect('onivo');
    const before = [...m.calls];
    const stale = m.action('Cancel')!;
    const next = status(1, 'setting_up', { operationId: proof(1).generation, progress: 10 });
    m.emitStatus(next);
    stale.click();
    await m.settle();
    expect(m.calls).toEqual(before);
    const current = m.action('Cancel')!;
    m.emitStatus({ ...next, sequence: 2, progress: 20 });
    current.click();
    await m.settle();
    expect(m.calls).toEqual([...before, ['cancel_polish', { operationId: next.operationId }]]);
  } finally { await m.h.cleanup(); }
});

test('progress survives navigation and Cancel targets the current operation before setup or startup replies', async () => {
  const setup = Promise.withResolvers<PolishEnvelope>();
  const start = Promise.withResolvers<PolishEnvelope>();
  const cancel = Promise.withResolvers<PolishEnvelope>();
  let cancellingSetup = true;
  const m = await mount(undefined, {}, { reply: async command => {
    if (command === 'setup_onivo') return setup.promise;
    if (command === 'use_onivo') return start.promise;
    if (command === 'cancel_polish') return cancellingSetup ? cancel.promise : status(12, 'stopping', { operationId: proof(11).generation });
    return status(0, 'missing');
  } });
  try {
    await m.open();
    await m.inspect('onivo');
    await m.press('Set up');
    expect(m.action('Set up')?.disabled).toBeTrue();
    m.expectStatusFocus();
    await m.publish(status(1, 'setting_up', { operationId, progress: 12 }));
    m.expectStatusFocus();
    expect(m.summary()).toContain('12%');
    await m.settings();
    await m.publish(status(2, 'setting_up', { operationId, progress: 60, ...proof(1) }));
    expect(m.focus() === m.button('nav [aria-label="Settings"]')).toBeTrue();
    await m.click('nav [aria-label="History"]');
    await m.click('nav [aria-label="Settings"]');
    await m.open();
    expect(m.detail()).toContain('60%');
    await m.publish(status(2, 'installed'));
    await m.publish(status(1, 'missing'));
    expect(m.detail()).toContain('60%');
    m.action('Cancel')!.focus();
    await m.publish(status(3, 'setting_up', { operationId, progress: 100, ...proof(1) }));
    expect(m.focus() === m.action('Cancel')).toBeTrue();
    expect(m.detail()).toContain('Verifying');
    expect(m.action('Use')).toBeUndefined();
    await m.press('Cancel');
    m.expectStatusFocus();
    setup.reject(new Error('stale error'));
    await m.settle();
    expect(m.action('Cancel')?.disabled).toBeTrue();
    m.button('#polish-onivo').focus();
    cancel.resolve(status(8, 'stopping', { operationId, installed: false }));
    cancellingSetup = false;
    await m.settle();
    expect(m.action('Cancel')).toBeUndefined();
    expect(m.detail()).toContain('Stopping');
    await m.publish(status(9, 'missing'));
    expect(m.focus()?.id).toBe('polish-onivo');
    expect(m.action('Set up')?.disabled).toBeFalse();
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
    const startup = status(11, 'starting', { operationId: proof(11).generation });
    await m.publish(startup);
    m.expectStatusFocus();
    expect(m.summary()).toContain('Starting');
    await m.click('nav [aria-label="History"]');
    await m.click('nav [aria-label="Settings"]');
    await m.open();
    expect(m.summary()).toContain('Starting');
    expect(m.active()).toBe('polish-off');
    await m.press('Cancel');
    expect(m.detail()).toContain('Stopping');
    await m.publish(status(13, 'installed'));
    start.resolve(startup);
    await m.settle();
    expect(m.action('Use')?.disabled).toBeFalse();
    expect(m.calls).toEqual([
      ['plugin:event|listen', event], [read, {}], ['setup_onivo', proof(0)], [read, {}],
      ['cancel_polish', { operationId }], ['use_onivo', proof(10)], [read, {}],
      ['cancel_polish', { operationId: startup.operationId }]
    ]);
    expect(m.commands.filter(c => /provider|settings|permission|download|install/.test(c)
      && !c.startsWith('get_') && c !== 'provider_api_key_presence')).toEqual([]);
  } finally { await m.h.cleanup(); }
});

test('finishing setup preserves the keyboard return position while the dashboard is unfocused', async () => {
  const setup = status(1, 'setting_up', { operationId, progress: 60 });
  const m = await mount(undefined, {}, { reply: async () => setup });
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
    await m.publish({ ...setup, sequence: 2, progress: 100 });
    expect(m.focus() === cancel).toBeTrue();
    await m.publish(status(3, 'installed'));
    expect(m.h.window.document.hasFocus()).toBeFalse();
    m.h.focus(true);
    m.expectStatusFocus();
  } finally {
    elements.querySelector = query;
    await m.h.cleanup();
  }
});

test('native active, Stop, explicit restart, Off and removal follow the current generation', async () => {
  let current = status(20, 'active');
  const m = await mount(undefined, {}, { reply: async () => current });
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
    expect(m.h.target.querySelector('select')?.value).toBe('es');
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
    expect(m.detail()).toContain('imports stay');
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
      } else if (change === 'sequence') await m.publish(status(27, 'installed', proof(26)));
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
    expect(m.action('Set up')).toBeTruthy();
    expect(m.calls).toEqual([
      ['plugin:event|listen', event], [read, {}], ['stop_onivo', proof(20)], ['plugin:event|unlisten', event],
      ['plugin:event|listen', event], [read, {}], [read, {}],
      ['use_onivo', proof(22)], ['turn_off_polish', proof(24)], [read, {}], [read, {}], ['remove_onivo', proof(28)]
    ]);
  } finally { await m.h.cleanup(); }
});

test('native failures give safe recovery, never replay refused commands and never expose raw errors', async () => {
  const native: Native = { reply: async () => status(0, 'missing') };
  const m = await mount(undefined, {}, native);
  try {
    await m.open();
    await m.inspect('onivo');
    native.reply = async () => status(2, 'failed', { errorCode: 'import_missing' });
    await m.press('Set up');
    expect(m.detail()).toContain('Import files are missing');
    native.reply = async () => status(4, 'failed', { errorCode: 'invalid_files' });
    await m.press('Set up');
    expect(m.detail()).toContain('Verification failed');
    expect(m.detail()).toContain('quit Echo');
    expect(m.detail()).toContain('safekeeping');
    await m.press('Recheck');
    expect(m.h.target.querySelector('#polish-details [role=alert]')?.textContent).toContain('Import files and storage');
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
    expect(m.h.target.querySelector('#polish-details [role=alert]')?.textContent).toContain('Import files and storage');
    expect(m.action('Use') ?? m.action('Remove')).toBeUndefined();
    expect(m.calls.filter(([command]) => command === 'use_onivo')).toEqual([
      ['use_onivo', proof(5)], ['use_onivo', proof(5)]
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
  const m = await mount(undefined, {}, native);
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
  const m = await mount(undefined, {}, { tab: 'polish', listen: () => registration.promise });
  try {
    expect(m.summary()).toContain('Checking');
    await m.h.unmount();
    registration.resolve();
    await m.settle();
    expect(m.calls).toEqual([['plugin:event|listen', event], ['plugin:event|unlisten', event]]);
  } finally { await m.h.cleanup(); }
});

test('Qwen stays selected and named through ONIVO startup cancellation and removal', async () => {
  const caps = doubles();
  let publish!: (value: PolishEnvelope) => void;
  caps.onivo.listen = async receive => { publish = receive; return () => {}; };
  caps.onivo.read = async () => status(0, 'installed');
  caps.onivo.use = async () => status(1, 'starting', { operationId });
  caps.onivo.cancel = async () => status(2, 'stopping', { operationId });
  caps.onivo.remove = async () => status(4, 'removing', { operationId });
  const m = await mount(caps);
  try {
    await m.open();
    await m.inspect('qwen');
    await m.press('Check');
    await m.press('Allow');
    await m.press('Use');
    await m.inspect('onivo');
    await m.press('Use');
    expect(m.summary()).toContain('Starting ONIVO');
    expect(m.summary()).toContain('Qwen 3.8 27B');
    await m.press('Cancel');
    expect(m.summary()).toContain('Stopping ONIVO');
    expect(m.summary()).toContain('Qwen 3.8 27B');
    publish(status(3, 'installed'));
    await m.settle();
    await m.press('Remove');
    await m.open();
    await m.press('Confirm removal');
    expect(m.active()).toBe('polish-qwen');
    expect(m.detail()).toContain('Removing ONIVO');
    expect(m.detail()).toContain('Qwen 3.8 27B');
    await m.inspect('haiku');
    expect(m.summary()).toContain('On · Qwen 3.8 27B');
    expect(m.summary()).toContain('Removing ONIVO');
  } finally { await m.h.cleanup(); }
});

test('reselecting Polish keeps pending checks, leaving aborts them and saved consent follows the credential', async () => {
  const caps = doubles();
  const check = Promise.withResolvers<boolean>();
  let signal!: AbortSignal;
  caps.qwen.check = (_, next) => { signal = next; return check.promise; };
  const m = await mount(caps);
  try {
    await m.open();
    await m.inspect('qwen');
    await m.press('Check');
    await m.open();
    expect(signal.aborted).toBeFalse();
    await m.click('.dashboard-status');
    expect(signal.aborted).toBeTrue();
    await m.open();
    check.resolve(true);
    await m.settle();
    expect(m.action('Allow')).toBeUndefined();
    await m.press('Check');
    expect(m.action('Allow')).toBeTruthy();
    await m.settings();
    await m.open();
    expect(m.action('Allow')).toBeUndefined();
    await m.press('Check');
    await m.press('Allow');
    await m.settings();
    await m.open();
    expect(m.action('Revoke')).toBeTruthy();
    await m.press('Use');
    await m.settings();
    m.credentials(Promise.resolve({ [groq]: true }));
    await m.settle();
    await m.open();
    expect(m.active()).toBe('polish-off');
    expect(m.action('Revoke') ?? m.action('Use')).toBeUndefined();
    await m.press('Check');
    expect(m.action('Allow')).toBeTruthy();
  } finally { await m.h.cleanup(); }
});
