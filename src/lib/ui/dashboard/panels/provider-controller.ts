import { keyAccount, providerOptions, savedKey, type ProviderId } from '#lib/core/settings.ts';
import type { EchoRuntime, EchoSnapshot, ProviderKeySearchOutcome } from '#lib/core/types.ts';
import type { DashboardContext } from '../context';
import { credentialStoreName, desktopPlatform } from './permissions-controller';
import { chooseAnotherModel, operationFor, recording, selectionLocked, saveDestination, type ProviderOperation } from './provider-selection';

export type ProviderState = {
  operation: ProviderOperation;
  messages: Partial<Record<ProviderId, string>>;
  resultTones: Partial<Record<ProviderId, 'success' | 'error'>>;
  removalProvider: ProviderId | null;
  pendingSave?: { id: ProviderId; draft: string } | null;
};
type ProviderContext = Pick<DashboardContext, 'settings' | 'apiKeyDrafts'
  | 'providerKeyPresence' | 'setActionError' | 'setApiKeyDraft' | 'updateSettings' | 'refreshProviderKeyPresence'> & {
  runtime: () => Pick<EchoRuntime, 'setProviderApiKey' | 'deleteProviderApiKey' | 'findProviderApiKey' | 'probeProviderKey'> | undefined;
  snapshot: () => Pick<EchoSnapshot, 'state'>;
} & Partial<Pick<DashboardContext, 'permissions'>>;
type ProviderEffects = {
  editor?: () => ProviderId;
  tick: () => Promise<void>;
  dialog: () => Pick<HTMLDialogElement, 'showModal' | 'close'> | null | undefined;
  saveDialog?: () => Pick<HTMLDialogElement, 'showModal' | 'close'> | null | undefined;
  activeElement: () => Element | null;
  focusKey: () => void;
  focusCheck?: () => void;
  focusFind?: () => void;
};
type ResultTone = ProviderState['resultTones'][ProviderId];

export function keySaved(ctx: Pick<DashboardContext, 'settings' | 'providerKeyPresence'>, id: ProviderId) {
  return ctx.settings().transcriptionSource === 'local'
    ? savedKey(ctx.settings(), id) : ctx.providerKeyPresence()[id] === true;
}

export function sharesKey(id: ProviderId) {
  return providerOptions.some((other) => other.id !== id && keyAccount(other.id) === keyAccount(id));
}

/**
 * The one rule for which Hosted models Setup, Transcription and its count show: every current
 * model, the saved destination, and an older model whose own key is saved. An older model that
 * shares its key stays hidden unless selected, because the current model manages that key.
 */
export function visibleProviders(ctx: Pick<DashboardContext, 'settings' | 'providerKeyPresence'>) {
  return providerOptions.filter(({ id, older }) => !older || id === ctx.settings().providerId
    || (!sharesKey(id) && keySaved(ctx, id)));
}

export function keyInvalid(ctx: Pick<DashboardContext, 'settings'>, id: ProviderId) {
  return ctx.settings().providerKeyStatuses?.[keyAccount(id)] === 'invalid';
}

/** Call before the DOM updates. When `card` leaves the list with the focus, focus moves to `fallback`. */
export async function keepCardFocus(card: Element | null | undefined, tick: () => Promise<void>, fallback: () => HTMLElement | null) {
  if (!card) return;
  await tick();
  if (!card.isConnected && document.activeElement === document.body) fallback()?.focus();
}

