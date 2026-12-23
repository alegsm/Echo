import { createDashboardController, initialDashboardState } from '../src/lib/ui/dashboard/dashboard-controller';
import { createKeybindsController } from '../src/lib/ui/dashboard/panels/keybinds-controller';
import { createLanguagesController, type LanguagesState } from '../src/lib/ui/dashboard/panels/languages-controller';
import { createTranscriptionController } from '../src/lib/ui/dashboard/panels/transcription-controller';
import { createPermissionsController } from '../src/lib/ui/dashboard/panels/permissions-controller';
import { createDebugLogController } from '../src/lib/ui/dashboard/panels/debug-log-controller';
import { beforeAll, expect, test } from 'bun:test';
import { fileURLToPath } from 'node:url';
import { Window, type Element } from 'happy-dom';
import { compile } from 'svelte/compiler';
import { compileRenderer, sourcePath } from './helpers/render-svelte';
import { clientHarness } from './helpers/mount-svelte';
import { defaultSettings, keyAccount, providerOptions } from '../src/lib/core/settings';
import type { EchoSettings } from '../src/lib/core/settings';
import type { EchoRuntime } from '../src/lib/core/types';
import type { TranscriptionState } from '../src/lib/ui/dashboard/panels/transcription-controller';
import type { DebugLogState } from '../src/lib/ui/dashboard/panels/debug-log-controller';
import type { DesktopPermissions } from '../src/lib/core/types';
import { createNativeStorageClient } from '../src/lib/runtime/desktop/native-storage-client';
import { runtimeErrorCode } from '../src/lib/runtime/desktop/desktop-error';

// Markup and handler proofs only. Browser interaction and frost use the host harness.
let render: (settings?: Partial<EchoSettings>, presence?: Record<string, boolean>, permissions?: DesktopPermissions, state?: 'checking' | 'ready' | 'unknown') => string;
const windowsPermissions = {
  platform: 'windows',
  microphone: { granted: true, status: 'authorized', message: 'Echo can capture audio.' },
  accessibility: { granted: false, status: 'not_required', message: 'Not required on this platform.' },
  input_monitoring: { granted: false, status: 'not_required', message: 'Not required on this platform.' }
} satisfies DesktopPermissions;
let renderSetup: typeof render;
let renderKeybinds: (available?: boolean | null, permissions?: DesktopPermissions) => string;
beforeAll(async () => {
  const fixture = await compileRenderer(new URL('./helpers/DashboardFixture.svelte', import.meta.url));
  renderSetup = (settings = {}, presence = {}) => fixture({
    initialState: { tab: 'setup', setup: { step: 2 }, settings, providerKeyPresence: presence }
  });
  renderKeybinds = (available, permissions = windowsPermissions) => fixture({ component: 'keybinds',
    initialState: { settings: { pushToTalkShortcut: 'Control+Windows', fallbackShortcut: 'CommandOrControl+Shift+Space' },
      permissions },
    snapshot: { nativeModifierAvailable: available }
  });
  render = (settings = {}, presence = {}, permissions, state = permissions ? 'ready' : 'checking') => fixture({
    initialState: { tab: 'settings', settings: { restoreClipboard: false, ...settings },
      providerKeyPresence: presence, permissions, permissionCheckState: state }
  });
}, 60_000);

// Keep: compilation rejects broken imports and fixture syntax through the same public helper.
test('render compilation rejects missing imports and invalid fixtures', async () => {
  for (const compile of [
    () => compileRenderer('<script>import Missing from "./missing-fixture.svelte";</script><Missing />'),
    () => compileRenderer('<div'),
    () => compileRenderer(new URL('./helpers/missing-fixture.svelte', import.meta.url))
  ]) {
    const compilation = compile();
    await expect(compilation).rejects.toBeInstanceOf(AggregateError);
    await expect(compilation).rejects.toThrow('Test component compilation failed');
  }
});

test('Settings composes the available sections in order without section navigation', () => {
  const html = render();
  expect(html).toMatch(/<h1[^>]*>Settings<\/h1>/);
  const headings = [...html.matchAll(/<h2[^>]*>([^<]+)<\/h2>/g)].map((match) => match[1]);
  expect(headings).toEqual(['Shortcut', 'Paste', 'Microphone', 'Languages', 'Transcription', 'Permissions', 'Background', 'Debug log']);
  expect(html).not.toMatch(/<h2[^>]*>AI Correction<\/h2>/);
  expect(html).toContain('hosted AI Correction');
  expect(renderSetup()).toContain('favorite languages');
  expect(html).not.toContain('Settings sections');
  expect(html).not.toContain('Check key');
  expect(html).not.toContain('Transcription source');
  for (const control of ['Manage models and API keys', 'Desktop permissions', 'Detailed logging']) expect(html).toContain(control);
});

// Keep: the language panel says which models take favorites, and that Scribe v3 has a main one.
test.each([
  ['elevenlabs-scribe-v3', 'ElevenLabs receives all your favorites as hints in Dynamic mode. Your main language goes first; the others are secondary.'],
  ['deepgram-nova-3', 'Deepgram receives all your favorites as hints in Dynamic mode. Only ElevenLabs Scribe v3 uses your main language.'],
  ['openai-gpt-4o-mini-transcribe', 'OpenAI receives all your favorites as hints in Dynamic mode. Only ElevenLabs Scribe v3 uses your main language.'],
  ['groq-whisper-turbo', 'choose OpenAI, Deepgram or ElevenLabs Scribe v3.']
] as const)('Languages explains how %s uses favorites', (providerId, guide) => {
  const html = render({ providerId });
  expect(html).toContain(guide);
  expect(html.includes('main language')).toBe(providerId !== 'groq-whisper-turbo');
});

test('Languages asks for a model instead of describing a removed one', () => {
  const html = render({ providerId: 'xai-stt' });
  expect(html).toContain('Choose a model in Transcription > Hosted models to see how it uses your languages.');
  expect(html).not.toContain('receives all your favorites');
});

test('the sidebar brand shows the Echo mark alone, without the word Echo', () => {
  const html = render();
  const brand = html.match(/<span[^>]*class="[^"]*dashboard-brand[^"]*"[^>]*>([\s\S]*?)<\/span>/)?.[1];
  expect(brand).toContain('<svg');
  expect(brand?.replace(/<[^>]*>/g, '')).not.toContain('Echo');
  expect(html).not.toContain('brand-wordmark');
});

test('Shortcut shows the current key and Change; Paste exposes both named switches and shows both saved values', () => {
  const html = render();
  expect(html).toMatch(/<kbd[^>]*>Fn<\/kbd>/);
  expect(html).toMatch(/<button[^>]*>Change<\/button>/);
  expect(html).toContain('hands-free');
  expect(html).toMatch(/Hold [^<]*release to transcribe\./);
  expect(html).toMatch(/Tap once [^<]*tap again to transcribe\./);
  const instructions = html.match(/>\s*(Hold [^<]*Tap once [^<]*?tap again to transcribe\.)/)?.[1];
  expect(instructions).toBeDefined();
  expect(instructions!).not.toMatch(/\d|\bms\b/);
  for (const [label, checked] of [['Paste after transcription', true], ['Restore clipboard after paste', false]]) {
    expect(html).toMatch(new RegExp(`<button[^>]*role="switch"[^>]*aria-checked="${checked}"[^>]*aria-label="${label}"`));
  }
});

// Reads the rendered Setup model tiles the way assistive technology does: by group, name and description.
async function readSetup(...args: Parameters<typeof renderSetup>) {
  const window = new Window();
  try {
    const { document } = window;
    document.body.innerHTML = renderSetup(...args);
    const label = (node: Element | null) => node?.getAttribute('aria-label') ?? node?.textContent ?? '';
    const referenced = (node: Element, attribute: string) => (node.getAttribute(attribute) ?? '').split(/\s+/)
      .filter(Boolean).map((id) => label(document.getElementById(id))).join(' ');
    const groups = [...document.querySelectorAll('[role="group"]')].map((group) => ({
      name: referenced(group, 'aria-labelledby') || label(group),
      tiles: [...group.querySelectorAll('button[id^="provider-"]')].map((tile) => ({
        id: tile.id.replace('provider-', ''), name: label(tile), description: referenced(tile, 'aria-describedby')
      }))
    })).filter(({ tiles }) => tiles.length);
    return { groups, text: document.body.textContent,
      source: [...document.querySelectorAll('[role="status"]')].map(label).find((line) => line.includes(' selected. ')), keyField: document.querySelector('#provider-key')?.getAttribute('type') };
  } finally { await window.happyDOM.close(); }
}

// Keep: setup offers only current models, with what each costs and accepts before a key is added.
test('fresh Setup offers four current models with their facts and the selected password field', async () => {
  const { groups, text, keyField } = await readSetup();
  expect(groups.map(({ name }) => name)).toEqual(['Provider']);
  const [{ tiles }] = groups;
  expect(tiles.map(({ id, name }) => [id, name])).toEqual([
    ['groq-whisper-turbo', 'Groq Whisper Large v3 Turbo'], ['openai-gpt-4o-mini-transcribe', 'OpenAI GPT-Transcribe'],
    ['elevenlabs-scribe-v3', 'ElevenLabs Scribe v3'], ['deepgram-nova-3', 'Deepgram Nova-3']
  ]);
  const facts = [
    ['Processed on Groq servers', 'custom prompt', '$0.04 per audio hour', 'at least 10 seconds'],
    ['Processed on OpenAI servers', 'custom prompt', 'favorite languages', '$0.27 per audio hour ($0.0045 per minute)'],
    ['Processed on ElevenLabs servers', 'Phrasebook terms', 'favorite languages', '$0.20 per audio hour', 'add 20%'],
    ['Processed on Deepgram servers', 'favorite languages', '$0.26', '$0.0043 per minute', '$0.31', '$0.0052 per minute', 'add $0.0013 per minute']
  ];
  for (const [index, expected] of facts.entries()) for (const fact of expected) expect(tiles[index].description).toContain(fact);
  expect(tiles[2].description).not.toContain('custom prompt');
  expect(tiles[0].description).not.toContain('favorite languages');
  expect(text).toContain('OpenAI, Deepgram and ElevenLabs Scribe v3 also receive your favorite languages');
  expect(text).toContain('US dollar rates, checked 2026-12-22');
  expect(text).not.toContain('shared by Scribe');
  expect(keyField).toBe('password');
});

// Keep: a removed model is never offered, not even while it is saved or its key is.
test.each([
  ['groq-whisper-turbo', ['mistral-voxtral-3'], ['groq-whisper-turbo']],
  ['xai-stt', ['xai-stt'], []],
  ['mistral-voxtral-3', [], []],
  ['elevenlabs-scribe-v3', ['elevenlabs-scribe-v2'], ['elevenlabs-scribe-v3']]
] as const)('Setup with %s saved and keys %p offers the four models and marks %p', async (providerId, keys, marked) => {
  const presence = Object.fromEntries(providerOptions.map(({ id }) => [id, keys.some((key) => key === keyAccount(id))]));
  const settings = { providerId, providerKeySaved: Object.fromEntries(keys.map((key) => [key, true])) };
  const { groups, text, source, keyField } = await readSetup(settings, presence);
  expect(groups.map(({ name }) => name)).toEqual(['Provider']);
  expect(groups[0].tiles.map(({ id }) => id)).toEqual(providerOptions.map(({ id }) => id));
  const html = renderSetup(settings, presence);
  const pressed = [...html.matchAll(/<button(?=[^>]*aria-pressed="true")[^>]*id="provider-([^"]+)"/g)].map(([, id]) => id);
  expect(pressed).toEqual([...marked]);
  expect(text).not.toContain('Older models');
  expect(keyField).toBe(marked.length ? 'password' : undefined);
  if (!marked.length) {
    expect(text).toContain('Hosted · Choose a model');
    expect(source).toBe('Hosted selected. Choose a model before recording.');
  }
});

