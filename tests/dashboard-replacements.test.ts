import { expect, test } from 'bun:test';
import { clientHarness } from './helpers/mount-svelte';
import type { ReplacementRule, ReplacementSnapshot } from '../src/lib/runtime/desktop/replacements-client';
import { createReplacementsController, initialReplacementsState } from '../src/lib/ui/dashboard/panels/replacements-controller';

const rule = (heardAs: string, write: string, enabled = true) => ({ heardAs, write, enabled });

async function mountEditor(rules: ReplacementRule[] = []) {
  const h = await clientHarness(new URL('./helpers/DashboardFixture.svelte', import.meta.url));
  let snapshot = { revision: 5, rules };
  let saveError: unknown;
  let failRead = false;
  const requests: { expectedRevision: number; rules: ReplacementRule[] }[] = [];
  let reads = 0;
  (h.window as any).__TAURI_INTERNALS__ = {
    async invoke(command: string, args: { request: typeof requests[number] }) {
      if (command === 'get_replacement_rules') {
        reads++;
        if (failRead) throw new Error('private read detail');
        return snapshot;
      }
      if (command !== 'save_replacement_rules') throw new Error('unexpected command');
      const request = args.request;
      requests.push(request);
      if (saveError) throw saveError;
      if (request.expectedRevision !== snapshot.revision) throw 'revision_conflict';
      snapshot = { revision: snapshot.revision + 1, rules: request.rules };
      return snapshot;
    }
  };
  h.mount({ component: 'phrasebook', initialState: { settings: { phrasebookTerms: ['Sample'] } } });
  const button = (name: string) => [...h.target.querySelectorAll('button')].find(
    el => (el.getAttribute('aria-label') ?? el.textContent?.trim()) === name
  )!;
  const field = (name: string) => h.target.querySelector(`textarea[name="${name}"]`)! as unknown as HTMLTextAreaElement;
  function type(name: string, text: string) {
    const node = field(name);
    node.value = text;
    node.dispatchEvent(new Event('input', { bubbles: true }));
    h.settleEvents();
  }
  async function click(name: string) {
    button(name).click();
    h.settleEvents();
    for (let i = 0; i < 16; i++) await Promise.resolve();
    h.flush();
  }
  return {
    ...h, button, click, field, type, requests, reads: () => reads,
    alert: () => h.target.querySelector('[role="alert"]')!,
    failSave: (value?: unknown) => { saveError = value; },
    failRead: (value: boolean) => { failRead = value; },
    replace: (rules: ReplacementRule[]) => { snapshot = { revision: snapshot.revision + 1, rules }; }
  };
}

test('Terms opens first, and the mounted editor keeps literal order, state, drafts and focus across view changes', async () => {
  const h = await mountEditor();
  try {
    expect(h.button('Terms').getAttribute('aria-pressed')).toBe('true');
    expect(h.button('Remove Sample')).toBeDefined();
    expect(h.reads()).toBe(0);
    await h.click('Replacements');
    expect(h.button('Replacements').getAttribute('aria-pressed')).toBe('true');
    expect(h.target.textContent).toContain('No replacements');
    const rules = [rule('Zulu', '  <img src=x>  '), rule('Alpha', '$1')];
    for (const { heardAs, write } of rules) {
      h.type('heardAs', heardAs);
      h.type('write', write);
      await h.click('Add rule');
      expect(document.activeElement).toBe(h.field('heardAs'));
    }
    expect(h.requests).toEqual([{ expectedRevision: 5, rules: rules.slice(0, 1) }, { expectedRevision: 6, rules }]);
    expect(h.target.querySelector('img')).toBeNull();
    const rows = () => [...h.target.querySelectorAll('ol li')].map(row => row.textContent);
    expect(rows()[0]).toContain('  <img src=x>  ');
    expect(rows()[1]).toContain('$1');
    await h.click('Enable replacement for Zulu');
    expect(h.button('Enable replacement for Zulu').getAttribute('aria-checked')).toBe('false');
    await h.click('Edit replacement for Zulu');
    h.type('heardAs', 'Zulu  One');
    h.type('write', 'New');
    expect(h.button('Delete replacement for Alpha').disabled).toBe(true);
    await h.click('Terms');
    expect(h.button('Remove Sample')).toBeDefined();
    await h.click('Replacements');
    expect(h.reads()).toBe(1);
    expect(h.field('heardAs').value).toBe('Zulu  One');
    expect(h.field('write').value).toBe('New');
    await h.click('Save changes');
    expect(h.requests.at(-1)?.rules).toEqual([rule('Zulu  One', 'New', false), rules[1]]);
    expect(h.window.document.activeElement).toBe(h.button('Edit replacement for Zulu  One'));
    await h.click('Edit replacement for Alpha');
    h.type('write', 'discard');
    await h.click('Cancel');
    expect(h.requests).toHaveLength(4);
    expect(rows()[1]).toContain('$1');
    await h.click('Enable replacement for Zulu  One');
    expect(h.button('Enable replacement for Zulu  One').getAttribute('aria-checked')).toBe('true');
    await h.click('Delete replacement for Alpha');
    expect(h.requests.at(-1)?.rules).toEqual([rule('Zulu  One', 'New')]);
    expect(h.window.document.activeElement).toBe(h.button('Delete replacement for Zulu  One'));
    await h.click('Delete replacement for Zulu  One');
    expect(rows()).toEqual([]);
    expect(document.activeElement).toBe(h.field('heardAs'));
  } finally { await h.cleanup(); }
});