export function createProviderController(ctx: ProviderContext, state: ProviderState, effects: ProviderEffects) {
  state.operation = operationFor(ctx, state.operation);
  const editor = effects.editor ?? (() => ctx.settings().providerId);
  let removalDraft: string | undefined;
  let active = true;

  function providerLocked() {
    return selectionLocked(ctx, state.operation);
  }

  function configured(id: ProviderId) {
    // Native presence reports metadata without opening the credential store.
    return keySaved(ctx, id);
  }

  function removable(id: ProviderId) {
    return configured(id);
  }

  function warning(id: ProviderId) {
    return keyInvalid(ctx, id);
  }

  async function selectProvider(id: ProviderId) {
    if (!active || providerLocked() || id === ctx.settings().providerId) return;
    const error = await saveDestination(ctx, state.operation, { providerId: id });
    if (active && error) ctx.setActionError(error);
  }

  function trapDialogFocus(event: KeyboardEvent) {
    if (event.key !== 'Tab') return;
    const controls = [...(event.currentTarget as HTMLDialogElement).querySelectorAll<HTMLButtonElement>('button:not(:disabled)')];
    const index = controls.indexOf(effects.activeElement() as HTMLButtonElement);
    const next = (index + (event.shiftKey ? -1 : 1) + controls.length) % controls.length;
    event.preventDefault();
    controls[next]?.focus();
  }

  function requestRemoveKey(id: ProviderId) {
    if (!active || editor() !== id || providerLocked() || !removable(id)) return;
    removalDraft = ctx.apiKeyDrafts()[id];
    state.removalProvider = id;
    state.operation.busy = true;
    effects.dialog()?.showModal();
  }

  function removalCurrent() {
    const id = state.removalProvider;
    return active && !!id && editor() === id && removable(id)
      && ctx.apiKeyDrafts()[id] === removalDraft && !recording(ctx);
  }

  function invalidateRemoval() {
    if (!state.removalProvider) return;
    state.removalProvider = null;
    removalDraft = undefined;
    state.operation.busy = false;
    effects.dialog()?.close();
  }

  async function removeProviderKey() {
    const id = state.removalProvider;
    if (!id || !removalCurrent()) { invalidateRemoval(); return; }
    // Consent has been consumed. Only this operation can now release the lock.
    state.removalProvider = null;
    const draft = removalDraft;
    removalDraft = undefined;
    let removed = false;
    let message = '';
    try {
      const runtime = ctx.runtime();
      if (!runtime) throw new Error('Runtime unavailable');
      await runtime.deleteProviderApiKey(id);
      removed = true;
      if (editor() === id && ctx.apiKeyDrafts()[id] === draft) ctx.setApiKeyDraft(id, '');
      await ctx.updateSettings({ providerKeyStatuses: { [keyAccount(id)]: 'unchecked' } });
    } catch {
      message = removed ? 'Key removed. Check its saved status again.' : 'Key could not be removed. Try again.';
    } finally {
      await ctx.refreshProviderKeyPresence().catch(() => {
        if (removed) message = 'Key removed. Check its saved status again.';
      });
      state.operation.busy = false;
      if (active && editor() === id) {
        state.messages[id] = message;
        if (message) state.resultTones[id] = 'error';
        else delete state.resultTones[id];
      }
      if (active) effects.dialog()?.close();
    }
  }

  function credentialStore() {
    return credentialStoreName(desktopPlatform(ctx.permissions?.()));
  }

  function searchResult(outcome: ProviderKeySearchOutcome | 'failed', label: string): [string, ResultTone?] {
    const store = credentialStore();
    switch (outcome) {
      case 'found': return [`Found your saved ${label} key. Select Check key to test it.`, 'success'];
      case 'not_found': return [`No saved ${label} key in ${store}. Paste your key and select Check key.`];
      case 'invalid': return [`The saved ${label} key in ${store} can't be used. Paste your key and select Check key.`, 'error'];
      case 'unavailable': return [store === 'Credential Manager'
        ? 'Credential Manager could not be read. Try again.'
        : store === 'system keyring'
          ? 'The system keyring could not be read. Make sure GNOME Keyring or KWallet is running and unlocked, then try again.'
          : 'Keychain access was denied or unavailable. Select Find saved key again and choose Allow.', 'error'];
      case 'already_saved': return [''];
      case 'save_failed': return ['Key found, but Echo could not save that. Try again.', 'error'];
      default: return ['Saved key search failed. Try again.', 'error'];
    }
  }

  // Reads the OS store only on this explicit request; the key itself never reaches the renderer.
  async function findSavedKey(id: ProviderId) {
    if (providerLocked() || !active || editor() !== id || configured(id)) return;
    state.operation.busy = true;
    state.operation.finding = id;
    const label = providerOptions.find((p) => p.id === id)!.label;
    const draft = ctx.apiKeyDrafts()[id];
    const selected = () => editor() === id && ctx.apiKeyDrafts()[id] === draft;
    const current = () => active && selected();
    state.messages[id] = `Looking in ${credentialStore()}`;
    delete state.resultTones[id];
    let outcome: ProviderKeySearchOutcome | 'failed' = 'failed';
    try {
      try {
        const runtime = ctx.runtime();
        if (runtime) outcome = await runtime.findProviderApiKey(id);
      } catch { /* Any rejection means no result exists; it never claims a key was found. */ }
      // The marker is already committed after `found`; follow-up failures cannot change that result.
      if (outcome === 'found' && selected()) {
        await ctx.updateSettings({ providerKeyStatuses: { [keyAccount(id)]: 'unchecked' } }).catch(() => undefined);
      }
      if (outcome === 'found' || outcome === 'already_saved' || outcome === 'failed') {
        await ctx.refreshProviderKeyPresence().catch(() => undefined);
      }
    } finally {
      state.operation.finding = null;
      state.operation.busy = false;
    }
    const [message, tone] = current() ? searchResult(outcome, label) : [''];
    state.messages[id] = message;
    if (tone) state.resultTones[id] = tone;
    else delete state.resultTones[id];
    if (!current()) return;
    await effects.tick();
    if (!current()) return;
    // Find saved key unmounts once presence reports the key, so focus moves to the next action.
    if (configured(id)) effects.focusCheck?.();
    else effects.focusFind?.();
  }

  async function closeRemovalDialog() {
    if (state.removalProvider) {
      state.removalProvider = null;
      removalDraft = undefined;
      state.operation.busy = false;
    }
    await effects.tick();
    if (active && !providerLocked()) effects.focusKey();
  }

  function pendingCurrent() {
    const pending = state.pendingSave;
    return active && !!pending && editor() === pending.id && !recording(ctx)
      && ctx.apiKeyDrafts()[pending.id] === pending.draft;
  }

  function invalidatePendingSave() {
    if (!state.pendingSave) return;
    state.pendingSave = null;
    state.operation.busy = false;
    effects.saveDialog?.()?.close();
  }

  async function cancelSave() {
    if (!state.pendingSave) return;
    invalidatePendingSave();
    await effects.tick();
    if (active) effects.focusKey();
  }

  async function confirmSave() {
    const pending = state.pendingSave;
    if (!pendingCurrent() || !pending) { invalidatePendingSave(); return; }
    state.pendingSave = null;
    effects.saveDialog?.()?.close();
    await runVerification(pending.id);
  }

  async function verifyProvider(id: ProviderId) {
    if (providerLocked() || !active || editor() !== id) return;
    const draft = ctx.apiKeyDrafts()[id];
    if (draft.trim()) {
      state.pendingSave = { id, draft };
      state.operation.busy = true;
      effects.saveDialog?.()?.showModal();
      return;
    }
    if (!configured(id)) {
      state.messages[id] = 'Paste a key or choose Find saved key.';
      state.resultTones[id] = 'error';
      return;
    }
    await runVerification(id);
  }

  async function runVerification(id: ProviderId) {
    state.operation.busy = true;
    state.operation.checking = id;
    const selected = providerOptions.find((p) => p.id === id)!;
    let expectedDraft = ctx.apiKeyDrafts()[id];
    const current = () => editor() === id
      && ctx.apiKeyDrafts()[id] === expectedDraft;
    state.messages[id] = `Checking key with ${selected.label}`;
    delete state.resultTones[id];
    try {
      const runtime = ctx.runtime();
      if (!runtime) throw new Error('Runtime unavailable');
      const draft = expectedDraft.trim();
      if (draft) {
        await runtime.setProviderApiKey(id, draft);
        if (!current()) {
          await ctx.refreshProviderKeyPresence().catch(() => undefined);
          return;
        }
        ctx.setApiKeyDraft(id, '');
        expectedDraft = '';
      }
      if (draft) await ctx.updateSettings({ providerKeyStatuses: { [keyAccount(id)]: 'unchecked' } });
      if (!current()) return;
      await runtime.probeProviderKey({ providerId: id });
      if (!current()) return;
      await ctx.updateSettings({ providerKeyStatuses: { [keyAccount(id)]: 'valid' } });
      if (!current()) return;
      await ctx.refreshProviderKeyPresence().catch(() => undefined);
      if (!current()) return;
      if (!active) return;
      state.messages[id] = `Key works, checked at ${new Date().toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })}`;
      state.resultTones[id] = 'success';
    } catch (error: unknown) {
      if (!current()) return;
      const code = error && typeof error === 'object' && 'code' in error ? error.code : undefined;
      const credentialError = ['missing_provider_key', 'credential_unavailable', 'provider_credential_rejected'].includes(String(code));
      if (credentialError) {
        try { await ctx.updateSettings({ providerKeyStatuses: { [keyAccount(id)]: 'invalid' } }); }
        catch { /* Keep retry available when the warning cannot be persisted. */ }
      }
      if (!current()) return;
      await ctx.refreshProviderKeyPresence().catch(() => undefined);
      if (!current()) return;
      if (!active) return;
      state.resultTones[id] = 'error';
      state.messages[id] = credentialError ? 'Key unavailable or rejected. Update it and try again.'
        : `Key check failed. Try again.${code === 'provider_failed' ? ` ${chooseAnotherModel}` : ''}`;
    } finally {
      if (!active || !current()) {
        state.messages[id] = '';
        delete state.resultTones[id];
      }
      state.operation.checking = null;
      state.operation.busy = false;
      if (active && current()) {
        await effects.tick();
        if (active && current() && !providerLocked()) effects.focusCheck?.();
      }
    }
  }
  return {
    providerLocked, configured, removable, warning, selectProvider,
    trapDialogFocus, requestRemoveKey, removeProviderKey, closeRemovalDialog, verifyProvider,
    confirmSave, cancelSave, pendingCurrent, invalidatePendingSave, findSavedKey,
    removalCurrent, invalidateRemoval,
    dispose() { active = false; invalidatePendingSave(); invalidateRemoval(); }
  };
}
