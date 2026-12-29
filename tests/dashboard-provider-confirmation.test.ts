import { expect, test } from 'bun:test';
import type { HTMLButtonElement, HTMLDialogElement, HTMLInputElement, HTMLElement } from 'happy-dom';
import { clientHarness } from './helpers/mount-svelte';
import { nativeKeys } from './helpers/native-keys';
import { defaultSettings, keyAccount, type EchoSettings } from '../src/lib/core/settings';
import { createProviderCredentialsClient } from '../src/lib/runtime/desktop/provider-credentials-client';

// Keep: intact ProviderPanel interactions through an injected native client; browser and OS acceptance remains separate.
async function mount(platform: 'macos' | 'windows' | 'linux', stored: boolean) {
  const id = defaultSettings.providerId;
  const calls: string[] = [];
  const h = await clientHarness(`
    <script>
      import { provideDashboardContext, provideKeys } from './src/lib/ui/dashboard/context.ts';
      import { createKeyController, initialKeyState } from './src/lib/ui/dashboard/panels/key-controller.ts';
      import ProviderPanel from './src/lib/ui/dashboard/panels/ProviderPanel.svelte';
      let { context, client } = $props();
      provideDashboardContext(context);
      const keyState = $state(initialKeyState());
      provideKeys(createKeyController(context, keyState, client));
    </script>
    <ProviderPanel />
  `);
  let settings: EchoSettings = { ...defaultSettings, providerKeySaved: { [id]: stored } };
  const native = nativeKeys({
    items: stored ? { groq: 'saved-key' } : {}, settings: () => settings,
    commit(patch) { settings = { ...settings, ...patch }; }, emit() {}
  });
  const client = createProviderCredentialsClient({
    async invoke<T>(command: string, args?: Record<string, unknown>) {
      if (command !== 'get_provider_credentials') calls.push(command.replace('_provider_credential', ''));
      return await native.invoke(command, args) as T;
    },
    listen: async () => () => {}
  });
  const context = {
    settings: () => settings, snapshot: () => ({ state: 'idle' }), permissions: () => ({ platform }),
    providerKeyPresence: () => ({ [id]: settings.providerKeySaved?.[keyAccount(id)] === true }), setActionError() {},
    async updateSettings() { calls.push('settings'); },
    async refreshProviderKeyPresence() { calls.push('refresh'); },
    runtime: () => ({ async probeProviderKey() { calls.push('probe'); }, async findProviderApiKey() { calls.push('find'); } })
  };
  const settle = async () => { for (let n = 0; n < 40; n++) { await Promise.resolve(); h.flush(); } };
  h.mount({ context, client });
  await settle();
  return {
    h, calls, native, settle,
    key: h.target.querySelector<HTMLInputElement>('#provider-key')!,
    dialog: () => h.target.querySelector<HTMLDialogElement>('dialog[open]'),
    async type(value: string) {
      const field = h.target.querySelector<HTMLInputElement>('#provider-key')!;
      field.value = value;
      field.dispatchEvent(new h.window.Event('input', { bubbles: true }));
      await settle();
    },
    button: (text: string, root: HTMLElement = h.target) => [...root.querySelectorAll<HTMLButtonElement>('button')].find((b) => b.textContent?.trim() === text)!,
    async press(text: string, root: HTMLElement = h.target) {
      const node = [...root.querySelectorAll<HTMLButtonElement>('button')].find((b) => b.textContent?.trim() === text)!;
      node.focus(); node.click(); await settle();
    }
  };
}

