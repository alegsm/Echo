import { expect, test } from 'bun:test';
import type { HTMLButtonElement, HTMLInputElement } from 'happy-dom';
import { defaultSettings, type EchoSettings } from '../src/lib/core/settings';
import type { PolishTestCapabilities } from '../src/lib/ui/dashboard/panels/polish-controller';
import { clientHarness } from './helpers/mount-svelte';

const groq = 'groq-whisper-turbo';
function doubles(): Required<PolishTestCapabilities> {
  return {
    onivo: {
      engineAvailable: true, async install(report) { report(100); }, async verify() { return true; },
      async use() { return 'resident'; }, async stop() {}, async remove() {}
    },
    qwen: { async check() { return true; }, async use() {} }
  };
}

async function mount(polishTestCapabilities?: PolishTestCapabilities, initial: Partial<EchoSettings> = {}) {
  const h = await clientHarness(new URL('../src/lib/ui/dashboard/DashboardApp.svelte', import.meta.url));
  const callbacks = new Map<number, (value: unknown) => void>();
  const listeners = new Map<string, number>();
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
          if (command.endsWith('|listen')) listeners.set(args.event, args.handler);
          return args.handler;
        }
        commands.push(command);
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
  h.mount({ initialState: { tab: 'settings' }, polishTestCapabilities });
  await settle();
  return {
    h, commands, settle, click, button, action,
    open: () => click('#settings-polish'),
    inspect: (id: string) => click('#polish-' + id),
    press: (text: string) => click('!' + text),
    detail: () => h.target.querySelector('#polish-details')!.textContent,
    active: () => h.target.querySelector('button:has(.active-label)')?.id,
    focus: () => h.window.document.activeElement,
    state(state: string) { emit('echo-desktop-state', { sequence: ++sequence, snapshot: { ...snapshot, state } }); },
    credentials(next?: typeof presence) { presence = next; emit('echo-credentials-updated', {}); },
    async commit(patch: Partial<EchoSettings>) {
      settings = { ...settings, ...patch };
      emit('echo-settings-committed', { revision: ++revision, changedFields: Object.keys(patch) });
      await settle();
    }
  };
}

test('Polish opens within Settings, inspects every candidate without native work and restores focus', async () => {
  const m = await mount();
  try {
    const before = [...m.commands];
    await m.open();
    expect(m.focus()?.textContent).toBe('Polish');
    expect(m.button('nav [aria-current="page"]').getAttribute('aria-label')).toBe('Settings');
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
      expect(m.detail()).not.toMatch(/Use ONIVO|Install 529 MB|Allow Groq|Use Qwen|Revoke consent/);
    }
    await m.click('#polish-ministral + button');
    expect(m.focus()?.id).toBe('polish-title');
    await m.press('↑ Back');
    expect(m.focus()?.id).toBe('polish-ministral');
    expect(m.commands).toEqual(before);
    await m.click('.page-header button');
    expect(m.focus()?.id).toBe('settings-polish');
    expect(m.button('#settings-polish').textContent).toContain('Off');
    expect(m.h.target.querySelector('select')?.value).toBe('es');
    await m.open();
    await m.click('.dashboard-status');
    expect(m.focus()?.id).toBe('settings-permissions');
    await m.open();
    await m.inspect('qwen');
    expect(m.detail()).toContain('Groq key saved');
    await m.press('Open Providers');
    expect(m.focus()?.textContent).toBe('Providers');
    for (const label of ['History', 'Phrasebook', 'Settings']) {
      await m.click('nav [aria-label="' + label + '"]');
      expect(m.h.target.querySelector('main h1')?.textContent).toBe(label);
    }
    await m.click('.setup-entry');
    expect(m.h.target.querySelector('#settings-polish')).toBeNull();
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
  } finally { await m.h.cleanup(); }
});

