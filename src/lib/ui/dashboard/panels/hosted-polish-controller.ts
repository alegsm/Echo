import type { HostedModelId, PolishClient, PolishEnvelope } from '#lib/runtime/desktop/polish-client.ts';
import { companyName } from '#lib/core/settings.ts';
import type { KeyController } from './key-controller';
import { hostedId, hostedProviders } from './polish-catalog';
import type { PolishState } from './polish-controller';

type HostedState = {
  /** What the user allowed, as the proof of everything the disclosure said. Use needs the same proof. */
  allowed: string | null;
  pending: boolean;
  error: string | null;
  stopping: string | null;
  stopError: boolean;
};

export function initialHostedState(): HostedState {
  return { allowed: null, pending: false, error: null, stopping: null, stopError: false };
}

/** Permission to use one hosted model for this session. The key controller owns its key. */
export function createHostedController(page: PolishState, keys: KeyController, models: PolishClient,
  locked: () => boolean, visible: () => boolean, acceptStatus: (status: PolishEnvelope) => void,
  refresh: () => void, canActivate: () => boolean) {
  const state = page.hosted;
  let disposed = false;
  let lifetime = 0;

  function row() {
    const id = hostedId(page.inspected);
    return id ? keys.entry(hostedProviders[id]) : undefined;
  }

  // Saving a key never gives permission. It only makes the model available to allow.
  function usable(id: HostedModelId) {
    const use = { kind: 'correction', id } as const;
    return keys.saved(use) && keys.chosen(use) && keys.access(use) !== 'denied'
      && !['loading', 'missing', 'invalid'].includes(keys.keyState(use));
  }

  function reset() {
    lifetime++;
    state.allowed = state.error = null;
  }

  const busy = () => state.pending || keys.busy();
  const blocked = () => locked() || state.pending || keys.locked() || keys.state.reading || keys.state.unavailable
    || !page.status || page.localError === 'unreachable' || page.reading || !!page.localPending
    || !!page.status.operationId || !!state.stopping;
  // Buttons carry the proof from render time, even before Svelte flushes a newer snapshot.
  const proof = () => [page.inspected, page.status?.generation, row()?.generation, keys.state.snapshot?.groqItem,
    page.editor.version].join('/');
  const allowed = () => state.allowed === proof();
  const current = (token?: string) => token === proof() && !blocked() && canActivate() && !page.status?.activeModelId;

  async function allow(token?: string) {
    const id = hostedId(page.inspected);
    const known = row();
    if (!id || !known || !current(token) || !usable(id)) return;
    reset();
    const owner = lifetime;
    const { provider } = known;
    const found = known.presence === 'saved' ? known : await keys.inspect(provider);
    if (disposed || owner !== lifetime || !found) return;
    if (typeof found === 'string') state.error = found;
    else if (found.presence === 'missing') state.error = `Echo found no ${companyName(provider)} key. Add one before you allow access.`;
    else if (found.presence === 'invalid') state.error = `The saved ${companyName(provider)} key can’t be used. Replace it before you allow access.`;
    else if (!locked() && usable(id)) state.allowed = proof();
  }

  async function activate(token?: string) {
    const id = hostedId(page.inspected);
    const known = row();
    const status = page.status;
    if (!id || !known || !status || !current(token) || !allowed() || !usable(id)) return;
    reset();
    const owner = lifetime;
    state.pending = true;
    try {
      acceptStatus(await models.useHosted(id, known.provider, status.generation, known.generation));
    } catch {
      if (!disposed && owner === lifetime && page.status?.generation === status.generation) {
        state.error = 'Couldn’t activate AI Correction. Check the key and model status, then allow access again.';
        refresh();
      }
    } finally {
      if (!disposed) state.pending = false;
    }
  }

  async function stop(action: 'off' | 'revoke', generation?: string, grantId?: string) {
    const grant = page.status?.hosted;
    if (disposed || !visible() || state.stopping || !grant || grant.grantId !== grantId
      || !generation || generation !== page.status?.generation || (action === 'off' && !grant.active)) return;
    state.stopping = grantId;
    state.stopError = false;
    try {
      acceptStatus(await (action === 'off' ? models.off(generation) : models.revoke(generation, grantId)));
    } catch {
      if (!disposed && page.status?.hosted?.grantId === grantId) {
        state.stopError = true;
        refresh();
      }
    } finally {
      if (!disposed) state.stopping = null;
    }
  }

  return {
    state, usable, busy, blocked, proof, allowed, allow, activate, stop, reset,
    statusChanged() {
      state.stopError = false;
      if (page.status?.hosted?.active) state.error = null;
    },
    /** Ends a permission step whose key stopped being usable. */
    reconcileKey() {
      const id = hostedId(page.inspected);
      if (id && !usable(id)) state.allowed = null;
    },
    dispose() {
      disposed = true;
      reset();
    }
  };
}
