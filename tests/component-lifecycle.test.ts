import { expect, test } from 'bun:test';
import { clientHarness } from './helpers/mount-svelte';
import { nativeKeys } from './helpers/native-keys';
import { sourcePath } from './helpers/render-svelte';
import { ORB_BINS, addHighlights, buildProfile, evalCyclePhase, fillLightTexture, pair } from '../src/lib/ui/overlay/border-light';

// Keep: a parent colour update between frames must not reach OrbLight early.
test('OrbLight renders tick-sampled colours and integrated clock progress without repainting between frames', async () => {
  const halo = await clientHarness(`<script>
    import OrbLight from '${sourcePath('src/lib/ui/overlay/OrbLight.svelte')}';
    let colors = $state(Array(6).fill('#112233'));
    export function recolor() { colors = Array(6).fill('#aabbcc'); }
  </script><OrbLight {colors} class="echo-threaded-ring" pose="halo" animationSpeed={1} transitionMs={0} />`);
  const canvases: any[] = [];
  let lastTexture: Uint8ClampedArray | undefined;
  const getLastTexture = () => lastTexture;
  let putCalls = 0;
  const contexts = new Map<unknown, Record<string, unknown>>();
  const canvasProto = halo.window.HTMLCanvasElement.prototype as unknown as { getContext: (kind: string) => unknown };
  const originalGetContext = canvasProto.getContext;
  canvasProto.getContext = function (this: unknown, kind: string) {
    if (kind !== '2d') return null;
    let ctx = contexts.get(this);
    if (!ctx) {
      canvases.push(this);
      ctx = {
        canvas: this, globalAlpha: 1, globalCompositeOperation: 'source-over', fillStyle: '#000',
        setTransform() {}, clearRect() {}, fillRect() {}, drawImage() {},
        createImageData(w: number, h: number) { return { width: w, height: h, data: new Uint8ClampedArray(w * h * 4) }; },
        putImageData(image: { data: Uint8ClampedArray }) { putCalls++; lastTexture = image.data.slice(); }
      };
      contexts.set(this, ctx);
    }
    return ctx;
  };
  const expectedTexture = (hex: string, clockSeconds: number) => {
    const light = new Float32Array(ORB_BINS * 3);
    const phase = { white: 0, color: 0, gap: 0, stretch: 1 };
    evalCyclePhase(clockSeconds, phase);
    addHighlights(light, ORB_BINS, phase, pair(hex, [[0, 0, 0], [0, 0, 0]]), 'orb');
    const profile = buildProfile(1);
    const out = new Uint8ClampedArray(ORB_BINS * profile.length * 4);
    fillLightTexture(light, profile, ORB_BINS, profile.length, out);
    return out;
  };
  try {
    Object.defineProperty(halo.window, 'devicePixelRatio', { configurable: true, value: 1 });
    const component = halo.mount() as { recolor(): void };
    expect(halo.target.querySelector('canvas.echo-threaded-ring')).not.toBeNull();
    expect(halo.target.querySelectorAll('circle')).toHaveLength(0);
    halo.frame(0);
    const putsAtZero = putCalls;
    expect(getLastTexture()).toEqual(expectedTexture('#112233', 0));
    component.recolor(); halo.flush();
    expect(putCalls).toBe(putsAtZero);
    expect(getLastTexture()).toEqual(expectedTexture('#112233', 0));
    halo.frame(1000);
    expect(putCalls).toBe(putsAtZero + 1);
    expect(getLastTexture()).toEqual(expectedTexture('#aabbcc', 1 / 3));
    await halo.unmount(); expect(halo.frames.size).toBe(0);
    expect(canvases.every((c) => c.width === 0 && c.height === 0)).toBe(true);
  } finally { canvasProto.getContext = originalGetContext; await halo.cleanup(); }
});