// Keep: Setup saves a destination without a dialog, so its tile and status name audio sharing.
test.each([
  ['deepgram-nova-3', true], ['deepgram-nova-3', false], ['groq-whisper-turbo', true]
] as const)('Setup with %s selected and sharing %p names audio sharing only for Deepgram', async (providerId, deepgramShareAudio) => {
  const notice = 'Share audio for training is on for Deepgram.';
  const { groups, source } = await readSetup({ providerId, deepgramShareAudio });
  const named = groups.flatMap(({ tiles }) => tiles).filter(({ description }) => description.includes(notice));
  expect(named.map(({ id }) => id)).toEqual(deepgramShareAudio ? ['deepgram-nova-3'] : []);
  expect(source).toContain('Hosted selected.');
  expect(source!.includes(notice)).toBe(deepgramShareAudio && providerId === 'deepgram-nova-3');
});

// Keep: a tile's explicit name hides its content, so only the description can carry the key warning.
// The status is saved under the Scribe v2 account that Scribe v3 keeps using.
test('the Scribe v3 tile describes an invalid key saved for Scribe v2 as needing attention', async () => {
  const presence = { 'elevenlabs-scribe-v3': true, 'groq-whisper-turbo': true };
  const read = async (status: 'valid' | 'invalid') => (await readSetup({ providerId: 'elevenlabs-scribe-v3',
    providerKeyStatuses: { 'elevenlabs-scribe-v2': status } }, presence)).groups.flatMap(({ tiles }) => tiles);
  const warned = (await read('invalid')).filter(({ description }) => description.includes('needs attention'));
  expect(warned.map(({ name }) => name)).toEqual(['ElevenLabs Scribe v3']);
  expect(warned[0].description).toContain('Processed on ElevenLabs servers');
  expect(warned[0].description).toContain('Configured');
  expect((await read('valid')).filter(({ description }) => description.includes('needs attention'))).toEqual([]);
});

// Keep: compiled settings markup contains no phrasebook support flow for any provider.
for (const provider of providerOptions) test(`${provider.label} ${provider.model} settings has no phrasebook support dialog`, () => {
  const html = render({ providerId: provider.id });
  expect(html).not.toContain('aria-label="Phrasebook support"');
  expect(html).not.toContain('ignores phrasebook');
});

test('Keychain presence configures an unchecked key; warnings appear on its tile and beside its empty password field', () => {
  const id = defaultSettings.providerId;
  const settings: Partial<EchoSettings> = {};
  expect(renderSetup(settings, { [id]: true })).toContain('Configured');
  expect(renderSetup(settings, { [id]: true })).toContain('Remove key');
  expect(renderSetup(settings, { [id]: false })).not.toMatch(/class="[^"]*remove-key/);
  expect(renderSetup({}, { [id]: true })).toMatch(/class="[^"]*remove-key/);
  expect(renderSetup({ ...settings, providerKeyStatuses: { [id]: 'valid' } }, { [id]: false })).not.toContain('Configured');
  const html = renderSetup({ ...settings, providerKeyStatuses: { [id]: 'invalid' } }, { [id]: true });
  expect(html).toMatch(/<input[^>]*id="provider-key"[^>]*type="password"/);
  expect(html).toContain('Paste your Groq key');
  expect(html.match(/aria-label="Credential needs attention"/g)).toHaveLength(2);
});


async function handlers(fail = false, platform = 'MacIntel') {
  let settings: EchoSettings = { ...defaultSettings, language: 'es' }, draft = settings.pushToTalkShortcut;
  const patches: unknown[] = [], errors: unknown[] = [];
  const ctx = { settings: () => settings, hotkeyDraft: () => draft, setHotkeyDraft: (next: string) => { draft = next; },
    setActionError: (message: unknown) => errors.push(message),
    updateSettings: async (patch: object) => { if (fail) throw new Error('private detail'); patches.push(patch); return settings = { ...settings, ...patch }; } };
  const state = { capturingHotkey: false, savingSettings: false };
  const controller = createKeybindsController(ctx, state, {
    contains: (target) => target instanceof CaptureControl && target.inside,
    isEditable: (target) => target instanceof CaptureControl && !!target.editable,
    isChangeButton: (target) => target instanceof CaptureControl && target.inside
  }, platform);
  const actions = { ...controller,
    captureHotkey: (event: Partial<KeyboardEvent>) => controller.captureHotkey(event as KeyboardEvent),
    pointerdown: (event: { target: EventTarget | null; relatedTarget?: EventTarget | null }) => controller.cancelHotkeyCaptureOutside(event.target),
    focusout: (event: { relatedTarget: EventTarget | null; target?: EventTarget | null }) => { if (event.relatedTarget) controller.cancelHotkeyCaptureOutside(event.relatedTarget); }
  };
  return { actions, state, draft: () => draft, patches, errors, settings: () => settings };
}
const key = (value: string, code = value) => ({ key: value, code, ctrlKey: false, metaKey: false, altKey: false, shiftKey: false, preventDefault() {}, stopPropagation() {} });

class CaptureControl extends EventTarget {
  readonly inside: boolean;
  readonly editable: string;
  constructor(inside = true, editable = '') {
    super();
    this.inside = inside;
    this.editable = editable;
  }
}

test.each(['pointerdown', 'focusout'])('%s outside Shortcut ends capture and restores the saved keycap', async (event) => {
  const h = await handlers();
  h.actions.startHotkeyCapture();
  h.actions[event]({ target: new CaptureControl(false), relatedTarget: new CaptureControl(false, 'input') });
  expect(h.state.capturingHotkey).toBe(false);
  expect(h.draft()).toBe(defaultSettings.pushToTalkShortcut);
  await h.actions.captureHotkey(key('q', 'KeyQ'));
  expect(h.patches).toEqual([]);
});

test.each(['input', 'textarea', 'select', 'contenteditable'])('keydown in an outside %s never saves or consumes typing', async (editable) => {
  const h = await handlers();
  let prevented = false;
  h.actions.startHotkeyCapture();
  await h.actions.captureHotkey({ ...key('q', 'KeyQ'), target: new CaptureControl(false, editable), preventDefault() { prevented = true; } });
  expect(h.patches).toEqual([]);
  expect(prevented).toBe(false);
  expect(h.state.capturingHotkey).toBe(false);
  expect(h.draft()).toBe(defaultSettings.pushToTalkShortcut);
});

test('pointer and focus moving within Shortcut keep chord capture active', async () => {
  const h = await handlers();
  h.actions.startHotkeyCapture();
  h.actions.pointerdown({ target: new CaptureControl() });
  h.actions.focusout({ relatedTarget: new CaptureControl() });
  await h.actions.captureHotkey({ ...key('k', 'KeyK'), ctrlKey: true, target: new CaptureControl() });
  expect(h.patches).toEqual([{ pushToTalkShortcut: 'Control+K' }]);
});

test('blank space focusout with no related target keeps capture active for the pointer handler', async () => {
  const h = await handlers();
  h.actions.startHotkeyCapture();
  h.actions.pointerdown({ target: new CaptureControl() });
  h.actions.focusout({ relatedTarget: null });
  await h.actions.captureHotkey({ ...key('k', 'KeyK'), ctrlKey: true, target: new CaptureControl() });
  expect(h.patches).toEqual([{ pushToTalkShortcut: 'Control+K' }]);
});

test.each([['Enter', 'Enter'], [' ', 'Space']])('keyboard Cancel with %s leaves the saved shortcut unchanged', async (value, code) => {
  const h = await handlers();
  let prevented = false;
  h.actions.startHotkeyCapture();
  await h.actions.captureHotkey({ ...key(value, code), target: new CaptureControl(), preventDefault() { prevented = true; } });
  expect(h.patches).toEqual([]);
  expect(prevented).toBe(false);
  h.actions.cancelHotkeyCapture();
  await h.actions.captureHotkey(key('k', 'KeyK'));
  expect(h.patches).toEqual([]);
});

test.each([false, true])('Tab with shift=%s ends capture and permits focus traversal without saving', async (shiftKey) => {
  const h = await handlers();
  let prevented = false;
  h.actions.startHotkeyCapture();
  await h.actions.captureHotkey({ ...key('Tab'), shiftKey, target: new CaptureControl(), preventDefault() { prevented = true; } });
  expect(h.patches).toEqual([]);
  expect(prevented).toBe(false);
  await h.actions.captureHotkey(key('k', 'KeyK'));
  expect(h.patches).toEqual([]);
});

test('page navigation preserves focus; the rail permission action opens and focuses Settings', async () => {
  const calls: string[] = [];
  const { selectTab } = createDashboardController(initialDashboardState(), {
    tick: async () => {}, focusPermissions: () => {
      calls.push('focus:settings-permissions', 'scroll:settings-permissions');
    }
  });
  for (const tab of ['history', 'phrasebook', 'providers', 'polish', 'settings'] as const) selectTab(tab);
  await Promise.resolve();
  expect(calls).toEqual([]);
  selectTab('permissions');
  selectTab('polish');
  await Promise.resolve();
  expect(calls).toEqual([]);
  selectTab('permissions');
  await Promise.resolve();
  expect(calls).toEqual(['focus:settings-permissions', 'scroll:settings-permissions']);
});