test('installation, verification, selection, Stop and confirmed removal are independent', async () => {
  const caps = doubles();
  const late = Promise.withResolvers<void>();
  let progress!: (value: number) => void;
  caps.onivo.install = report => { progress = report; return late.promise; };
  const m = await mount(caps);
  try {
    await m.open();
    const before = [...m.commands];
    await m.inspect('onivo');
    expect(m.h.target.textContent).toContain('Simulation');
    await m.press('Install');
    progress(57);
    await m.settle();
    expect(m.detail()).toContain('57%');
    await m.press('Cancel');
    caps.onivo.install = async () => { throw new Error('private'); };
    await m.press('Install');
    expect(m.detail()).toContain('Installation failed');
    expect(m.detail()).not.toContain('private');
    await m.inspect('qwen');
    await m.press('Check');
    await m.press('Allow');
    await m.press('Use');
    expect(m.active()).toBe('polish-qwen');
    await m.inspect('onivo');
    const installing = Promise.withResolvers<void>();
    caps.onivo.install = () => installing.promise;
    await m.press('Install');
    await m.inspect('qwen');
    await m.press('Turn off');
    expect(m.active()).toBe('polish-off');
    installing.resolve();
    await m.settle();
    await m.inspect('onivo');
    expect(m.action('Verify')).toBeTruthy();
    caps.onivo.verify = async () => false;
    await m.press('Verify');
    expect(m.detail()).toContain('Verification failed');
    expect(m.action('Use')).toBeUndefined();
    caps.onivo.verify = async () => true;
    await m.press('Verify');
    expect(m.active()).toBe('polish-off');
    await m.press('Use');
    expect(m.active()).toBe('polish-onivo');
    await m.press('Stop');
    expect(m.active()).toBe('polish-onivo');
    expect(m.detail()).toContain('Verified');
    expect(m.action('Remove')).toBeUndefined();
    expect(m.commands).toEqual(before);
    await m.click('.page-header button');
    expect(m.button('#settings-polish').textContent).toContain('ONIVO');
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
    progress(92);
    late.resolve();
    await m.settle();
    expect(m.action('Install')).toBeTruthy();
    expect(m.detail()).not.toMatch(/92%|Verified/);
    expect(m.commands).toEqual(afterBack);
  } finally { await m.h.cleanup(); }
});

test('an unavailable local engine and a missing Groq marker block setup even in simulation', async () => {
  const caps = doubles();
  caps.onivo.engineAvailable = false;
  const m = await mount(caps, { transcriptionSource: 'local', providerKeySaved: {} });
  try {
    await m.open();
    await m.inspect('onivo');
    expect(m.action('Install')).toBeUndefined();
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
    await m.click('.page-header button');
    expect(m.button('#settings-polish').textContent).toContain('Qwen');
    m.credentials(Promise.resolve({ [groq]: false }));
    await m.settle();
    expect(m.button('#settings-polish').textContent).toContain('Off');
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
      caps.qwen.use = () => late.promise;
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
      late.resolve();
      await m.settle();
      expect(m.active()).toBe('polish-off');
      expect(m.action('Use')).toBeUndefined();
      expect(m.action('Check')).toBeTruthy();
    }
  } finally { await m.h.cleanup(); }
});

test('dictation locks every phase and stale results stay discarded across idle and remount', async () => {
  const caps = doubles();
  const late = Promise.withResolvers<void>();
  caps.onivo.install = () => late.promise;
  const m = await mount(caps);
  try {
    await m.open();
    await m.inspect('onivo');
    await m.press('Install');
    for (const phase of ['requesting_microphone', 'recording', 'stopping', 'transcribing', 'inserting']) {
      m.state(phase);
      await m.settle();
      expect(m.action('Install')?.disabled).toBe(true);
      await m.inspect('qwen');
      expect(m.action('Check')?.disabled).toBe(true);
      await m.inspect('onivo');
    }
    m.state('idle');
    await m.settle();
    expect(m.action('Install')?.disabled).toBe(false);
    await m.click('.page-header button');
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