// Keep: neither initial hydration nor an unsupported refresh reveals the Fn row.
test.each([false, true])('Fn row stays hidden during the first read (supported: %s)', async supported => {
  const fn = await clientHarness(new URL('../src/lib/ui/dashboard/panels/FnKeyPreferenceControl.svelte', import.meta.url));
  try {
    let resolveRead!: (value: unknown) => void;
    let reads = 0;
    fn.install('isTauri', true);
    (fn.window as any).__TAURI_INTERNALS__ = { invoke: () => {
      reads++;
      return new Promise(resolve => { resolveRead = resolve; });
    } };
    const component = fn.mount() as { refresh(): Promise<void> };
    expect(reads).toBe(1);
    expect(fn.target.querySelectorAll('.fn-control').length).toBe(0);
    resolveRead({ supported, current: null, canRestore: false });
    for (let i = 0; i < 10; i++) await Promise.resolve(); fn.flush();
    expect(Boolean(fn.target.querySelector('.fn-control'))).toBe(supported);
    if (!supported) {
      const pending = component.refresh(); fn.flush();
      expect(reads).toBe(2);
      expect(fn.target.querySelectorAll('.fn-control').length).toBe(0);
      resolveRead({ supported: false, current: null, canRestore: false });
      await pending; fn.flush();
      expect(fn.target.querySelectorAll('.fn-control').length).toBe(0);
    }
  } finally { await fn.cleanup(); }
});

test('Fn failure-row Re-check keeps the focused button connected while reading', async () => {
  const fn = await clientHarness(new URL('../src/lib/ui/dashboard/panels/FnKeyPreferenceControl.svelte', import.meta.url));
  try {
    let resolveRead!: (value: unknown) => void;
    let reads = 0;
    fn.install('isTauri', true);
    (fn.window as any).__TAURI_INTERNALS__ = { invoke: () => Promise.reject(new Error('unavailable')) };
    fn.mount({ initialState: { message: 'Fn key setting could not be checked. Try again.' } });
    for (let i = 0; i < 10; i++) await Promise.resolve(); fn.flush();
    (fn.window as any).__TAURI_INTERNALS__.invoke = () => { reads++; return new Promise(resolve => { resolveRead = resolve; }); };
    const button = fn.target.querySelector('button')!;
    button.focus(); button.click(); fn.flush();
    expect(reads).toBe(1);
    expect(button.isConnected).toBe(true);
    expect(fn.window.document.activeElement).toBe(button);
    expect(button.getAttribute('aria-disabled')).toBe('true');
    resolveRead({ supported: false, current: null, canRestore: false });
    for (let i = 0; i < 10; i++) await Promise.resolve(); fn.flush();
    expect(fn.target.querySelectorAll('.fn-control').length).toBe(0);
  } finally { await fn.cleanup(); }
});

// Keep: every failed retry creates a new alert for assistive technology.
test('Fn failed re-check re-announces its alert on every attempt', async () => {
  const fn = await clientHarness(new URL('../src/lib/ui/dashboard/panels/FnKeyPreferenceControl.svelte', import.meta.url));
  try {
    fn.install('isTauri', true);
    (fn.window as any).__TAURI_INTERNALS__ = { invoke: () => Promise.reject(new Error('unavailable')) };
    const component = fn.mount() as { refresh(): Promise<void> };
    for (let i = 0; i < 10; i++) await Promise.resolve(); fn.flush();
    for (let attempt = 0; attempt < 3; attempt++) {
      const previous = fn.target.querySelector('[role="alert"]')!;
      expect(previous).not.toBeNull();
      await component.refresh(); fn.flush();
      const next = fn.target.querySelector('[role="alert"]')!;
      expect(next.textContent).toContain('could not be checked');
      expect(next === previous).toBe(false);
    }
  } finally { await fn.cleanup(); }
});