for (const [platform, store, description] of [
  ['macos', 'Keychain', 'macOS Keychain'], ['windows', 'Credential Manager', 'Windows Credential Manager'],
  ['linux', 'system keyring', 'your system keyring (GNOME Keyring or KWallet)']
] as const) {
  test(`${platform} explains storage before saving, traps focus and restores the cancelled draft`, async () => {
    const m = await mount(platform, false);
    const { h, calls, key, button } = m;
    try {
      await m.type('synthetic-input');
      await m.press('Save key');
      const dialog = m.dialog()!;
      expect(dialog).toBeTruthy();
      expect(calls).toEqual([]);
      const heading = dialog.querySelector('h3')!;
      expect(dialog.getAttribute('aria-labelledby')).toBe(heading.id);
      expect(heading.textContent).toBe('Save Groq key');
      expect(dialog.textContent).toContain(`Echo will save your key in ${description} on this device.`);
      // Echo also reads keys to find, compare, replace, remove and allow them.
      expect(dialog.textContent).not.toContain('only to call');
      expect(dialog.textContent?.includes('macOS may ask you to allow Echo access')).toBe(platform === 'macos');
      // Saving is offline, so its question promises no request.
      expect(dialog.textContent).not.toMatch(/audio|charges/);
      const cancel = button('Cancel', dialog);
      const save = button(`Save to ${store}`, dialog);
      expect(h.window.document.activeElement).toBe(cancel);
      for (const [shiftKey, expected] of [[true, save], [false, cancel], [false, save], [false, cancel]] as const) {
        dialog.dispatchEvent(new h.window.KeyboardEvent('keydown', { key: 'Tab', shiftKey, bubbles: true, cancelable: true }));
        expect(h.window.document.activeElement).toBe(expected);
      }
      dialog.dispatchEvent(new h.window.Event('cancel', { cancelable: true })); await m.settle();
      expect(m.dialog()).toBeNull();
      expect(calls).toEqual([]);
      expect(key.value).toBe('synthetic-input');
      expect(h.window.document.activeElement).toBe(key);
      await m.press('Save key');
      await m.press('Cancel', m.dialog()!);
      expect(calls).toEqual([]);
      expect(key.value).toBe('synthetic-input');
      await m.press('Save key');
      const confirm = button(`Save to ${store}`, m.dialog()!);
      confirm.click(); confirm.click(); await m.settle();
      expect(calls.filter((call) => call !== 'refresh')).toEqual(['inspect', 'save']);
      expect(m.native.store.get('groq')).toBe('synthetic-input');
      expect(key.value).toBe('');
    } finally { await h.cleanup(); }
  });

  test(`${platform} names the store before it replaces or removes a key, and Cancel is the first answer`, async () => {
    const m = await mount(platform, true);
    try {
      await m.type('synthetic-input');
      for (const [open, heading, confirm, sentence] of [
        ['Replace key', 'Replace Groq key', 'Replace saved key', `Replace the saved Groq key in ${store}? Echo can’t restore the old key.`],
        ['Remove key', 'Remove Groq key', 'Remove saved key', `Remove the saved Groq key from ${store}? You can’t undo this.`]
      ]) {
        await m.press(open);
        const dialog = m.dialog()!;
        expect(dialog.querySelector('h3')!.textContent).toBe(heading);
        expect(dialog.textContent).toContain(sentence);
        for (const other of ['Keychain', 'Credential Manager', 'system keyring']) if (other !== store) expect(dialog.textContent).not.toContain(other);
        expect([...dialog.querySelectorAll('button')].map(node => node.textContent.trim())).toEqual(['Cancel', confirm]);
        expect(m.h.window.document.activeElement?.textContent).toBe('Cancel');
        await m.press('Cancel', dialog);
        expect(m.dialog()).toBeNull();
      }
      expect(m.calls).toEqual([]);
      expect(m.native.store.get('groq')).toBe('saved-key');
    } finally { await m.h.cleanup(); }
  });
}

// Keep: an existing saved key probes without opening consent or writing an empty draft.
test('an empty draft and saved key probes without a save dialog', async () => {
  const m = await mount('macos', true);
  try {
    expect(m.button('Replace key').disabled).toBeTrue();
    await m.press('Check key');
    expect(m.dialog()).toBeNull();
    expect(m.calls.filter(call => call !== 'refresh')).toEqual(['probe']);
    expect(m.key.value).toBe('');
    expect(m.native.store.get('groq')).toBe('saved-key');
  } finally { await m.h.cleanup(); }
});