test('native refusals keep the add or edit draft, associate field errors and hide private failures', async () => {
  const h = await mountEditor([rule('Écho', 'First', false), rule('Two', 'Second')]);
  try {
    await h.click('Replacements');
    for (const [code, field, value, message] of [
      ['heard_as_empty', 'heardAs', '  ', /Heard as/],
      ['write_empty', 'write', '\t', /Write/],
      ['heard_as_too_long', 'heardAs', 'é'.repeat(65), /128/],
      ['write_too_long', 'write', 'x'.repeat(129), /128/],
      ['duplicate_heard_as', 'heardAs', ' ÉCHO ', /already/]
    ] as const) {
      h.type('heardAs', 'source');
      h.type('write', 'output');
      h.type(field, value);
      h.failSave(code);
      await h.click('Add rule');
      expect(h.alert().textContent).toMatch(message);
      expect(h.field(field).getAttribute('aria-describedby')).toBe(h.alert().id);
      expect(h.field(field).getAttribute('aria-invalid')).toBe('true');
      expect(document.activeElement).toBe(h.field(field));
      expect(h.field(field).value).toBe(value);
      expect(h.button('Edit replacement for Two').disabled).toBe(true);
    }
    h.failSave('too_many_rules');
    await h.click('Add rule');
    expect(h.alert().textContent).toContain('256');
    await h.click('Cancel');
    await h.click('Edit replacement for Two');
    h.type('heardAs', 'écho');
    h.failSave('duplicate_heard_as');
    await h.click('Save changes');
    expect(h.alert().textContent).toContain('already');
    h.failSave(new Error('private detail'));
    await h.click('Save changes');
    expect(h.alert().textContent).not.toContain('private');
    expect(h.field('heardAs').value).toBe('écho');
    expect(h.requests.every(request => request.expectedRevision === 5)).toBe(true);
    expect(h.button('Edit replacement for Two')).toBeDefined();
  } finally { await h.cleanup(); }
});

test('failed reads lock writes and stale edits stay copyable through failed reload and explicit reselection', async () => {
  const h = await mountEditor([rule('Old', 'First'), rule('Keep', 'Second')]);
  try {
    h.failRead(true);
    await h.click('Replacements');
    expect(h.alert().textContent).not.toContain('private');
    expect(h.button('Add rule')).toBeUndefined();
    h.failRead(false);
    await h.click('Retry');
    await h.click('Edit replacement for Old');
    h.type('write', 'draft');
    h.replace([rule('Keep', 'Second')]);
    h.failRead(true);
    await h.click('Save changes');
    expect(h.field('write').value).toBe('draft');
    expect(h.field('write').readOnly).toBe(true);
    expect(h.button('Save changes').disabled).toBe(true);
    h.failRead(false);
    await h.click('Retry');
    expect(h.alert().textContent).toContain('cancel');
    expect(h.button('Edit replacement for Old')).toBeUndefined();
    expect(h.button('Edit replacement for Keep').disabled).toBe(true);
    expect(h.field('write').value).toBe('draft');
    await h.click('Save changes');
    expect(h.requests).toHaveLength(1);
    await h.click('Cancel');
    await h.click('Edit replacement for Keep');
    expect(h.field('write').value).toBe('Second');
    h.type('write', 'reselected');
    await h.click('Save changes');
    expect(h.requests[1]).toEqual({ expectedRevision: 6, rules: [rule('Keep', 'reselected')] });
  } finally { await h.cleanup(); }
});

test('a remounted controller cannot overlap or replay a pending save, even when the edit target shifts', async () => {
  const state = initialReplacementsState();
  const pending = Promise.withResolvers<ReplacementSnapshot>();
  let calls = 0;
  let snapshot = { revision: 1, rules: [rule('A', '1'), rule('B', '2')] };
  const mount = () => createReplacementsController(state, {
    read: async () => snapshot,
    save: () => { calls++; return pending.promise; }
  }, async () => {});
  const first = mount();
  await first.load();
  await first.edit(1);
  first.input('write', 'draft');
  const save = first.submit();
  const second = mount();
  await second.load();
  await second.submit();
  await second.remove(0);
  await second.cancel();
  expect(calls).toBe(1);
  snapshot = { revision: 2, rules: [rule('B', '2'), rule('C', '3')] };
  pending.reject('revision_conflict');
  await save;
  expect(state.snapshot).toEqual(snapshot);
  expect(state.draft.write).toBe('draft');
  await second.submit();
  await second.toggle(1);
  expect(calls).toBe(1);
});