// Keep: repeated Settings launch failures replace the alert even when its text is unchanged.
test('Fn Settings failures re-announce their alert on every attempt', async () => {
  const fn = await clientHarness(new URL('../src/lib/ui/dashboard/panels/FnKeyPreferenceControl.svelte', import.meta.url));
  try {
    fn.install('isTauri', true);
    (fn.window as any).__TAURI_INTERNALS__ = { invoke: async (command: string) => {
      if (command === 'get_fn_key_preference') return { supported: true, current: 2, canRestore: false };
      throw new Error('unavailable');
    } };
    fn.mount();
    for (let i = 0; i < 10; i++) await Promise.resolve(); fn.flush();
    const settings = [...fn.target.querySelectorAll('button')].find(button => button.textContent === 'Settings')!;
    for (let attempt = 0; attempt < 3; attempt++) {
      const previous = fn.target.querySelector('[role="alert"]');
      settings.click();
      for (let i = 0; i < 10; i++) await Promise.resolve(); fn.flush();
      const next = fn.target.querySelector('[role="alert"]')!;
      expect(next.textContent).toBe('Could not open System Settings. Try again.');
      expect(next === previous).toBe(false);
    }
  } finally { await fn.cleanup(); }
});

// Keep: snapshot errors cross the native boundary and render a label matching their kind.
test('dashboard snapshot alerts distinguish provider errors from local failures', async () => {
  const dashboard = await clientHarness(new URL('../src/lib/ui/dashboard/DashboardApp.svelte', import.meta.url));
  try {
    const { defaultSettings } = await import('../src/lib/core/settings');
    const callbacks = new Map<number, (event: unknown) => void>();
    let stateListener!: (event: unknown) => void;
    let callbackId = 0;
    const snapshot = { mode: 'desktop', state: 'error', activeProviderId: defaultSettings.providerId, activeShortcut: 'Fn' };
    (dashboard.window as any).__TAURI_INTERNALS__ = {
      metadata: { currentWindow: { label: 'dashboard' } },
      transformCallback(callback: (event: unknown) => void) { callbacks.set(++callbackId, callback); return callbackId; },
      unregisterCallback(id: number) { callbacks.delete(id); },
      invoke: async (command: string, args: any) => {
        if (command === 'plugin:event|listen') {
          if (args.event === 'echo-desktop-state') stateListener = callbacks.get(args.handler)!;
          return args.handler;
        }
        if (command === 'plugin:event|unlisten') return;
        if (command === 'plugin:window|is_maximized') return false;
        if (command === 'get_desktop_runtime_snapshot') return { sequence: 1, snapshot };
        if (command === 'get_persisted_settings') return { revision: 1, settings: defaultSettings };
        if (command === 'get_desktop_permissions') return undefined;
        if (command === 'provider_api_key_presence') return {};
        if (command === 'list_persisted_history') return { records: [], totalCount: 0, revision: 1, cleanupStatus: 'complete' };
        throw new Error(`Unexpected command: ${command}`);
      }
    };
    (dashboard.window as any).__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
    dashboard.mount();
    for (let i = 0; i < 50; i++) await Promise.resolve(); dashboard.flush();
    let sequence = 1;
    for (const [lastError, label] of [
      ['shortcut_conflict', 'Action failed'], ['microphone_unavailable', 'Action failed'],
      ['microphone_permission_denied', 'Action failed'], ['capture_failed', 'Action failed'],
      ['empty_audio', 'Action failed'], ['clipboard_failed', 'Action failed'],
      ['insertion_failed', 'Action failed'], ['not_implemented', 'Action failed'],
      ['provider_timeout', 'Network Failure'], ['provider_failed', 'Network Failure'],
      ['local_failed', 'Action failed'], ['missing_provider_key', 'Provider setup'], ['history_write_failed', 'Action failed']
    ]) {
      stateListener({ payload: { sequence: ++sequence, snapshot: { ...snapshot, lastError } } }); dashboard.flush();
      const alert = dashboard.target.querySelector('[role="alert"]')!;
      expect(alert.textContent).toContain(label);
      if (lastError === 'local_failed') expect(alert.textContent).toContain('Transcription > Local models');
      if (label === 'Action failed') expect(alert.textContent).not.toContain('Network Failure');
    }
    stateListener({ payload: { sequence: ++sequence, snapshot } }); dashboard.flush();
    expect(dashboard.target.querySelector('[role="alert"]')).toBeNull();
  } finally { await dashboard.cleanup(); }
});