// Keep: the intact Paste card. Each switch commits its own flip and keeps unrelated settings; the
// third switch then reads the committed value both ways, and every switch is disabled while a save is pending.
test('every Paste switch persists through settings updates and preserves unrelated settings', async () => {
  const harness = await clientHarness(`<script>
    import KeybindsPanel from '${sourcePath('src/lib/ui/dashboard/panels/KeybindsPanel.svelte')}';
    import { provideDashboardContext } from '${sourcePath('src/lib/ui/dashboard/context.ts')}';
    let { save, initial, native } = $props();
    let settings = $state(initial), draft = initial.pushToTalkShortcut;
    provideDashboardContext({
      settings: () => settings, snapshot: () => ({ nativeModifierAvailable: true }), permissions: () => native,
      hotkeyDraft: () => draft, setHotkeyDraft: (next) => { draft = next; }, setActionError: () => {},
      async updateSettings(patch) { await save(patch); return settings = { ...settings, ...patch }; }
    });
    export const view = { settings: () => settings };
  </script><KeybindsPanel />`);
  const patches: unknown[] = [];
  let hold: Promise<void> | undefined;
  const save = async (patch: unknown) => { patches.push(patch); await hold; };
  const { view } = harness.mount({ save, initial: { ...defaultSettings, language: 'es' }, native: permissions(true) }) as { view: { settings(): EchoSettings } };
  const settle = async () => { for (let i = 0; i < 20; i++) await Promise.resolve(); harness.flush(); };
  const labels = ['Paste after transcription', 'Restore clipboard after paste', 'Double tap to paste'];
  const toggle = (label: string) => harness.target.querySelector(`[role="switch"][aria-label="${label}"]`) as unknown as HTMLButtonElement;
  const press = async (label: string) => { toggle(label).click(); harness.settleEvents(); await settle(); };
  try {
    for (const label of labels) await press(label);
    expect(patches).toEqual([{ pasteAfterTranscription: false }, { restoreClipboard: false }, { recopyOnDoubleTap: false }]);
    expect(view.settings()).toMatchObject({ pasteAfterTranscription: false, restoreClipboard: false, recopyOnDoubleTap: false, language: 'es', providerId: defaultSettings.providerId });
    const recopy = labels[2];
    expect(toggle(recopy).getAttribute('aria-checked')).toBe('false');
    let release!: () => void;
    hold = new Promise<void>((resolve) => { release = resolve; });
    await press(recopy);
    expect(patches.at(-1)).toEqual({ recopyOnDoubleTap: true });
    for (const label of labels) expect([label, toggle(label).hasAttribute('disabled')]).toEqual([label, true]);
    release();
    hold = undefined;
    await settle();
    expect(toggle(recopy).getAttribute('aria-checked')).toBe('true');
    for (const label of labels) expect([label, toggle(label).hasAttribute('disabled')]).toEqual([label, false]);
    expect(patches).toHaveLength(4);
  } finally { await harness.cleanup(); }
});

// Keep: the third Paste switch shows the saved value, and the Shortcut help names the gesture only while it is on.
test('Double tap to paste sits below Restore clipboard and its help follows the saved value', () => {
  for (const on of [true, false]) {
    const html = render({ recopyOnDoubleTap: on });
    const switches = [...html.matchAll(/<button[^>]*role="switch"[^>]*aria-label="([^"]+)"/g)].map((match) => match[1]);
    expect(switches.slice(0, 3)).toEqual(['Paste after transcription', 'Restore clipboard after paste', 'Double tap to paste']);
    expect(html).toMatch(new RegExp(`<button[^>]*role="switch"[^>]*aria-checked="${on}"[^>]*aria-label="Double tap to paste"`));
    expect(html).toContain('Pastes the latest successful transcript in History at your cursor, even with automatic paste off.');
    expect(html.includes('Double-tap to paste the latest successful transcript in History, even with automatic paste off.')).toBe(on);
  }
  for (const available of [true, false]) {
    const linux = renderKeybinds(available, { ...windowsPermissions, platform: 'linux' });
    expect(linux).toContain('Double-tap to copy the latest successful transcript in History.');
    expect(linux).toContain('aria-label="Double tap to copy"');
    expect(linux).not.toContain('Double-tap to paste');
  }
  // The degraded fallback branch carries the same sentence.
  const degraded = renderKeybinds(false);
  expect(degraded).toContain('Native shortcut unavailable.');
  expect(degraded).toContain('Double-tap to paste the latest successful transcript in History, even with automatic paste off.');
});

test('Change captures a shortcut targeting its button; Escape on Cancel cancels without saving', async () => {
  const h = await handlers();
  h.actions.startHotkeyCapture(); await h.actions.captureHotkey({ ...key('Escape'), target: new CaptureControl() });
  await h.actions.captureHotkey(key('k', 'KeyK'));
  expect(h.patches).toEqual([]);
  h.actions.startHotkeyCapture(); h.actions.cancelHotkeyCapture();
  await h.actions.captureHotkey(key('x', 'KeyX'));
  expect(h.patches).toEqual([]);
  h.actions.startHotkeyCapture(); await h.actions.captureHotkey({ ...key('k', 'KeyK'), ctrlKey: true, target: new CaptureControl() });
  expect(h.patches).toEqual([{ pushToTalkShortcut: 'Control+K' }]);
});

test('a rejected Paste save retains committed settings and reports a fixed error', async () => {
  const h = await handlers(true);
  await h.actions.saveRestoreClipboard(false);
  expect(h.settings().restoreClipboard).toBe(true);
  expect(h.errors.at(-1)).toBe('Settings could not be saved. Try again.');
});

// Keep: public controls, native patch encoding, rejection recovery and saved-value parity.
test('Transcription renders named languages, saved tags and a multiline prompt without truncating pastes', () => {
  const html = render({ languageMode: 'fixed', language: 'pt-BR', customPrompt: 'Use <plain> words.' });
  expect(html).toMatch(/<select[^>]*id="transcription-language"/);
  for (const [value, name] of [['automatic', 'Automatic'], ['dynamic', 'Dynamic'], ['fixed', 'Fixed'], ['en', 'English'], ['es', 'Spanish'], ['pt', 'Portuguese'], ['fr', 'French'], ['de', 'German'], ['it', 'Italian'], ['nl', 'Dutch'], ['ja', 'Japanese'], ['ko', 'Korean'], ['zh', 'Chinese'], ['pt-BR', 'pt-BR']]) {
    expect(html).toMatch(new RegExp(`<option[^>]*value="${value}"[^>]*>${name}</option>`));
  }
  expect(html).toMatch(/<option[^>]*value="pt-BR"[^>]*selected/);
  expect(render()).toMatch(/<option[^>]*value="automatic"[^>]*selected/);
  expect(html).toMatch(/<textarea[^>]*id="transcription-prompt"[^>]*rows="3"/);
  expect(html.match(/<textarea[^>]*id="transcription-prompt"[^>]*>/)![0]).not.toContain('maxlength');
  expect(html).toContain('Use &lt;plain> words.');
  expect(html).toContain('Style or context sent to Groq or OpenAI for Hosted recordings.');
});

async function transcriptionHandlers(initial: Partial<EchoSettings> = {}) {
  let settings = { ...defaultSettings, ...initial }, revision = 0;
  let rejection: unknown, hold: Promise<void> | undefined;
  const patches: Record<string, unknown>[] = [];
  const client = createNativeStorageClient({
    async invoke(_command, args) {
      patches.push(args!.patch as Record<string, unknown>);
      await hold;
      if (rejection) throw rejection;
      settings = { ...settings, ...args!.patch as object };
      return { previous: { settings, revision }, current: { settings, revision: ++revision }, changedFields: [] } as never;
    },
    async listen() { return () => {}; }
  });
  const ctx = { settings: () => settings, async updateSettings(patch: Partial<EchoSettings>) {
    settings = (await client.updateSettings(revision, patch)).current.settings;
    return settings;
  } };
  const state: TranscriptionState = { promptDraft: undefined, savingPrompt: false, promptError: null };
  const controller = createTranscriptionController(ctx, state);
  const languageState: LanguagesState = { saving: false };
  const languages = createLanguagesController({ ...ctx, settingsRevision: () => revision }, languageState);
  const change = (event: Event) => {
    const value = (event.currentTarget as HTMLSelectElement).value;
    return value ? languages.chooseFixed(value) : languages.chooseMode('automatic');
  };
  const actions = { input: controller.editPrompt, change, blur: controller.savePrompt,
    prompt: controller.currentPrompt, promptError: () => state.promptError, languageError: () => languageState.error };
  return { actions, patches, settings: () => settings,
    reject: (error: unknown) => { rejection = error; }, hold: (promise: Promise<void>) => { hold = promise; } };
}
const fieldEvent = (value: string) => ({ currentTarget: { value } } as unknown as Event);

test('language selection and prompt blur persist and clear through the native settings client', async () => {
  const h = await transcriptionHandlers({ languageMode: 'fixed', language: 'pt-BR', customPrompt: 'Saved context' });
  expect(h.actions.prompt()).toBe('Saved context');
  await h.actions.change(fieldEvent('es'));
  h.actions.input(fieldEvent('Use short sentences.\nKeep names.'));
  expect(h.patches).toEqual([{ languageMode: 'fixed', language: 'es', favoriteLanguages: [], unlistedLanguage: 'pt-BR' }]);
  await h.actions.blur();
  await h.actions.change(fieldEvent(''));
  h.actions.input(fieldEvent(''));
  await h.actions.blur();
  expect(h.patches).toEqual([{ languageMode: 'fixed', language: 'es', favoriteLanguages: [], unlistedLanguage: 'pt-BR' }, { customPrompt: 'Use short sentences.\nKeep names.' }, { languageMode: 'automatic', language: null, favoriteLanguages: [], unlistedLanguage: 'pt-BR' }, { customPrompt: null }]);
  expect(h.settings().language).toBeUndefined();
  expect(h.settings().customPrompt).toBeUndefined();
  await h.actions.blur();
  expect(h.patches).toHaveLength(4);
});

test('native validation errors retain an oversized draft and allow retry', async () => {
  const draft = 'é'.repeat(4001);
  const h = await transcriptionHandlers({ customPrompt: 'Saved' });
  h.reject('invalid storage field: customPrompt');
  h.actions.input(fieldEvent(draft));
  await h.actions.blur();
  expect(h.actions.prompt()).toBe(draft);
  expect(h.settings().customPrompt).toBe('Saved');
  expect(h.patches).toEqual([{ customPrompt: draft }]);
  expect(h.actions.promptError()).toBe('Too long. Accented and non-Latin characters count extra.');
  h.reject(new Error('invalid storage field: language'));
  await h.actions.change(fieldEvent('invalid_tag'));
  expect(h.actions.languageError()).toBe('Language must be a valid language tag, such as en or pt-BR.');
  expect(h.settings().language).toBeUndefined();
  h.reject(undefined);
  h.actions.input(fieldEvent('Corrected'));
  await h.actions.blur();
  expect(h.settings().customPrompt).toBe('Corrected');
  expect(h.actions.promptError()).toBeNull();
});

test('a pending prompt save preserves newer edits and a failed save hides private details', async () => {
  const h = await transcriptionHandlers();
  let release!: () => void;
  h.hold(new Promise<void>((resolve) => { release = resolve; }));
  h.actions.input(fieldEvent('First'));
  const saving = h.actions.blur();
  h.actions.input(fieldEvent('Newer'));
  release();
  await saving;
  expect(h.actions.prompt()).toBe('Newer');
  h.reject(new Error('private detail'));
  await h.actions.blur();
  expect(h.actions.prompt()).toBe('Newer');
  expect(h.actions.promptError()).toBe('Custom prompt could not be saved. Try again.');
});

// Keep: three native permission states, sequential grant emphasis and logging failure recovery.
const permissionState = (granted: boolean) => ({ granted, status: granted ? 'granted' : 'unknown_or_denied', message: undefined });
const permissions = (granted: boolean): DesktopPermissions => ({
  platform: 'macos',
  microphone: permissionState(granted), accessibility: permissionState(granted),
  input_monitoring: permissionState(granted)
});
test('Permissions shows three native states, lights the first pending Grant and keeps Globe separate', () => {
  const mixed = { ...permissions(false), microphone: permissionState(true) };
  const html = render({}, {}, mixed);
  const list = html.match(/<ul[^>]*aria-label="Desktop permissions"[^>]*>([\s\S]*?)<\/ul>/)![1];
  expect(list.match(/<li\b/g)).toHaveLength(3);
  expect(list.match(/>Granted</g)).toHaveLength(1);
  expect(list.match(/>Not granted</g)).toHaveLength(2);
  expect(list).not.toContain('Globe tap action');
  const grants = [...list.matchAll(/<button[^>]*aria-label="Grant ([^"]+)"[^>]*>/g)];
  expect(grants.map((match) => match[1])).toEqual(['Accessibility', 'Input Monitoring']);
  expect(grants[0][0]).toContain('echo-lit');
  expect(grants[1][0]).not.toContain('echo-lit');
  expect(html).toContain('1/3 granted');
  expect(html).not.toContain('Use Fn for Echo'); // Hidden until the native macOS result arrives.
  expect(html).toContain('Re-check');
  expect(render({}, {}, permissions(true))).toContain('3/3 granted');
  expect(render()).not.toContain('>Granted<');
  expect(render({ debugLoggingEnabled: true })).toMatch(/<button[^>]*role="switch"[^>]*aria-checked="true"[^>]*aria-labelledby="debug-log-label"/);
});

