import { expect, test } from 'bun:test';
import type { EchoRuntime, EchoRuntimeEvent, NamedResult } from '../src/lib/core/types';
import type { TranscriptRecord } from '../src/lib/core/transcript';
import { defaultSettings } from '../src/lib/core/settings';
import { clientHarness } from './helpers/mount-svelte';

const key = 'echo-overlay-owner';
const owner: NamedResult = { sequence: 7, id: 'result-0', fallback: true };

// The mounted overlay with its session storage. Only the native process and the window are simulated.
async function overlay({ stored, broken, ownRuntime = false }: { stored?: string; broken?: 'read' | 'write'; ownRuntime?: boolean } = {}) {
  const h = await clientHarness(new URL('../src/lib/ui/overlay/OverlayApp.svelte', import.meta.url));
  const storage = h.window.sessionStorage;
  if (stored !== undefined) storage.setItem(key, stored);
  const fail = () => { throw new Error('storage is unavailable'); };
  if (broken) Object.defineProperty(h.window, 'sessionStorage', { configurable: true, value: { getItem: broken === 'read' ? fail : () => null, setItem: fail, removeItem: fail } });
  const snapshot = { mode: 'desktop', state: 'done', activeProviderId: defaultSettings.providerId, activeShortcut: 'Fn' } as const;
  // Without a runtime of the test the overlay creates its own, down to these native calls.
  (h.window as any).__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: 'overlay' }, currentWebview: { label: 'overlay' } },
    transformCallback: () => 1, unregisterCallback() {},
    invoke: async (command: string) => command === 'get_desktop_runtime_snapshot' ? { sequence: 9, snapshot }
      : command === 'get_persisted_settings' ? { revision: 1, settings: defaultSettings } : undefined
  };
  (h.window as any).__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
  const created: { carriedOwner?: NamedResult }[] = [];
  let send: (event: EchoRuntimeEvent) => void = () => {}, reloads = 0;
  h.window.location.reload = () => { reloads++; };
  h.mount(ownRuntime ? {} : { createRuntime(options: { carriedOwner?: NamedResult }) {
    created.push(options);
    return { getSnapshot: async () => snapshot, subscribe(listener: typeof send) { send = listener; return () => {}; }, async dispose() {} } as unknown as EchoRuntime;
  } });
  const settle = async () => { for (let i = 0; i < 60; i++) { await Promise.resolve(); h.flush(); } };
  await settle();
  return { ...h, storage, created, reloads: () => reloads, state: () => h.target.querySelector('main')!.getAttribute('data-state'),
    async send(event: EchoRuntimeEvent) { send(event); await settle(); } };
}

test('the overlay reads the carried owner once and takes only its exact shape', async () => {
  const cases: [string | undefined, NamedResult | undefined][] = [
    [JSON.stringify(owner), owner],
    [JSON.stringify({ ...owner, fallback: false }), { ...owner, fallback: false }],
    ...[undefined, '', '1', 'null', '{', '[7,"result-0",true]', '{"sequence":1e999,"id":"result-0","fallback":true}',
      JSON.stringify({ ...owner, sequence: '7' }), JSON.stringify({ ...owner, id: '' }), JSON.stringify({ ...owner, id: 7 }),
      JSON.stringify({ ...owner, fallback: 1 }), JSON.stringify({ ...owner, fallback: undefined }), JSON.stringify({ ...owner, text: 'Invented words' })
    ].map((stored): [string | undefined, undefined] => [stored, undefined])
  ];
  for (const [stored, expected] of cases) {
    const h = await overlay({ stored });
    try {
      expect([stored, h.created.map(({ carriedOwner }) => carriedOwner), h.storage.getItem(key)]).toEqual([stored, [expected], null]);
    } finally { await h.cleanup(); }
  }
  const h = await overlay({ broken: 'read' });
  try { expect(h.created.map(({ carriedOwner }) => carriedOwner)).toEqual([undefined]); } finally { await h.cleanup(); }
}, 60_000);

test('a reload stores the owner of the held state without any text, and storage never stops it', async () => {
  const lastTranscript = { id: 'result-0', text: 'Invented words' } as TranscriptRecord;
  const snapshot = { mode: 'desktop', state: 'idle', activeProviderId: defaultSettings.providerId, activeShortcut: 'Fn' } as const;
  const newer: NamedResult = { sequence: 8, id: 'result-1', fallback: false };
  for (const [name, events, stored] of [
    ['a state', [{ type: 'state_changed', snapshot: { ...snapshot, lastTranscript }, owner }], owner],
    ['a later name of its owner', [{ type: 'state_changed', snapshot }, { type: 'result_named', result: newer, owner }], owner],
    ['a state that nothing owns', [{ type: 'state_changed', snapshot }], undefined]
  ] as [string, EchoRuntimeEvent[], NamedResult | undefined][]) {
    const h = await overlay();
    try {
      for (const event of events) await h.send(event);
      await h.send({ type: 'recycle_requested' });
      const value = h.storage.getItem(key);
      expect([name, h.reloads(), value && JSON.parse(value)]).toEqual([name, 1, stored ?? null]);
      expect(Object.values({ ...h.storage }).join()).not.toContain('Invented');
    } finally { await h.cleanup(); }
  }
  const h = await overlay({ broken: 'write' });
  try {
    await h.send({ type: 'state_changed', snapshot, owner });
    await h.send({ type: 'recycle_requested' });
    expect(h.reloads()).toBe(1);
  } finally { await h.cleanup(); }
}, 60_000);

test('the runtime that the overlay creates itself starts with the carried owner', async () => {
  for (const [stored, state] of [[owner, 'idle'], [{ ...owner, fallback: false }, 'done'], [undefined, 'done']] as const) {
    const h = await overlay({ ownRuntime: true, stored: stored && JSON.stringify(stored) });
    try { expect([stored, h.state()]).toEqual([stored, state]); } finally { await h.cleanup(); }
  }
}, 60_000);