// Keep: controller.dispose owns the preview fade timer; unmount also disposes the border-light painters and their canvases.
test('OverlayApp unmount disposes its controller, fade timer, border-light painters and runtime listeners', async () => {
  const overlay = await clientHarness(new URL('../src/lib/ui/overlay/OverlayApp.svelte', import.meta.url));
  const canvases: any[] = [];
  let composites = 0, uploads = 0;
  const contexts = new Map<unknown, Record<string, unknown>>();
  const canvasProto = overlay.window.HTMLCanvasElement.prototype as unknown as { getContext: (kind: string) => unknown };
  const originalGetContext = canvasProto.getContext;
  canvasProto.getContext = function (
    this: unknown,
    kind: string
  ) {
    if (kind !== '2d') return null;
    let ctx = contexts.get(this);
    if (!ctx) {
      canvases.push(this);
      ctx = {
        canvas: this, lineWidth: 1, lineCap: 'butt', lineJoin: 'miter', lineDashOffset: 0, globalAlpha: 1,
        globalCompositeOperation: 'source-over', strokeStyle: '#000', fillStyle: '#000',
        setTransform() {}, clearRect() {}, beginPath() {}, moveTo() {}, lineTo() {}, arc() {}, closePath() {}, setLineDash() {}, stroke() {},
        createImageData(w: number, h: number) { return { width: w, height: h, data: new Uint8ClampedArray(w * h * 4) }; },
        putImageData() { uploads++; }, fillRect() {},
        drawImage() { composites++; }
      };
      contexts.set(this, ctx);
    }
    return ctx;
  };
  try {
    const snapshot = { mode: 'desktop', state: 'recording', activeProviderId: 'groq-whisper-turbo', activeShortcut: 'Fn' };
    const listeners = new Set<(event: any) => void>();
    let disposed = false;
    (overlay.window as any).__TAURI_INTERNALS__ = {
      metadata: { currentWindow: { label: 'overlay' }, currentWebview: { label: 'overlay' } },
      invoke: async () => undefined
    };
    overlay.mount({ createRuntime: () => ({
      subscribe(listener: (event: any) => void) { listeners.add(listener); return () => listeners.delete(listener); },
      getSnapshot: async () => snapshot,
      dispose() { disposed = true; }
    }) });
    const settle = async () => { for (let i = 0; i < 20; i++) { await Promise.resolve(); overlay.flush(); } };
    await settle();
    const emit = (event: unknown) => { listeners.forEach(listener => listener(event)); overlay.flush(); };
    emit({ type: 'partial_transcript_changed', projection: { dictationId: 'capture', phase: 'active', eligible: true, text: 'hello', ordinal: -1 } });
    await settle();
    emit({ type: 'recording_level', intentId: 'capture', sessionId: 's', measuredAtMs: Date.now(), level: 1 });
    overlay.frame(0);
    overlay.frame(64);
    // Both rims, both textures and one shared voice glow.
    expect(canvases).toHaveLength(5);
    expect(canvases).toContain(overlay.target.querySelector('.voice-glow'));
    expect(canvases.every((c) => c.width > 0 && c.height > 0)).toBe(true);
    const staleFrames = [...overlay.frames.values()];
    emit({ type: 'transcript_completed', dictationId: 'capture', transcript: { id: 'result', text: 'hello' } });
    expect([...overlay.timers.values()].some(timer => timer.delay === 200)).toBe(true);
    expect(listeners.size).toBe(1);
    await overlay.unmount();
    expect(disposed).toBe(true); expect(listeners.size).toBe(0);
    expect(overlay.timers.size).toBe(0);
    expect(canvases.every((c) => c.width === 0 && c.height === 0)).toBe(true);
    const after = [composites, uploads];
    staleFrames.forEach((fn) => fn(900));
    // Svelte owns one shared tween frame, which drains after the final subscriber leaves.
    overlay.frame(1000); expect(overlay.frames.size).toBe(0);
    expect([composites, uploads]).toEqual(after);
    expect(overlay.listeners.size).toBe(0);
  } finally { canvasProto.getContext = originalGetContext; await overlay.cleanup(); }
});