function permissionHandlers(ctx: object, bindings: object = {}) {
  return createPermissionsController(ctx as Parameters<typeof createPermissionsController>[0], { permissionRefreshState: 'idle', permissionAction: undefined }, {
    tick: async () => {}, activeElement: () => null, focusHeading() {}, refreshFn: async () => {}, ...bindings
  });
}
// Keep: unknown native consent remains visible and offers the OS Settings action.
test('unknown microphone consent needs attention with a Settings action', async () => {
  const native = { ...permissions(true), microphone: { granted: false, status: 'unknown', message: 'Check microphone settings.' } };
  const html = render({}, {}, native);
  const list = html.match(/<ul[^>]*aria-label="Desktop permissions"[^>]*>([\s\S]*?)<\/ul>/)![1];
  expect(list).toContain('Unknown');
  expect(list).toMatch(/aria-label="Settings Microphone"[^>]*>Settings</);
  expect(html).toContain('2/3 granted');
  expect(html).not.toContain('Permissions granted');
  const calls: string[] = [];
  const feedback: { error: string | null } = { error: null };
  const actions = permissionHandlers({
    setActionError(value: string | null) { feedback.error = value; },
    runtime: () => ({ async openDesktopPermissionSettings(kind: string) { calls.push(kind); throw new Error('native shell failed'); } })
  });
  await actions.openPermissionSettings('microphone');
  expect(calls).toEqual(['microphone']);
  expect(feedback.error).toBe('Could not open System Settings. Try again.');
});
// Keep: the Settings action shares the permission panel's pending guard.
test('microphone Settings rejects repeated actions until opening completes', async () => {
  let calls = 0;
  let release!: () => void;
  const opening = new Promise<void>((resolve) => { release = resolve; });
  const actions = permissionHandlers({
    setActionError() {},
    runtime: () => ({ async openDesktopPermissionSettings() { calls++; await opening; } })
  });
  const pending = actions.openPermissionSettings('microphone');
  const repeated = actions.openPermissionSettings('microphone');
  release();
  await Promise.all([pending, repeated]);
  expect(calls).toBe(1);
});
test.each([false, true])('Grant and Re-check use native results with microphone granted=%s', async (granted) => {
  let current = permissions(false), next = permissions(granted);
  const calls: string[] = [];
  const ctx = { permissions: () => current, permissionCheckState: () => 'ready', setActionError() {}, setPermissions: (value: DesktopPermissions) => { current = value; },
    async refreshPermissions() { calls.push('check'); current = next; },
    runtime: () => ({ async requestDesktopPermission(kind: string) { calls.push(kind); return next; },
      async openDesktopPermissionSettings() { calls.push('settings'); } }) };
  const actions = permissionHandlers(ctx);
  await actions.requestPermission('microphone');
  await actions.openPermissionSettings('accessibility');
  expect(current.microphone.granted).toBe(granted);
  expect(current.accessibility.granted).toBe(granted);
  next = permissions(true);
  await actions.doRefresh();
  expect(current).toBe(next);
  expect(calls).toEqual(['microphone', ...(!granted ? ['settings'] : []), 'settings', 'check']);
});
test('Debug log saves before attaching, detaches on off, shows the native path and recovers from failures', async () => {
  const calls: unknown[] = [];
  let failure = false;
  const state: DebugLogState = { diagnosticStatus: { state: 'off', message: '' }, logPath: undefined, logPathState: 'loading', actionMessage: '', isSaving: false };
  const controller = createDebugLogController({
    async updateSettings(patch: object) { calls.push(patch); if (failure) throw new Error('private native detail'); return defaultSettings; }
  }, state, {
    async loadContext() { if (failure) throw new Error('private path'); return { logFilePath: '/native/logs/Echo.log' }; },
    subscribeStatus: () => () => {},
    async attach() { calls.push('attach'); }, async detach() { calls.push('detach'); }
  });
  const actions = { ...controller, path: () => state.logPath, pathState: () => state.logPathState, error: () => state.actionMessage };
  await actions.loadDiagnosticContext();
  expect(actions.path()).toBe('/native/logs/Echo.log');
  expect(actions.pathState()).toBe('ready');
  await actions.saveDiagnosticsSettings({ debugLoggingEnabled: true });
  await actions.saveDiagnosticsSettings({ debugLoggingEnabled: false });
  expect(calls).toEqual([{ debugLoggingEnabled: true }, 'attach', { debugLoggingEnabled: false }, 'detach']);
  failure = true;
  await actions.loadDiagnosticContext();
  expect(actions.path()).toBeUndefined();
  expect(actions.pathState()).toBe('unavailable');
  await actions.saveDiagnosticsSettings({ debugLoggingEnabled: true });
  expect(actions.error()).toBe('Could not change detailed logging. Try again.');
  expect(calls.at(-1)).toEqual({ debugLoggingEnabled: true });
});

