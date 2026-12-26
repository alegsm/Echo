import { expect, test } from 'bun:test';
import type { HTMLButtonElement, HTMLDetailsElement, HTMLElement } from 'happy-dom';
import { defaultSettings } from '../src/lib/core/settings';
import { clientHarness } from './helpers/mount-svelte';

type Row = { id: string; text: string; original?: string };

// Mounts the dashboard on its History screen over a simulated native History, newest row first.
async function historyScreen(rows: Row[]) {
  const h = await clientHarness(new URL('../src/lib/ui/dashboard/DashboardApp.svelte', import.meta.url));
  h.install('navigator', { platform: 'MacIntel', userAgent: 'test' });
  const calls: [string, any][] = [];
  const callbacks = new Map<number, (event: unknown) => void>();
  const listeners = new Map<string, number>();
  const native = { rows, revision: 1, failCopy: false };
  let callbackId = 0;
  (h.window as any).__TAURI_INTERNALS__ = {
    transformCallback(fn: (event: unknown) => void) { callbacks.set(++callbackId, fn); return callbackId; },
    unregisterCallback() {},
    async invoke(command: string, args: any) {
      calls.push([command, args]);
      switch (command) {
        case 'plugin:event|listen': listeners.set(args.event, args.handler); return ++callbackId;
        case 'get_persisted_settings': return { revision: 1, settings: defaultSettings };
        case 'get_desktop_runtime_snapshot': return { sequence: 1, snapshot: { mode: 'desktop', state: 'idle' } };
        case 'get_desktop_permissions': return { platform: 'macos' };
        case 'list_persisted_history': {
          const page = native.rows.slice(0, args.limit);
          const originals = Object.fromEntries(page.flatMap(({ id, original }) => original === undefined ? [] : [[id, original]]));
          return { revision: native.revision, records: page.map(record), totalCount: native.rows.length,
            ...(Object.keys(originals).length > 0 && { originals }) };
        }
        case 'delete_persisted_transcript':
          native.rows = native.rows.filter(({ id }) => id !== args.id);
          return { affectedCount: 1, historyRevision: ++native.revision };
        case 'copy_transcript':
          if (native.failCopy) throw { code: 'clipboard_failed' };
          return;
        case 'plugin:event|unlisten': return;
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
  const controls = (within: { querySelectorAll: HTMLElement['querySelectorAll'] } = h.target) =>
    [...within.querySelectorAll('summary')].filter(node => node.textContent === 'Before AI Correction')
      .map(node => node.parentElement as HTMLDetailsElement);
  /** The entry that shows `text`, the newest one included. */
  const entry = (text: string) => [...h.target.querySelectorAll<HTMLElement>('.history-latest, .history-row')]
    .find(node => node.querySelector('.transcript')?.textContent === text)!;
  const names = (within: { querySelectorAll: HTMLElement['querySelectorAll'] }) =>
    [...within.querySelectorAll('button')].map(node => node.getAttribute('aria-label'));
  return {
    ...h, native, calls, settle, controls, entry, names,
    copies: () => calls.filter(([command]) => command === 'copy_transcript').map(([, args]) => args),
    async emit(event: string, payload: unknown) { callbacks.get(listeners.get(event)!)!({ payload }); await settle(); },
    async click(node: HTMLElement) { node.click(); await settle(); }
  };
}

function record({ id, text }: Row, index: number) {
  return { revision: 1, record: { id, text, durationMs: 300, source: 'desktop',
    createdAt: new Date(Date.UTC(2026, 10, 6, 15, 7, 0) - index * 3_600_000).toISOString(), providerId: 'groq-whisper-turbo',
    timings: { recordingMs: 300, blobReadyMs: 0, stopToTranscriptMs: 10, uploadMs: 0 },
    audio: { byteSize: 20, mimeType: 'audio/wav' }, insertionMode: 'pasted' } };
}

const corrected = (id: string): Row => ({ id, text: `Final line ${id}.`, original: `um earlier line ${id}` });
const plain = (id: string): Row => ({ id, text: `Plain line ${id}` });

test('an entry offers the text before AI Correction behind a closed control, with a Copy button of its own', async () => {
  const h = await historyScreen([corrected('a'), plain('b'), corrected('c')]);
  try {
    expect(h.controls()).toHaveLength(2);
    expect(h.controls(h.entry('Plain line b'))).toEqual([]);
    for (const id of ['a', 'c']) {
      const entry = h.entry(`Final line ${id}.`);
      const [control] = h.controls(entry);
      expect(control.open).toBeFalse();
      expect(control.previousElementSibling!.textContent).toBe(`Final line ${id}.`);
      await h.click(control.querySelector('summary')!);
      expect(control.open).toBeTrue();
      expect(control.querySelector('.transcript')!.textContent).toBe(`um earlier line ${id}`);

      // The entry's own buttons keep their names and order. Its Copy button gives the date and time.
      const own = () => h.names(entry.querySelector<HTMLElement>(':scope > .history-row-actions, header .history-row-actions')!);
      const when = own()[0]!.replace('Copy transcript from ', '');
      expect(when).toContain('2026');
      expect(when).toMatch(/\d{1,2}[:.]07/);
      const before = [`Copy transcript from ${when}`, `Delete transcript from ${when}`];
      expect(own()).toEqual(before);
      const copy = control.querySelector('button')!;
      expect(h.names(control)).toEqual([`Copy text before AI Correction from ${when}`]);
      expect(copy.textContent.trim()).toBe('Copy');

      const from = h.calls.length;
      await h.click(copy);
      expect(h.names(control)).toEqual([`Copied text before AI Correction from ${when}`]);
      expect(copy.textContent.trim()).toBe('Copied');
      expect(own()).toEqual(before);
      // One clipboard write and nothing else: no delivery report, no read of History.
      expect(h.calls.slice(from).filter(([command]) => command !== 'record_diagnostic_event'))
        .toEqual([['copy_transcript', { request: { text: `um earlier line ${id}` } }]]);

      // The entry's own Copy gives the final text, and only the last button pressed says Copied.
      await h.click(entry.querySelector<HTMLButtonElement>(`button[aria-label="${before[0]}"]`)!);
      expect(h.copies().at(-1)).toEqual({ request: { text: `Final line ${id}.` } });
      expect(own()[0]).toBe(`Copied transcript from ${when}`);
      expect(copy.textContent.trim()).toBe('Copy');
      await h.click(copy);
      expect(own()).toEqual(before);
      expect([...h.timers.values()].map(({ delay }) => delay)).toContain(1800);
      h.elapse(1800);
      expect(h.names(control)).toEqual([`Copy text before AI Correction from ${when}`]);
      expect(copy.textContent.trim()).toBe('Copy');
    }
    h.native.failCopy = true;
    const [control] = h.controls();
    await h.click(control.querySelector('button')!);
    expect(control.querySelector('button')!.textContent.trim()).toBe('Copy');
    expect(h.target.querySelector('main')!.textContent).toContain("Couldn't copy");
  } finally { await h.cleanup(); }
}, 60_000);

test('the control arrives with its new entry, without any action by the user', async () => {
  const h = await historyScreen([plain('b')]);
  try {
    // Native sends these events, in this order, after it saved a dictation.
    h.native.rows = [corrected('a'), ...h.native.rows];
    h.native.revision = 2;
    const { record: saved } = record(corrected('a'), 0);
    await h.emit('echo-desktop-state', { sequence: 2, snapshot: { mode: 'desktop', state: 'done', lastTranscript: saved } });
    expect(h.entry('Final line a.')).toBeUndefined();
    await h.emit('echo-history-committed', { action: 'append', affectedCount: 1, historyRevision: 2, recordId: 'a' });
    const [control] = h.controls(h.entry('Final line a.'));
    expect(control.open).toBeFalse();
    expect(control.querySelector('.transcript')!.textContent).toBe('um earlier line a');
    expect(h.controls()).toHaveLength(1);
  } finally { await h.cleanup(); }
}, 60_000);

test('an open control follows its own entry through reloads and opens no other one', async () => {
  const h = await historyScreen([corrected('b'), corrected('c')]);
  const open = () => h.controls().map(control => [control.querySelector('.transcript')!.textContent, control.open]);
  const changed = (action: string) => {
    h.native.revision += 1;
    return h.emit('echo-history-committed', { action, historyRevision: h.native.revision });
  };
  try {
    await h.click(h.controls()[0].querySelector('summary')!);
    await changed('update');
    expect(open()).toEqual([['um earlier line b', true], ['um earlier line c', false]]);
    // The newest entry has a card of its own, so a new one moves the open entry into the list.
    h.native.rows = [corrected('a'), ...h.native.rows];
    await changed('append');
    expect(open()).toEqual([['um earlier line a', false], ['um earlier line b', true], ['um earlier line c', false]]);
    h.native.rows = h.native.rows.slice(1);
    await changed('delete');
    expect(open()).toEqual([['um earlier line b', true], ['um earlier line c', false]]);
    h.native.rows = h.native.rows.slice(1);
    await changed('delete');
    expect(open()).toEqual([['um earlier line c', false]]);
  } finally { await h.cleanup(); }
}, 60_000);