// Keep: native platform wins over a conflicting webview hint, including late hydration.
test('TitleBar follows native permissions when they arrive', async () => {
  const title = await clientHarness(`<script lang="ts">
    import TitleBar from '${sourcePath('src/lib/ui/dashboard/TitleBar.svelte')}';
    import { provideDashboardContext } from '${sourcePath('src/lib/ui/dashboard/context.ts')}';
    let permissions = $state(undefined);
    provideDashboardContext({ permissions: () => permissions });
    export function hydrate() { permissions = { platform: 'windows' }; }
  </script><TitleBar />`);
  try {
    Object.defineProperty(title.window.navigator, 'userAgent', { configurable: true, value: 'Macintosh' });
    (title.window as any).__TAURI_INTERNALS__ = {
      metadata: { currentWindow: { label: 'dashboard' } },
      invoke: async () => false, transformCallback: () => 1, unregisterCallback() {}
    };
    (title.window as any).__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
    const component = title.mount() as { hydrate(): void };
    expect(title.target.querySelector('.mac-drag-strip')).not.toBeNull();
    component.hydrate(); title.flush();
    for (let i = 0; i < 10; i++) await Promise.resolve(); title.flush();
    expect(title.target.querySelector('[aria-label="Minimize"]')).not.toBeNull();
    expect(title.target.querySelector('.mac-drag-strip')).toBeNull();
  } finally { await title.cleanup(); }
});