// Keep: malformed native responses cannot blank Settings or invent denied permissions.
test.each(['microphone', 'accessibility', 'input_monitoring'] as const)('missing %s remains unknown without breaking Settings or the rail', (kind) => {
  const partial = permissions(true);
  delete (partial as Partial<DesktopPermissions>)[kind];
  const html = render({}, {}, partial);
  expect(html).toContain('Debug log');
  expect(html).not.toContain('3/3 granted');
  expect(html).toContain('Unknown');
  expect(html).not.toContain('Permissions granted');
  expect(html).not.toMatch(/aria-label="Grant /);
});
test.each([['checking', 'Checking…'], ['unknown', 'Unknown']] as const)('%s permission results offer no Grant or count', (state, label) => {
  const html = render({}, {}, undefined, state);
  const list = html.match(/<ul[^>]*aria-label="Desktop permissions"[^>]*>([\s\S]*?)<\/ul>/)![1];
  expect(list.match(new RegExp(`>${label}<`, 'g'))).toHaveLength(3);
  expect(list).not.toContain('Not granted');
  expect(list).not.toMatch(/aria-label="Grant /);
  expect(html).not.toMatch(/\d\/3 granted/);
});
test.each(['denied', 'failed', 'partial', 'missing'] as const)('native permission refresh keeps History selected through %s and recovery', async (outcome) => {
  const state = initialDashboardState({ permissions: permissions(true), permissionCheckState: 'ready' });
  let release!: () => void;
  let recover = false;
  state.runtime = { async getDesktopPermissions() {
    await new Promise<void>((resolve) => { release = resolve; });
    if (recover) return permissions(true);
    if (outcome === 'failed') throw new Error('private');
    if (outcome === 'missing') return undefined;
    if (outcome === 'partial') return { microphone: permissionState(false) };
    return permissions(false);
  } } as unknown as EchoRuntime;
  const shell = createDashboardController(state, { tick: async () => {}, focusPermissions() {} });
  const pending = shell.context.refreshPermissions();
  expect(state.permissionCheckState).toBe('checking');
  release(); await pending;
  expect(state.settingsTab).toBe('history');
  expect(state.permissionCheckState).toBe(['failed', 'missing'].includes(outcome) ? 'unknown' : 'ready');
  expect(state.permissions).toEqual(outcome === 'denied' ? permissions(false) : outcome === 'partial' ? { microphone: permissionState(false) } as DesktopPermissions : undefined);
  if (outcome === 'failed') expect(state.actionError).toBe('Permission check failed. Re-check to try again.');
  else shell.context.setActionError('Unrelated error');
  recover = true;
  const retry = shell.context.refreshPermissions(); release(); await retry;
  expect(state.permissions).toEqual(permissions(true));
  expect(state.permissionCheckState).toBe('ready');
  expect(state.actionError).toBe(outcome === 'failed' ? null : 'Unrelated error');
  expect(state.settingsTab).toBe('history');
});

// Keep: native disabled buttons lose keyboard focus while aria-disabled stays focusable.
test('Grant and Re-check stay focusable while their handlers reject repeat activation', async () => {
  const html = render({}, {}, permissions(false));
  for (const button of html.match(/<button[^>]*(?:class="recheck|aria-label="Grant )[^>]*>/g) ?? []) {
    expect(button).toContain('aria-disabled="false"');
    expect(button).not.toMatch(/\sdisabled(?:[\s=>])/);
  }
  let release!: () => void;
  let requests = 0;
  let hold: Promise<void>;
  const ctx = { permissions: () => permissions(false), permissionCheckState: () => 'ready', setActionError() {}, setPermissions() {},
    refreshPermissions: async () => { requests++; await hold; },
    runtime: () => ({ requestDesktopPermission: async () => { requests++; await hold; return permissions(true); } }) };
  const actions = permissionHandlers(ctx);
  for (const action of [() => actions.doRefresh(), () => actions.requestPermission('microphone')]) {
    hold = new Promise<void>((resolve) => { release = resolve; });
    const pending = action();
    const recheck = actions.doRefresh();
    const grant = actions.requestPermission('microphone');
    release(); await Promise.all([pending, recheck, grant]);
  }
  expect(requests).toBe(2);
});
test('the rail announces unknown permissions after a failed check, even with stale grants', () => {
  const html = render({}, {}, permissions(true), 'unknown');
  expect(html).toContain('Permissions unknown');
  expect(html).not.toContain('Permissions granted');
  expect(html).not.toContain('Checking permissions');
});

test('a successful Grant moves focus to Permissions when its focused action disappears', async () => {
  const trigger = { isConnected: true };
  let focused = false;
  const actions = permissionHandlers({
    permissions: () => permissions(false), permissionCheckState: () => 'ready', setActionError() {},
    setPermissions() { trigger.isConnected = false; },
    runtime: () => ({ requestDesktopPermission: async () => permissions(true) })
  }, { activeElement: () => trigger, focusHeading() { focused = true; } });
  await actions.requestPermission('microphone', trigger as HTMLButtonElement);
  expect(focused).toBe(true);
});

// Merge: settings_changed status, presence and draft parity use one controller matrix.
test.each(['invalid', 'valid', 'failure'] as const)('native settings reload preserves drafts and refreshes presence once (%s)', async (status) => {
  const failure = status === 'failure';
  const state = initialDashboardState();
  state.apiKeyDrafts[defaultSettings.providerId] = 'synthetic-draft';
  state.hotkeyDraft = 'Control+K';
  let reads = 0;
  const saved = { ...defaultSettings, providerKeyStatuses: { [defaultSettings.providerId]: failure ? 'valid' as const : status } };
  state.runtime = {
    async getSettings() { if (failure) throw new Error('private storage detail'); return saved; },
    async getProviderApiKeyPresence() { reads++; return { [defaultSettings.providerId]: true }; }
  } as unknown as EchoRuntime;
  const shell = createDashboardController(state, { tick: async () => {}, focusPermissions() {} });
  shell.handleRuntimeEvent({ type: 'settings_changed' });
  for (let i = 0; i < 5; i++) await Promise.resolve();
  expect(state.settings).toEqual(failure ? defaultSettings : saved);
  expect(state.apiKeyDrafts[defaultSettings.providerId]).toBe('synthetic-draft');
  expect(state.hotkeyDraft).toBe('Control+K');
  expect(reads).toBe(failure ? 0 : 1);
  expect(state.actionError).toBe(failure ? 'Settings could not be refreshed. Try again.' : null);
});

// Keep: the panel header uses the Fn row's refresh path and suppresses concurrent re-checks.
test('Permissions header re-check refreshes the Fn row once while pending', async () => {
  let checks = 0, fnReads = 0, release!: () => void;
  const actions = permissionHandlers({ refreshPermissions: async () => { checks++; } }, {
    refreshFn: async () => { fnReads++; await new Promise<void>((resolve) => { release = resolve; }); }
  });
  const pending = actions.doRefresh();
  await actions.doRefresh();
  expect([checks, fnReads]).toEqual([1, 1]);
  release(); await pending;
});

// Keep: diagnostic status subscription is owned by the panel mount, and pending saves reject repetition.
test('Debug log mount loads its path, follows native status and removes its listener', async () => {
  const state: DebugLogState = { diagnosticStatus: { state: 'off', message: '' }, logPath: undefined,
    logPathState: 'loading', actionMessage: '', isSaving: false };
  let listener!: (status: DebugLogState['diagnosticStatus']) => void;
  let removed = false, saves = 0, attaches = 0, release!: () => void;
  const controller = createDebugLogController({
    async updateSettings() { saves++; await new Promise<void>((resolve) => { release = resolve; }); return defaultSettings; }
  }, state, {
    loadContext: async () => ({ logFilePath: '/native/logs/Echo.log' }),
    subscribeStatus(next) { listener = next; return () => { removed = true; }; },
    attach: async () => { attaches++; }, detach: async () => {}
  });
  const cleanup = controller.mount();
  await Promise.resolve();
  expect(state.logPath).toBe('/native/logs/Echo.log');
  listener({ state: 'error', message: 'Unavailable' });
  expect(state.diagnosticStatus).toEqual({ state: 'error', message: 'Unavailable' });
  const pending = controller.saveDiagnosticsSettings({ debugLoggingEnabled: true });
  await controller.saveDiagnosticsSettings({ debugLoggingEnabled: true });
  expect([saves, attaches]).toEqual([1, 0]);
  release(); await pending;
  expect([saves, attaches]).toEqual([1, 1]);
  cleanup();
  expect(removed).toBe(true);
});

// Keep: the header owns permission pending, independently of the Fn read.
test.each([false, true])('Permissions re-check settles before a delayed Fn read (failure: %s)', async (failure) => {
  let finishPermissions!: () => void, finishFn!: () => void;
  const permission = new Promise<void>(resolve => { finishPermissions = resolve; });
  const fn = new Promise<void>(resolve => { finishFn = resolve; });
  const state = { permissionRefreshState: 'idle' as 'idle' | 'checking', permissionAction: undefined };
  const controller = createPermissionsController({
    refreshPermissions: async () => { await permission; if (failure) throw new Error('check failed'); },
    runtime: () => undefined, setActionError() {}, setPermissions() {}
  }, state, { tick: async () => {}, activeElement: () => null, focusHeading() {}, refreshFn: () => fn });
  const pending = controller.doRefresh().catch(() => {});
  expect(state.permissionRefreshState).toBe('checking');
  finishPermissions();
  for (let i = 0; i < 10; i++) await Promise.resolve();
  try { expect(state.permissionRefreshState).toBe('idle'); }
  finally { finishFn(); await pending; }
});

// Keep: the saved accelerator must preserve the physical OS modifier.
test.each([['Win32', 'Super+Alt+F9'], ['MacIntel', 'CommandOrControl+Alt+F9']])('recorder preserves Meta on %s', async (platform, expected) => {
  const h = await handlers(false, platform);
  h.actions.startHotkeyCapture();
  await h.actions.captureHotkey({ ...key('F9', 'F9'), metaKey: true, altKey: true });
  expect(h.patches).toEqual([{ pushToTalkShortcut: expected }]);
});

// Keep: Windows permission rows describe requirements, not hook availability.
test('healthy Windows permission payload has no degraded shortcut copy', () => {
  expect(render({ pushToTalkShortcut: 'Control+Windows' }, {}, windowsPermissions)).not.toContain('Native shortcut unavailable.');
});

// Keep: only a known hook failure shows degraded instructions, with a usable accelerator.
test('Shortcut uses native availability and formats the Windows fallback', () => {
  const html = renderKeybinds(false);
  expect(html).toContain('Native shortcut unavailable.');
  expect(html).toContain('Fallback: Ctrl+Shift+Space.');
  expect(html).toContain('Press once to record, then press again to transcribe.');
  expect(html).not.toContain('Hold this key to record');
  for (const available of [true, undefined, null]) expect(renderKeybinds(available)).not.toContain('Native shortcut unavailable.');
});

// Keep: fresh installs expose the sole credential path directly.
test('fresh Provider offers a password without credential-source controls', () => {
  const html = renderSetup();
  expect(html).toMatch(/<input[^>]*id="provider-key"[^>]*type="password"/);
  expect(html).not.toContain('Where the key lives');
  expect(html).not.toContain('Environment variable');
  expect(html).not.toContain('provider-env');
});

// Keep: Background markup matrix over platform copy, labels and every saved combination, including a fresh install.
const backgroundLabels = { runInBackground: 'Keep Echo running when the dashboard closes', launchAtLogin: 'Start Echo at login' } as const;
test.each([
  ['macos', permissions(true), 'Echo stays in the menu bar. Quit from there or with Cmd+Q.'],
  ['windows', windowsPermissions, 'Echo stays in the notification area. Quit from its icon.']
] as const)('Background on %s shows platform help and each saved switch combination', (_platform, native, keepRunningHelp) => {
  for (const [runInBackground, launchAtLogin] of [[false, false], [true, false], [false, true], [true, true]]) {
    const html = render({ runInBackground, launchAtLogin }, {}, native);
    const card = html.match(/<section[^>]*aria-labelledby="settings-background"[^>]*>([\s\S]*?)<\/section>/)![1];
    expect(card).toMatch(/<h2[^>]*>Background<\/h2>/);
    expect([...card.matchAll(/<p[^>]*>([^<]+)<\/p>/g)].map((match) => match[1])).toEqual([keepRunningHelp, 'Opens Echo when you sign in.']);
    for (const [field, checked] of [['runInBackground', runInBackground], ['launchAtLogin', launchAtLogin]] as const) {
      const button = card.match(new RegExp(`<button[^>]*aria-label="${backgroundLabels[field]}"[^>]*>`))![0];
      expect(button).toContain('role="switch"');
      expect(button).toContain(`aria-checked="${checked}"`);
      expect(button).toContain('aria-disabled="false"');
    }
  }
  const fresh = render({}, {}, native);
  for (const label of Object.values(backgroundLabels)) expect(fresh).toMatch(new RegExp(`<button[^>]*aria-checked="false"[^>]*aria-label="${label}"`));
});

// Keep: the intact Background card commits through the native settings client and reads
// login-item status through the Tauri invoke boundary; these are the only commands it sends.
const STATUS = 'get_launch_at_login_status', UPDATE = 'update_persisted_settings';
type BackgroundOptions = {
  initial?: Partial<EchoSettings>;
  native?: DesktopPermissions;
  status?: (saved: EchoSettings) => Promise<{ registered: boolean }>;
};
async function mountBackground(options: BackgroundOptions = {}) {
  const harness = await clientHarness(`<script>
    import BackgroundPanel from '${sourcePath('src/lib/ui/dashboard/panels/BackgroundPanel.svelte')}';
    import { provideDashboardContext } from '${sourcePath('src/lib/ui/dashboard/context.ts')}';
    let { client, native, initial } = $props();
    let settings = $state(initial), alert = $state(null), revision = 0;
    provideDashboardContext({
      settings: () => settings, permissions: () => native, setActionError: (message) => { alert = message; },
      async updateSettings(patch) {
        const commit = await client.updateSettings(revision, patch);
        revision = commit.current.revision;
        return settings = commit.current.settings;
      }
    });
    let shown = $state(true);
    export const view = { alert: () => alert, settings: () => settings, show: (next) => { shown = next; } };
  </script>{#if shown}<BackgroundPanel />{/if}`);
  const commands: string[] = [], patches: unknown[] = [];
  let saved: EchoSettings = { ...defaultSettings, language: 'es', ...options.initial }, revision = 0;
  let hold: Promise<void> | undefined, rejection: unknown;
  let status = options.status ?? (async (current: EchoSettings) => ({ registered: current.launchAtLogin }));
  harness.install('isTauri', true);
  (harness.window as any).__TAURI_INTERNALS__ = { invoke: (command: string) => {
    commands.push(command);
    if (command !== STATUS) throw new Error(`unexpected ${command}`);
    return status(saved);
  } };
  const client = createNativeStorageClient({
    async invoke(command, args) {
      commands.push(command);
      patches.push(args!.patch);
      await hold;
      if (rejection) throw rejection;
      const previous = { settings: saved, revision };
      saved = { ...saved, ...args!.patch as object };
      return { previous, current: { settings: saved, revision: ++revision }, changedFields: Object.keys(args!.patch as object) } as never;
    },
    async listen() { return () => {}; }
  });
  const { view } = harness.mount({ client, native: options.native ?? permissions(true), initial: saved }) as { view: { alert(): string | null; settings(): EchoSettings; show(next: boolean): void } };
  const settle = async () => { for (let i = 0; i < 20; i++) await Promise.resolve(); harness.flush(); };
  await settle();
  const switches = (label: keyof typeof backgroundLabels) => harness.target.querySelector(`[aria-label="${backgroundLabels[label]}"]`) as unknown as HTMLButtonElement;
  async function press(label: keyof typeof backgroundLabels) {
    switches(label).focus();
    switches(label).click();
    harness.settleEvents();
    await settle();
  }
  function holdSaves() {
    let release!: () => void;
    hold = new Promise<void>((resolve) => { release = resolve; });
    return async () => { release(); hold = undefined; await settle(); };
  }
  // Every line the card shows under its switch labels, in order.
  const lines = () => [...harness.target.querySelectorAll('section p')].map((line) => ({ text: line.textContent, alert: line.getAttribute('role') === 'alert' }));
  return { harness, view, commands, patches, switches, press, holdSaves, settle, lines,
    reject: (error: unknown) => { rejection = error; },
    setStatus: (next: typeof status) => { status = next; } };
}

function deferredStatus() {
  let resolve!: (value: { registered: boolean }) => void;
  const promise = new Promise<{ registered: boolean }>((done) => { resolve = done; });
  return { promise, resolve };
}

const macHelp = 'Echo stays in the menu bar. Quit from there or with Cmd+Q.';
const helpLines = [{ text: macHelp, alert: false }, { text: 'Opens Echo when you sign in.', alert: false }];

test('Background switches enable and disable one setting at a time, keep focus while pending and send only settings commits', async () => {
  const h = await mountBackground();
  try {
    expect(h.commands).toEqual([STATUS]);
    const release = h.holdSaves();
    await h.press('runInBackground');
    for (const label of ['runInBackground', 'launchAtLogin'] as const) {
      expect(h.switches(label).getAttribute('aria-disabled')).toBe('true');
      expect(h.switches(label).hasAttribute('disabled')).toBe(false);
    }
    expect(h.harness.window.document.activeElement).toBe(h.switches('runInBackground') as never);
    await h.press('runInBackground');
    await h.press('launchAtLogin');
    expect(h.patches).toEqual([{ runInBackground: true }]);
    await release();
    expect(h.switches('runInBackground').getAttribute('aria-checked')).toBe('true');
    expect(h.switches('runInBackground').getAttribute('aria-disabled')).toBe('false');
    await h.press('launchAtLogin');
    await h.press('runInBackground');
    expect(h.patches).toEqual([{ runInBackground: true }, { launchAtLogin: true }, { runInBackground: false }]);
    expect(h.view.settings()).toEqual({ ...defaultSettings, language: 'es', runInBackground: false, launchAtLogin: true });
    expect([h.switches('runInBackground').getAttribute('aria-checked'), h.switches('launchAtLogin').getAttribute('aria-checked')]).toEqual(['false', 'true']);
    expect(h.commands).toEqual([STATUS, UPDATE, UPDATE, STATUS, UPDATE]);
  } finally { await h.harness.cleanup(); }
});

test('a rejected Background save keeps committed switches, reports the shared alert and clears it on the next save', async () => {
  const h = await mountBackground();
  try {
    await h.press('launchAtLogin');
    h.reject(new Error('private native detail'));
    await h.press('launchAtLogin');
    expect(h.view.alert()).toBe('Settings could not be saved. Try again.');
    expect(h.view.settings().launchAtLogin).toBe(true);
    expect(h.switches('launchAtLogin').getAttribute('aria-checked')).toBe('true');
    h.reject(undefined);
    const release = h.holdSaves();
    await h.press('launchAtLogin');
    expect(h.view.alert()).toBeNull();
    await release();
    expect(h.switches('launchAtLogin').getAttribute('aria-checked')).toBe('false');
    expect(h.patches).toEqual([{ launchAtLogin: true }, { launchAtLogin: false }, { launchAtLogin: false }]);
    expect(h.commands).toEqual([STATUS, UPDATE, STATUS, UPDATE, STATUS, UPDATE, STATUS]);
  } finally { await h.harness.cleanup(); }
});

// Keep: Settings unmounts on navigation, and the pending guard must outlive the card.
test('a pending Background save stays guarded after Settings unmounts and mounts again', async () => {
  const h = await mountBackground();
  try {
    const release = h.holdSaves();
    await h.press('runInBackground');
    h.view.show(false); h.harness.flush();
    expect(h.harness.target.querySelector('[role="switch"]')).toBeNull();
    h.view.show(true); h.harness.flush();
    for (const label of ['runInBackground', 'launchAtLogin'] as const) {
      expect(h.switches(label).getAttribute('aria-disabled')).toBe('true');
      await h.press(label);
    }
    expect(h.commands).toEqual([STATUS, UPDATE, STATUS]);
    await release();
    expect([h.switches('runInBackground').getAttribute('aria-checked'), h.switches('launchAtLogin').getAttribute('aria-checked')]).toEqual(['true', 'false']);
    for (const label of ['runInBackground', 'launchAtLogin'] as const) expect(h.switches(label).getAttribute('aria-disabled')).toBe('false');
    expect(h.patches).toEqual([{ runInBackground: true }]);
  } finally { await h.harness.cleanup(); }
});

// Keep: a refused registration keeps the committed switch, shows the card's own alert
// with the native detail instead of the shared one, and the next save clears it (AC3, AC4).
test.each([['on', false], ['off', true]] as const)('a refused login registration shows "could not be turned %s" in the card', async (verb, start) => {
  const h = await mountBackground({ initial: { launchAtLogin: start } });
  try {
    h.reject('login_item_failed: Permission denied (os error 13)');
    await h.press('launchAtLogin');
    expect(h.lines()).toEqual([...helpLines, { text: `Start Echo at login could not be turned ${verb}: Permission denied (os error 13)`, alert: true }]);
    expect(h.view.alert()).toBeNull();
    expect(h.view.settings().launchAtLogin).toBe(start);
    expect(h.switches('launchAtLogin').getAttribute('aria-checked')).toBe(String(start));
    expect(h.commands).toEqual([STATUS, UPDATE, STATUS]);
    h.reject(undefined);
    await h.press('launchAtLogin');
    expect(h.lines()).toEqual(helpLines);
    expect(h.switches('launchAtLogin').getAttribute('aria-checked')).toBe(String(!start));
  } finally { await h.harness.cleanup(); }
});

// Keep: the card alert reads as an error and wraps long native detail, while the mismatch
// line keeps the muted help style. Happy-dom resolves the cascade against the card's
// own paragraph rule; rendered colour still needs the running app.
test('the login alert uses the error tone and wraps while the mismatch line stays help text', async () => {
  const panel = fileURLToPath(new URL('../src/lib/ui/dashboard/panels/BackgroundPanel.svelte', import.meta.url));
  const css = compile(await Bun.file(panel).text(), { filename: panel, css: 'external' }).css!.code;
  const h = await mountBackground({ status: async () => ({ registered: true }) });
  try {
    h.reject('login_item_failed: Permission denied (os error 13)');
    await h.press('launchAtLogin');
    const style = h.harness.window.document.createElement('style');
    style.textContent = `:root { --tone-error-text: rgb(255, 0, 0); --echo-fg-3: rgb(0, 0, 255); }\n${css}`;
    h.harness.window.document.head.append(style);
    const looks = [...h.harness.target.querySelectorAll('section p')].slice(1).map((line) => {
      const computed = h.harness.window.getComputedStyle(line);
      return [line.textContent, line.getAttribute('role'), computed.color, computed.overflowWrap];
    });
    expect(looks).toEqual([
      ['Opens Echo when you sign in.', null, 'rgb(0, 0, 255)', ''],
      ['macOS still starts Echo at login. Turn the switch on and off again.', null, 'rgb(0, 0, 255)', ''],
      ['Start Echo at login could not be turned on: Permission denied (os error 13)', 'alert', 'rgb(255, 0, 0)', 'anywhere']
    ]);
  } finally { await h.harness.cleanup(); }
});

// Keep: the mismatch line appears only when the OS and the saved setting disagree, names
// the platform, and stays hidden when the status read fails (AC9).
test.each([
  ['macos', permissions(true), 'macOS'],
  ['windows', windowsPermissions, 'Windows']
] as const)('Background on %s shows a mismatch line only when the OS disagrees with the saved setting', async (_platform, native, os) => {
  const help = native === windowsPermissions ? 'Echo stays in the notification area. Quit from its icon.' : macHelp;
  for (const [saved, registered, line] of [
    [true, false, `Not registered with ${os}. Turn the switch off and on again.`],
    [false, true, `${os} still starts Echo at login. Turn the switch on and off again.`],
    [true, true, null],
    [false, false, null],
    [true, 'fails', null],
    [false, 'fails', null]
  ] as const) {
    const h = await mountBackground({ initial: { launchAtLogin: saved }, native,
      status: async () => { if (registered === 'fails') throw new Error('unavailable'); return { registered }; } });
    try {
      expect(h.lines().map((entry) => entry.text)).toEqual([help, 'Opens Echo when you sign in.', ...(line ? [line] : [])]);
      expect(h.lines().some((entry) => entry.alert)).toBe(false);
    } finally { await h.harness.cleanup(); }
  }
});

// Keep: turning the switch off and on re-reads status after each save, so the line clears,
// and the stale status never shows a wrong line while the re-read is pending (AC10).
test('turning Start Echo at login off and on clears the mismatch line once registration succeeds', async () => {
  const h = await mountBackground({ initial: { launchAtLogin: true }, status: async () => ({ registered: false }) });
  try {
    expect(h.lines().at(-1)!.text).toBe('Not registered with macOS. Turn the switch off and on again.');
    await h.press('launchAtLogin');
    expect(h.lines()).toEqual(helpLines);
    const postSaveRead = deferredStatus();
    h.setStatus(() => postSaveRead.promise);
    await h.press('launchAtLogin');
    expect(h.lines()).toEqual(helpLines);
    postSaveRead.resolve({ registered: true });
    await h.settle();
    expect(h.lines()).toEqual(helpLines);
    expect(h.commands).toEqual([STATUS, UPDATE, STATUS, UPDATE, STATUS]);
  } finally { await h.harness.cleanup(); }
});

// Keep: a status read older than the newest one issued, or resolving after the card
// unmounts, never changes the card (status ordering).
test('a delayed mount status read does not restore a mismatch after a save', async () => {
  const mountRead = deferredStatus();
  const h = await mountBackground({ status: () => mountRead.promise });
  try {
    h.setStatus(async () => ({ registered: true }));
    await h.press('launchAtLogin');
    expect(h.lines()).toEqual(helpLines);
    mountRead.resolve({ registered: false });
    await h.settle();
    expect(h.lines()).toEqual(helpLines);
  } finally { await h.harness.cleanup(); }
});

test('a status read resolving after the card unmounts changes nothing', async () => {
  const firstRead = deferredStatus();
  const h = await mountBackground({ initial: { launchAtLogin: true }, status: () => firstRead.promise });
  try {
    h.view.show(false); h.harness.flush();
    firstRead.resolve({ registered: false });
    await h.settle();
    h.setStatus(() => new Promise(() => {}));
    h.view.show(true); h.harness.flush();
    await h.settle();
    expect(h.lines()).toEqual(helpLines);
    expect(h.commands).toEqual([STATUS, STATUS]);
  } finally { await h.harness.cleanup(); }
});

test('an unavailable Linux chord names the input group, and Windows does not', () => {
  const linux = { ...windowsPermissions, platform: 'linux',
    microphone: { granted: true, status: 'not_required', message: 'Not required on this platform.' } } satisfies DesktopPermissions;
  const degraded = renderKeybinds(false, linux).replace(/<!--.*?-->/g, '');
  expect(degraded).toContain('Native shortcut unavailable. On Wayland, add your user to the input group and sign in again.');
  expect(degraded).toContain('Fallback: Ctrl+Shift+Space.');
  expect(renderKeybinds(true, linux)).not.toContain('input group');
  expect(renderKeybinds(false)).not.toContain('input group');
});

test('Settings explains AI Correction diagnostics with either path state, including save and probe failures', async () => {
  const h = await clientHarness(`<script>
    import SettingsPanel from '${sourcePath('src/lib/ui/dashboard/panels/SettingsPanel.svelte')}';
    import { provideDashboardContext } from '${sourcePath('src/lib/ui/dashboard/context.ts')}';
    import { setNativeDebugLoggingEnabled } from '${sourcePath('src/lib/runtime/debug-logging.ts')}';
    let { initial, save, native } = $props();
    let settings = $state(initial);
    provideDashboardContext({
      settings: () => settings, snapshot: () => ({}), setupRequired: () => false,
      permissions: () => native, permissionCheckState: () => 'ready', runtime: () => undefined,
      hotkeyDraft: () => settings.pushToTalkShortcut, setHotkeyDraft() {}, setActionError() {},
      async updateSettings(patch) {
        await save(patch);
        settings = { ...settings, ...patch };
        setNativeDebugLoggingEnabled(settings.debugLoggingEnabled);
        return settings;
      }
    });
  </script><SettingsPanel />`);
  try {
    let fail = true;
    (h.window as any).__TAURI_INTERNALS__ = { async invoke(command: string) {
      if (command === STATUS) return { registered: false };
      if (command === 'get_diagnostic_context' && fail) return { logFilePath: '/native/logs/Echo.log' };
      throw new Error('sensitive failure');
    } };
    const props = { initial: defaultSettings, native: windowsPermissions,
      save(patch: unknown) { if (fail) throw new Error('sensitive failure'); expect(Object.keys(patch as object)).toEqual(['debugLoggingEnabled']); } };
    const settle = async () => { for (let i = 0; i < 20; i++) await Promise.resolve(); h.settleEvents(); };
    const card = () => h.target.querySelector('section[aria-labelledby="settings-debug"]')!;
    const toggle = () => card().querySelector('button[role="switch"]') as unknown as HTMLButtonElement;
    function checkHelp() {
      const help = card().querySelector('#' + toggle().getAttribute('aria-describedby'))?.textContent;
      for (const phrase of ['Turn this on if AI Correction leaves text unchanged.', 'changed text', 'same text',
        'skipped', 'timed out', 'failed', 'cancelled', 'revoked', '14 days', '3 MiB', 'warnings', 'crashes',
        'audio', 'transcripts', 'edits', 'prompts', 'keys', 'clipboard contents', 'next launch']) {
        expect(help).toContain(phrase);
      }
      expect(help).not.toMatch(/reject|valid edit/i);
      expect(card().textContent).not.toContain('sensitive failure');
    }
    h.mount(props);
    await settle();
    expect(card().querySelector('code')?.textContent).toBe('/native/logs/Echo.log');
    checkHelp();
    toggle().click();
    await settle();
    expect(card().querySelector('[role="alert"]')?.textContent).toContain('Could not change');
    expect(toggle().getAttribute('aria-checked')).toBe('false');
    fail = false;
    toggle().click();
    await settle();
    expect(toggle().getAttribute('aria-checked')).toBe('true');
    expect(card().querySelector('[role="alert"]')?.textContent).toContain('Could not verify');
    checkHelp();
    toggle().click();
    await settle();
    expect(toggle().getAttribute('aria-checked')).toBe('false');
    expect(card().querySelector('[role="alert"]')).toBeNull();
    await h.unmount();
    h.mount(props);
    await settle();
    expect(card().textContent).toContain('Log path unavailable');
    checkHelp();
  } finally { await h.cleanup(); }
});

test('Voice isolation depends on native support independently of microphone consent', () => {
  const native = { ...permissions(false), voiceIsolationAvailable: true };
  const control = (html: string) => html.match(/<button[^>]*aria-label="Voice isolation"[^>]*>/)![0];
  expect(control(render({}, {}, native))).toContain('aria-disabled="false"');
  expect(control(render({}, {}, native, 'checking'))).toContain('aria-disabled="true"');
  const incomplete = render({}, {}, permissions(true));
  expect(incomplete).toContain('Could not check availability');
  expect(control(incomplete)).toContain('aria-disabled="true"');
  const unsupported = { ...windowsPermissions, voiceIsolationAvailable: false };
  const off = control(render({}, {}, unsupported));
  expect(off).toContain('aria-disabled="true"');
  expect(off).toContain('aria-checked="false"');
  const saved = render({ voiceIsolation: true }, {}, unsupported);
  expect(saved).toContain('Unavailable');
  expect(control(saved)).toContain('aria-disabled="false"');
  expect(control(saved)).toContain('aria-checked="true"');
});

test('Voice isolation keeps the saved switch separate from the current recording', async () => {
  const h = await clientHarness(`<script>
    import MicrophonePanel from '${sourcePath('src/lib/ui/dashboard/panels/MicrophonePanel.svelte')}';
    import { provideDashboardContext } from '${sourcePath('src/lib/ui/dashboard/context.ts')}';
    let { save } = $props();
    let settings = $state({ voiceIsolation: false }), revision = $state(7);
    let available = $state(true), snapshot = $state({ state: 'recording', voiceIsolationActive: false });
    let shown = $state(true);
    provideDashboardContext({
      runtime: () => undefined, settings: () => settings, settingsRevision: () => revision, snapshot: () => snapshot, permissionCheckState: () => 'ready',
      permissions: () => ({ platform: 'macos', voiceIsolationAvailable: available }),
      async updateSettings(patch, change) { await save(patch, change); revision++; return settings = { ...settings, ...patch }; }
    });
    export const view = {
      recording(active) { snapshot = { state: 'recording', voiceIsolationActive: active }; },
      end() { snapshot = { state: 'idle', voiceIsolationActive: false }; },
      unsupported() { available = false; },
      committed(value) { revision++; settings.voiceIsolation = value; },
      show(value) { shown = value; }
    };
  </script>{#if shown}<MicrophonePanel />{/if}`);
  try {
    const patches: unknown[] = [];
    let pending = Promise.withResolvers<void>();
    const revisions: unknown[] = [];
    const { view } = h.mount({ save(patch: unknown, change: unknown) {
      patches.push(patch);
      revisions.push(change);
      return pending.promise;
    } }) as {
      view: { recording(active: boolean): void; end(): void; unsupported(): void; committed(value: boolean): void; show(value: boolean): void }
    };
    const toggle = () => h.target.querySelector('button[role="switch"]') as import('happy-dom').HTMLButtonElement;
    const status = () => h.target.querySelector('#isolation-status[role="status"]')!.textContent;
    const settle = async () => { await Promise.resolve(); await Promise.resolve(); h.settleEvents(); };
    expect(toggle().getAttribute('aria-label')).toBe('Voice isolation');
    expect(toggle().getAttribute('aria-checked')).toBe('false');
    expect(h.target.textContent).toContain('Overlapping voices');
    expect(status()).toContain('Off');
    toggle().focus();
    toggle().click();
    h.settleEvents();
    expect(h.window.document.activeElement).toBe(toggle());
    expect(status()).toContain('Saving');
    expect(toggle().getAttribute('aria-checked')).toBe('false');
    view.show(false); h.flush(); view.show(true); h.flush();
    toggle().click();
    expect(patches).toEqual([{ voiceIsolation: true }]);
    pending.reject(new Error('private detail'));
    await settle();
    expect(status()).toContain('Could not save');
    expect(status()).toContain('Try again');
    expect(status()).not.toContain('private detail');
    expect(toggle().getAttribute('aria-checked')).toBe('false');
    view.committed(true); h.flush();
    expect(status()).not.toContain('Could not save');
    view.committed(false); h.flush();
    pending = Promise.withResolvers<void>();
    pending.resolve();
    toggle().click(); await settle();
    expect(toggle().getAttribute('aria-checked')).toBe('true');
    expect(status()).toContain('next recording');
    expect(status()).not.toContain('Active');
    view.recording(true); h.flush();
    expect(status()).toContain('Active');
    view.unsupported(); h.flush();
    expect(status()).toContain('Unavailable');
    expect(toggle().getAttribute('aria-disabled')).toBe('false');
    toggle().click(); await settle();
    expect(toggle().getAttribute('aria-checked')).toBe('false');
    expect(status()).toContain('Active');
    view.end(); h.flush();
    expect(status()).not.toContain('Active');
    expect(status()).toContain('Unavailable');
    expect(toggle().getAttribute('aria-disabled')).toBe('true');
    toggle().click();
    expect(patches).toEqual([{ voiceIsolation: true }, { voiceIsolation: true }, { voiceIsolation: false }]);
    expect(revisions).toEqual([{ revision: 7 }, { revision: 9 }, { revision: 10 }]);
  } finally { await h.cleanup(); }
});

// Exercise the desktop store's reload and rethrow on refusal, and the real Permissions > Re-check action.
async function mountMicrophone(saved: boolean, listInputs: () => Promise<unknown[]> = async () => []) {
  const h = await clientHarness(new URL('../src/lib/ui/dashboard/DashboardApp.svelte', import.meta.url));
  let current: { revision: number; settings: EchoSettings } = { revision: 7, settings: { ...defaultSettings, voiceIsolation: saved } };
  const lastError = saved ? runtimeErrorCode({
    code: 'voice_isolation_unavailable', phase: 'opening', stage: 'voice_isolation', retryable: true
  }) : undefined;
  const writes: unknown[] = [];
  const reads: PromiseWithResolvers<DesktopPermissions>[] = [];
  let id = 0;
  Object.assign(h.window, {
    __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener() {} },
    __TAURI_INTERNALS__: {
      metadata: { currentWindow: { label: 'dashboard' } },
      transformCallback() { return ++id; }, unregisterCallback() {},
      async invoke(command: string, args: { patch: Partial<EchoSettings> }) {
        switch (command) {
          case 'plugin:event|listen': return ++id;
          case 'plugin:event|unlisten': return;
          case 'plugin:window|is_maximized': return false;
          case 'get_desktop_runtime_snapshot': return { sequence: 1, snapshot: { mode: 'desktop', state: 'idle', lastError } };
          case 'get_persisted_settings': return current;
          case 'list_persisted_history': return { revision: 1, records: [], totalCount: 0 };
          case 'provider_api_key_presence': return {};
          case 'get_diagnostic_context': return { logFilePath: 'fixture' };
          case 'get_launch_at_login_status': return { registered: false };
          case 'get_fn_key_preference': return { supported: false };
          case 'list_microphone_inputs': return listInputs();
          case 'get_desktop_permissions': {
            const read = Promise.withResolvers<DesktopPermissions>();
            reads.push(read);
            return read.promise;
          }
          case 'update_persisted_settings': {
            writes.push(args);
            if (args.patch.voiceIsolation) throw 'voice_isolation_unavailable';
            const previous = current;
            current = { revision: previous.revision + 1, settings: { ...previous.settings, ...args.patch } };
            return { previous, current, changedFields: Object.keys(args.patch), cleanupStatus: 'complete' };
          }
          default: throw new Error('Unavailable in fixture');
        }
      }
    }
  });
  async function settle() {
    h.settleEvents();
    for (let i = 0; i < 60; i++) await Promise.resolve();
    h.flush();
  }
  h.mount({ initialState: { tab: 'settings' } });
  await settle();
  const toggle = h.target.querySelector<import('happy-dom').HTMLButtonElement>('[role="switch"][aria-label="Voice isolation"]')!;
  const recheck = h.target.querySelector<import('happy-dom').HTMLButtonElement>('[aria-labelledby="settings-permissions"] button')!;
  const status = () => h.target.querySelector('#isolation-status[role="status"]')!.textContent;
  return { ...h, toggle, recheck, status, settle, writes, reads };
}

test('Voice isolation reports a failed recording and still allows opt-out if a permission read fails', async () => {
  const h = await mountMicrophone(true);
  try {
    expect(h.toggle.getAttribute('aria-describedby')).toContain('isolation-status');
    expect(h.status()).toContain('Checking availability');
    h.reads[0].resolve({ ...permissions(true), voiceIsolationAvailable: true });
    await h.settle();
    expect(h.status()).toContain('Unavailable for the last recording');
    expect(h.toggle.getAttribute('aria-checked')).toBe('true');
    h.recheck.click(); await h.settle();
    h.reads[1].reject(new Error('private detail'));
    await h.settle();
    expect(h.status()).toMatch(/could not check availability.*Re-check.*Permissions/i);
    expect(h.status()).not.toMatch(/Apple silicon|private detail/);
    expect(h.toggle.getAttribute('aria-disabled')).toBe('false');
    h.toggle.click(); await h.settle();
    expect(h.writes).toEqual([{ expectedRevision: 7, patch: { voiceIsolation: false } }]);
    expect(h.toggle.getAttribute('aria-checked')).toBe('false');
    expect(h.toggle.getAttribute('aria-disabled')).toBe('true');
    expect(h.status()).toMatch(/could not check availability.*Re-check.*Permissions/i);
    expect(h.status()).not.toContain('Apple silicon');
    h.recheck.click(); await h.settle();
    h.reads[2].resolve({ ...permissions(true), voiceIsolationAvailable: true });
    await h.settle();
    expect(h.status()).toBe('Off');
    expect(h.toggle.getAttribute('aria-disabled')).toBe('false');
    expect(h.target.textContent).not.toContain('Permission check failed');
  } finally { await h.cleanup(); }
});

test('Voice isolation refreshes support after a native refusal without suggesting an unavailable retry', async () => {
  const h = await mountMicrophone(false);
  try {
    expect(h.toggle.getAttribute('aria-disabled')).toBe('true');
    h.reads[0].resolve({ ...permissions(true), voiceIsolationAvailable: true });
    await h.settle();
    h.toggle.click(); await h.settle();
    expect(h.reads).toHaveLength(2);
    expect(h.status()).toContain('Checking availability');
    expect(h.status()).not.toContain('Try again');
    expect(h.toggle.getAttribute('aria-disabled')).toBe('true');
    h.reads[1].resolve({ ...permissions(true), voiceIsolationAvailable: false });
    await h.settle();
    expect(h.status()).toContain('Unavailable');
    expect(h.status()).not.toContain('Try again');
    expect(h.toggle.getAttribute('aria-checked')).toBe('false');
    expect(h.toggle.getAttribute('aria-disabled')).toBe('true');
    h.toggle.click(); await h.settle();
    expect(h.writes).toEqual([{ expectedRevision: 7, patch: { voiceIsolation: true } }]);
  } finally { await h.cleanup(); }
});

test('the intact microphone picker coalesces reads, keeps the missing choice and resets on a failed scan', async () => {
  const reads: PromiseWithResolvers<unknown[]>[] = [];
  const h = await mountMicrophone(false, () => {
    const read = Promise.withResolvers<unknown[]>();
    reads.push(read);
    return read.promise;
  });
  try {
    const select = h.target.querySelector<import('happy-dom').HTMLSelectElement>('#microphone-input')!;
    const refresh = h.target.querySelector<import('happy-dom').HTMLButtonElement>('[aria-label="Refresh microphones"]')!;
    const status = () => h.target.querySelector('#microphone-status')!.textContent;
    const choose = async (value: string) => {
      select.value = value;
      select.dispatchEvent(new h.window.Event('change', { bubbles: true }));
      await h.settle();
    };
    expect(h.target.querySelector('label[for="microphone-input"]')?.textContent).toBe('Input');
    expect(status()).toContain('Checking');
    refresh.click();
    h.window.dispatchEvent(new h.window.Event('focus'));
    expect(reads).toHaveLength(1);
    const id = 'a'.repeat(64);
    const inputs = [{ id, label: 'Desk', selectable: true }, { id: null, label: 'Desk (2)', selectable: false }];
    reads[0].resolve(inputs);
    await h.settle();
    expect(select.options[0].textContent).toContain('System default');
    expect(select.options[2].disabled).toBe(true);
    select.focus();
    await choose(id);
    expect(h.window.document.activeElement).toBe(select);
    expect(select.value).toBe(id);
    expect(h.writes).toEqual([{ expectedRevision: 7, patch: { microphoneInput: id } }]);
    const beforeFocus = status();
    h.window.dispatchEvent(new h.window.Event('focus'));
    await h.settle();
    expect(status()).toBe(beforeFocus);
    expect(select.options[1].disabled).toBe(false);
    reads[1].resolve([]);
    await h.settle();
    expect(status()).toContain('system default');
    expect(select.value).toBe(id);
    refresh.click();
    await h.settle();
    expect(status()).toContain('Checking');
    reads[2].resolve(inputs);
    await h.settle();
    expect(select.value).toBe(id);
    expect(status()).toContain('next recording');
    refresh.click();
    await h.settle();
    reads[3].reject(new Error('private detail'));
    await h.settle();
    expect(status()).toContain('Refresh');
    expect(status()).not.toContain('private detail');
    const failure = status();
    h.window.dispatchEvent(new h.window.Event('focus'));
    await h.settle();
    expect(status()).toBe(failure);
    refresh.click();
    await h.settle();
    expect(status()).toContain('Checking');
    expect(reads).toHaveLength(5);
    reads[4].reject(new Error());
    await h.settle();
    expect(status()).toBe(failure);
    await choose('');
    expect(h.writes[1]).toEqual({ expectedRevision: 8, patch: { microphoneInput: null } });
    refresh.click();
    await h.settle();
    reads[5].resolve([]);
    await h.settle();
    expect(status()).toContain('No microphones');
    expect(h.writes).toHaveLength(2);
  } finally { await h.cleanup(); }
});

test('reopening Settings ignores an older microphone list that resolves last', async () => {
  const stale = Promise.withResolvers<unknown[]>();
  let reads = 0;
  const h = await mountMicrophone(false, () => ++reads === 1 ? stale.promise :
    Promise.resolve([{ label: 'Current input', id: 'c'.repeat(64), selectable: true }]));
  try {
    for (const tab of ['History', 'Settings']) {
      h.target.querySelector<import('happy-dom').HTMLButtonElement>(`nav button[aria-label="${tab}"]`)!.click();
      await h.settle();
    }
    expect(reads).toBe(2);
    stale.resolve([{ label: 'Old input', id: 'b'.repeat(64), selectable: true }]);
    await h.settle();
    const select = h.target.querySelector('#microphone-input')!;
    expect(select.textContent).toContain('Current input');
    expect(select.textContent).not.toContain('Old input');
  } finally { await h.cleanup(); }
});

test('recording sounds work with no inventory or isolation and save only committed volume changes', async () => {
  const h = await mountMicrophone(false, async () => { throw new Error(); });
  try {
    h.reads[0].resolve({ ...permissions(false), voiceIsolationAvailable: false });
    await h.settle();
    const toggle = h.target.querySelector<import('happy-dom').HTMLButtonElement>('[aria-label="Recording sounds"]')!;
    const slider = h.target.querySelector<import('happy-dom').HTMLInputElement>('#recording-volume')!;
    expect(toggle.getAttribute('aria-checked')).toBe('false');
    expect(slider.disabled).toBe(true);
    expect(slider.getAttribute('aria-valuetext')).toBe('50%');
    toggle.click();
    await h.settle();
    expect(slider.disabled).toBe(false);
    slider.focus();
    slider.value = '0';
    slider.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    await h.settle();
    expect(slider.getAttribute('aria-valuetext')).toBe('0%');
    expect(h.writes).toHaveLength(1);
    slider.dispatchEvent(new h.window.Event('change', { bubbles: true }));
    await h.settle();
    expect(h.window.document.activeElement).toBe(slider);
    toggle.click();
    await h.settle();
    expect(slider.disabled).toBe(true);
    expect(slider.value).toBe('0');
    expect(h.writes).toEqual([
      { expectedRevision: 7, patch: { recordingSounds: true } },
      { expectedRevision: 8, patch: { recordingSoundVolume: 0 } },
      { expectedRevision: 9, patch: { recordingSounds: false } }
    ]);
  } finally { await h.cleanup(); }
});

test('recording volume coalesces commits across remounts and discards stale changes on conflict', async () => {
  const h = await clientHarness(`<script>
    import MicrophonePanel from '${sourcePath('src/lib/ui/dashboard/panels/MicrophonePanel.svelte')}';
    import { provideDashboardContext } from '${sourcePath('src/lib/ui/dashboard/context.ts')}';
    let { save } = $props();
    let settings = $state({ voiceIsolation: false, recordingSounds: true, recordingSoundVolume: 50 });
    let revision = $state(1), shown = $state(true);
    provideDashboardContext({
      runtime: () => undefined, settings: () => settings, settingsRevision: () => revision,
      snapshot: () => ({ state: 'idle' }), permissionCheckState: () => 'unknown',
      async updateSettings(patch, change) {
        const reply = await save(patch, change);
        revision++;
        settings.recordingSoundVolume = reply.value;
        if (reply.failed) throw new Error('lost reply');
        return settings;
      }
    });
    export const show = value => shown = value;
  </script>{#if shown}<MicrophonePanel />{/if}`);
  try {
    const writes: unknown[] = [];
    const replies: PromiseWithResolvers<{ value: number; failed?: boolean }>[] = [];
    const { show } = h.mount({ save(patch: unknown, change: unknown) {
      writes.push([patch, change]);
      const reply = Promise.withResolvers<{ value: number; failed?: boolean }>();
      replies.push(reply);
      return reply.promise;
    } }) as { show: (value: boolean) => void };
    const slider = () => h.target.querySelector<import('happy-dom').HTMLInputElement>('#recording-volume')!;
    const remount = () => { show(false); h.flush(); show(true); h.flush(); };
    const commit = (value: string) => {
      expect(slider().disabled).toBe(false);
      slider().value = value;
      for (const type of ['input', 'change']) slider().dispatchEvent(new h.window.Event(type, { bubbles: true }));
      h.settleEvents();
    };
    const settle = async () => { await Promise.resolve(); await Promise.resolve(); h.settleEvents(); };
    slider().value = '75';
    slider().dispatchEvent(new h.window.Event('input', { bubbles: true }));
    h.settleEvents();
    remount();
    expect(slider().value).toBe('50');
    commit('51'); commit('52'); remount(); commit('53');
    expect(writes).toHaveLength(1);
    replies[0].resolve({ value: 51 }); await settle();
    expect(writes).toEqual([
      [{ recordingSoundVolume: 51 }, { revision: 1 }],
      [{ recordingSoundVolume: 53 }, { revision: 2 }]
    ]);
    commit('54');
    replies[1].resolve({ value: 10, failed: true }); await settle();
    remount();
    expect(writes).toHaveLength(2);
    expect(slider().value).toBe('10');
    expect(h.target.querySelector('#sound-status')?.textContent).toContain('Could not save');
    commit('100');
    replies[2].resolve({ value: 100, failed: true }); await settle();
    expect(slider().value).toBe('100');
    expect(h.target.querySelector('#sound-status')?.textContent).toBe('');
  } finally { await h.cleanup(); }
});
