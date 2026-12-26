import { expect, test } from 'bun:test';
import type { HTMLButtonElement } from 'happy-dom';
import { defaultSettings } from '../src/lib/core/settings';
import { clientHarness } from './helpers/mount-svelte';

// Mounts the dashboard on its History screen over a simulated native History of numbered records.
async function historyScreen(records: Record<string, unknown>[]) {
  const h = await clientHarness(new URL('../src/lib/ui/dashboard/DashboardApp.svelte', import.meta.url));
  h.install('navigator', { platform: 'MacIntel', userAgent: 'test' });
  let callbackId = 0;
  const calls: [string, any][] = [];
  const page = () => records.map(record => ({ record, revision: 1 }));
  (h.window as any).__TAURI_INTERNALS__ = {
    transformCallback() { return ++callbackId; },
    unregisterCallback() {},
    async invoke(command: string, args: any) {
      calls.push([command, args]);
      switch (command) {
        case 'plugin:event|listen': return ++callbackId;
        case 'get_persisted_settings': return { revision: 1, settings: defaultSettings };
        case 'get_desktop_runtime_snapshot': return { sequence: 1, snapshot: { mode: 'desktop', state: 'idle' } };
        case 'get_desktop_permissions': return { platform: 'macos' };
        case 'list_persisted_history': return { revision: 1, records: page().slice(0, args.limit), totalCount: records.length };
        case 'delete_persisted_transcript': {
          const index = records.findIndex(({ id }) => id === args.id);
          records.splice(index, 1);
          return { affectedCount: 1, historyRevision: 2 };
        }
        case 'copy_transcript': case 'plugin:event|unlisten': return;
        default: throw new Error('Unavailable');
      }
    }
  };
  (h.window as any).__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
  h.window.HTMLCanvasElement.prototype.getContext = (() => null) as any;
  h.window.Element.prototype.getAnimations = () => [];
  const settle = async () => { for (let i = 0; i < 60; i++) { await Promise.resolve(); h.flush(); } };
  h.mount();
  await settle();
  const sources = () => [...h.target.querySelectorAll('.history-source')].map(node => node.textContent);
  return { ...h, calls, settle, sources };
}

const record = (id: number, extra: object) => ({ id: `t${id}`, text: `Invented line ${id}`, durationMs: 300, source: 'desktop',
  createdAt: new Date(Date.UTC(2026, 10, 6, 15, 0, 0) - id * 60_000).toISOString(), providerId: 'groq-whisper-turbo',
  timings: { recordingMs: 300, blobReadyMs: 0, stopToTranscriptMs: 10, uploadMs: 0 },
  audio: { byteSize: 20, mimeType: 'audio/wav' }, insertionMode: 'pasted', ...extra });

test('History names the local model of a fallback in every row, and Copy and Delete act on the transcript alone', async () => {
  const fallbackFrom = 'groq-whisper-turbo';
  const records = [
    record(0, { providerId: 'local', providerModel: 'parakeet-v3-q8-0', fallbackFrom }),
    record(1, { providerId: 'local', providerModel: 'apple-speech', language: 'en-GB', fallbackFrom }),
    record(2, { providerId: 'local', providerModel: 'parakeet-v3-q8-0' }),
    record(3, {}),
    record(4, { providerId: 'elevenlabs-scribe-v2' }),
    ...Array.from({ length: 95 }, (_, i) => record(i + 5, {})),
    record(100, { providerId: 'local', providerModel: 'parakeet-v3-q4-k-m', fallbackFrom })
  ];
  const h = await historyScreen(records);
  try {
    const latest = h.target.querySelector('#latest-heading')!.textContent!;
    expect(latest).toEndWith(' · Fallback · Parakeet v3 Q8_0');
    const [apple, plain, provider, retired] = h.sources();
    expect(apple).toBe('Fallback · Apple Speech · en-GB');
    expect(plain).toBe('Local · Parakeet v3 Q8_0');
    expect(provider).toStartWith('Hosted · ');
    expect(retired).toStartWith('Hosted · ');
    expect(h.sources()).toHaveLength(99);
    h.target.querySelector<HTMLButtonElement>('.history-load-more')!.click();
    await h.settle();
    expect(h.sources()).toHaveLength(100);
    expect(h.sources().at(-1)).toBe('Fallback · Parakeet v3 Q4_K_M');

    for (const row of ['.history-latest', '.history-row']) {
      h.target.querySelector<HTMLButtonElement>(`${row} button[aria-label^="Copy"]`)!.click();
      await h.settle();
    }
    expect(h.calls.filter(([command]) => command === 'copy_transcript').map(([, args]) => args)).toEqual([
      { request: { text: 'Invented line 0' } }, { request: { text: 'Invented line 1' } }
    ]);

    h.target.querySelector<HTMLButtonElement>('[data-history-delete="t1"]')!.click();
    await h.settle();
    [...h.window.document.querySelectorAll<HTMLButtonElement>('.footer-buttons button')]
      .find(button => button.textContent === 'Delete')!.click();
    await h.settle();
    expect(h.calls.find(([command]) => command === 'delete_persisted_transcript')?.[1])
      .toEqual({ id: 't1', expectedRecordRevision: 1 });
  } finally { await h.cleanup(); }
}, 60_000);

test.each([
  ['ElevenLabs', 'Scribe v3 Live', { providerId: 'elevenlabs-scribe-v3', providerModel: 'scribe_v3_live' }, 'scribe_v3'],
  ['Deepgram', 'Nova-3 Live', { providerId: 'deepgram-nova-3', providerModel: 'nova-3-live' }, 'nova-3']
] as const)('History names %s %s for a live dictation and only the provider for a recorded one', async (company, name, live, recorded) => {
  const h = await historyScreen([record(0, live), record(1, live), record(2, { ...live, providerModel: recorded })]);
  try {
    expect(h.sources()).toEqual([`Hosted · ${company} ${name}`, `Hosted · ${company}`]);
    expect(h.target.querySelector('#latest-heading')!.textContent).toEndWith(` · Hosted · ${company} ${name}`);
  } finally { await h.cleanup(); }
});