// Keep: the intact dashboard and desktop runtime reach the OS store only through an explicit Find saved key.
for (const outcome of ['found', 'not_found'] as const) for (const tab of ['providers', 'setup'] as const) {
  test(`Find saved key ${outcome} from ${tab} searches only on request and settles focus`, async () => {
    const dashboard = await clientHarness(new URL('../src/lib/ui/dashboard/DashboardApp.svelte', import.meta.url));
    try {
      const { defaultSettings } = await import('../src/lib/core/settings');
      const id = defaultSettings.providerId;
      const commands: [string, any][] = [];
      let revision = 1, release!: () => void;
      let settings: any = { ...defaultSettings, providerKeyStatuses: { [id]: 'invalid' }, providerKeySaved: { [id]: false } };
      const item = (status: string) => ({ status, granted: status === 'authorized', message: '' });
      (dashboard.window as any).__TAURI_INTERNALS__ = {
        metadata: { currentWindow: { label: 'dashboard' } },
        transformCallback() { return 1; }, unregisterCallback() {},
        invoke: async (command: string, args: any) => {
          if (command.startsWith('plugin:')) return command === 'plugin:event|listen' ? args.handler : false;
          commands.push([command, args]);
          if (command === 'get_desktop_runtime_snapshot') return { sequence: 1, snapshot: { mode: 'desktop', state: 'idle', activeProviderId: id, activeShortcut: 'Control+Windows' } };
          if (command === 'get_persisted_settings') return { revision, settings };
          if (command === 'get_desktop_permissions') return { platform: 'windows', microphone: item('authorized'), accessibility: item('not_required'), input_monitoring: item('not_required') };
          if (command === 'provider_api_key_presence') return { [id]: settings.providerKeySaved[id] === true };
          if (command === 'get_provider_credentials') return nativeKeys({ settings: () => settings, commit() {}, emit() {} }).snapshot();
          if (command === 'list_persisted_history') return { records: [], totalCount: 0, revision: 1, cleanupStatus: 'complete' };
          if (command === 'find_provider_api_key') {
            await new Promise<void>((resolve) => { release = resolve; });
            if (outcome === 'found') { settings = { ...settings, providerKeySaved: { [id]: true }, providerKeyStatuses: { [id]: 'unchecked' } }; revision++; }
            return { outcome };
          }
          return undefined;
        }
      };
      (dashboard.window as any).__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
      const settle = async () => { for (let i = 0; i < 50; i++) await Promise.resolve(); dashboard.flush(); };
      const button = (text: string) => [...dashboard.target.querySelectorAll('button')].find((b) => b.textContent?.trim() === text);
      dashboard.mount({ initialState: { tab, setup: { step: 2 } } });
      await settle();
      if (tab === 'providers') {
        dashboard.target.querySelector<import('happy-dom').HTMLButtonElement>('[data-section="hosted"]')!.click();
        await settle();
        button('Add key')!.click();
        await settle();
      }
      // The save question names the store before anything is written.
      const field = dashboard.target.querySelector<import('happy-dom').HTMLInputElement>('#provider-key')!;
      const type = async (value: string) => {
        field.value = value;
        field.dispatchEvent(new dashboard.window.Event('input', { bubbles: true }));
        await settle();
      };
      await type('synthetic-input');
      button('Save key')!.click();
      await settle();
      expect(dashboard.target.querySelector('dialog[open]')!.textContent).toContain('Windows Credential Manager on this device');
      dashboard.target.querySelector<import('happy-dom').HTMLButtonElement>('dialog[open] button')!.click();
      await settle();
      expect(dashboard.target.querySelector('dialog[open]')).toBeNull();
      expect(field.value).toBe('synthetic-input');
      await type('');
      const names = () => commands.map(([name]) => name);
      expect(names()).not.toContain('find_provider_api_key');
      const find = button('Find saved key')!;
      expect(find.getAttribute('aria-busy')).toBe('false');
      find.focus(); find.click(); dashboard.flush();
      await settle();
      expect(commands.filter(([name]) => name === 'find_provider_api_key')).toEqual([['find_provider_api_key', { providerId: id }]]);
      expect(find.getAttribute('aria-busy')).toBe('true');
      expect(find.disabled).toBe(true);
      expect(find.querySelector('.check-light')).not.toBeNull();
      expect(button('Check key')!.disabled).toBe(true);
      expect(dashboard.target.querySelector('.check-result')!.textContent).toBe('Looking in Credential Manager');
      expect(dashboard.target.querySelector('.result-dot.loading')).not.toBeNull();
      const searched = commands.length;
      release(); await settle();
      const after = names().slice(searched);
      const status = dashboard.target.querySelector('.check-result')!;
      if (outcome === 'found') {
        // The runtime reloads the committed marker and status; presence refreshes after it.
        expect(after[0]).toBe('get_persisted_settings');
        expect(after.lastIndexOf('provider_api_key_presence')).toBeGreaterThan(0);
        expect(after).not.toContain('update_persisted_settings');
        expect(button('Find saved key')).toBeUndefined();
        expect(button('Remove key')).toBeDefined();
        expect(dashboard.window.document.activeElement).toBe(button('Check key')!);
        expect(status.textContent).toBe('Found your saved Groq key. Select Check key to test it.');
        expect(status.querySelector('.result-dot.success')).not.toBeNull();
        expect(dashboard.target.querySelector('[aria-label="Credential needs attention"]')).toBeNull();
      } else {
        expect(after).toEqual([]);
        expect(find.isConnected).toBe(true);
        expect(find.disabled).toBe(false);
        expect(find.getAttribute('aria-busy')).toBe('false');
        expect(find.querySelector('.check-light')).toBeNull();
        expect(dashboard.window.document.activeElement).toBe(find);
        expect(status.textContent).toBe('No saved Groq key in Credential Manager. Paste your key and select Save key.');
        expect(status.querySelector('.result-dot')).toBeNull();
      }
      expect(names().filter(name => /_provider_credential$/.test(name))).toEqual([]);
      expect(names()).not.toContain('probe_provider');
    } finally { await dashboard.cleanup(); }
  });
}
