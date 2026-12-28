import {
  MalformedStatus, type HostedGrant, type HostedModelId, type HostedTiming, type PolishClient, type PolishEnvelope
} from '#lib/runtime/desktop/polish-client.ts';
import { companyName } from '#lib/core/settings.ts';
import type { DashboardContext } from '../context';
import type { KeyController } from './key-controller';
import { hostedId, hostedProviders } from './polish-catalog';
import type { PolishState } from './polish-controller';

export const timings = {
  final: { name: 'Final only', help: 'Send final text after Stop.' },
  live: {
    name: 'Live',
    help: 'Send the full changed draft while you speak, at most once every 5 seconds, starting after 5 seconds and 12 words. '
      + 'Echo may also send the final text. Each request may cost money, even if you cancel.'
  }
} as const satisfies Record<HostedTiming, { name: string; help: string }>;
export const grantTiming = (grant: HostedGrant): HostedTiming => grant.drafts ? 'live' : 'final';

type HostedState = {
  /** What the user allowed, as the proof of everything the disclosure said. Use needs the same proof. */
  allowed: string | null;
  /** Counts whatever ended a proposal, so that no control or answer from before can go on with it. */
  epoch: number;
  /** The timing the user chose. Without one a proposal starts with that of the active model or Final only. */
  timing: HostedTiming | null;
  /** Whether the user is choosing another timing for the model in use. */
  changing: boolean;
  pending: boolean;
  error: string | null;
  stopping: string | null;
  stopError: boolean;
};

export function initialHostedState(): HostedState {
  return {
    allowed: null, epoch: 0, timing: null, changing: false, pending: false, error: null, stopping: null, stopError: false
  };
}

/** Permission to use one hosted model for this session. The key controller owns its key. */
export function createHostedController(ctx: DashboardContext, page: PolishState, keys: KeyController, models: PolishClient,
  locked: () => boolean, visible: () => boolean, acceptStatus: (status: PolishEnvelope) => void,
  distrust: (status: Pick<MalformedStatus, 'sequence'>) => boolean, refresh: () => Promise<void>, canActivate: () => boolean) {
  const state = page.hosted;
  let disposed = false;
  /** The epoch that began when the user cancelled an inspection. */
  let cancelled: number | null = null;
  const permission = () => {
    const grant = page.status?.hosted;
    return [grant?.grantId, grant?.active, grant?.drafts].join('/');
  };
  /** The status that the proposal was last checked against. */
  let seen = { generation: page.status?.generation, permission: permission() };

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

  /** The permission of the inspected model, while it is in use. */
  function active() {
    const grant = page.status?.hosted;
    return grant?.active && grant.modelId === page.inspected ? grant : null;
  }

  function timing(): HostedTiming {
    const grant = active();
    return state.timing ?? (grant ? grantTiming(grant) : 'final');
  }

  /** Takes back what was allowed. The timing stays chosen, so the user can allow it again. */
  function retract() {
    state.epoch++;
    state.allowed = state.error = null;
  }

  /** Discards the whole proposal. */
  function reset() {
    retract();
    state.timing = null;
    state.changing = false;
  }

  const busy = () => state.pending || keys.busy();
  const blocked = () => locked() || state.pending || keys.locked() || keys.state.reading || keys.state.unavailable
    || !page.status || page.localError === 'unreachable' || page.reading || !!page.localPending
    || !!page.status.operationId || !!state.stopping;
  /** Everything a proposal depends on except its own key. The other companies' keys count too. */
  function terms() {
    const own = row()?.provider;
    const others = keys.state.snapshot?.entries.filter(({ provider }) => provider !== own).map(({ generation }) => generation);
    return [state.epoch, timing(), page.inspected, page.status?.generation, permission(),
      keys.state.snapshot?.groqItem, others, page.editor.saved?.revision, page.editor.version, ctx.settingsRevision?.()].join('/');
  }
  // Buttons carry the proof from render time, even before Svelte flushes a newer snapshot.
  const proof = () => [terms(), row()?.provider, row()?.generation].join('/');
  const allowed = () => state.allowed === proof();
  /** The model in use needs no new permission for the timing it has. */
  const proposes = () => {
    const grant = active();
    return !grant || (state.changing && timing() !== grantTiming(grant));
  };
  const current = (token?: string) => token === proof() && !blocked() && canActivate() && proposes()
    && !page.status?.activeModelId;

  async function allow(token?: string) {
    const id = hostedId(page.inspected);
    const known = row();
    if (!id || !known || !current(token) || !usable(id)) return;
    retract();
    const owner = state.epoch;
    const before = terms();
    if (known.presence === 'saved') {
      state.allowed = proof();
      return;
    }
    const { provider } = known;
    const found = await keys.inspect(known);
    if (disposed || !found) return;
    // Whoever ended the proposal meanwhile also ended this Allow. A cancellation still says what became of it.
    if (owner !== state.epoch) {
      if (cancelled === state.epoch && typeof found === 'string') state.error = found;
      return;
    }
    if (typeof found === 'string') state.error = found;
    else if (found.presence === 'missing') state.error = `Echo found no ${companyName(provider)} key. Add one before you allow access.`;
    else if (found.presence === 'invalid') state.error = `The saved ${companyName(provider)} key can’t be used. Replace it before you allow access.`;
    else if (terms() === before && found.generation === row()?.generation && !locked() && usable(id)) state.allowed = proof();
  }

  async function activate(token?: string) {
    const id = hostedId(page.inspected);
    const known = row();
    const status = page.status;
    if (!id || !known || !status || !current(token) || !allowed() || !usable(id)) return;
    const wanted = timing();
    retract();
    const owner = state.epoch;
    state.pending = true;
    let isOther = false;
    let unusable: Pick<MalformedStatus, 'sequence'> | undefined;
    try {
      const reply = await models.useHosted(id, known.provider, status.generation, known.generation, wanted);
      // A newer status says what happened after this reply.
      if (disposed || (page.status && page.status.sequence > reply.sequence)) return;
      const grant = reply.hosted;
      isOther = !grant?.active || grant.modelId !== id || grant.provider !== known.provider
        || grant.credentialGeneration !== known.generation || grantTiming(grant) !== wanted;
      if (!isOther) {
        acceptStatus(reply);
        if (owner === state.epoch) reset();
        return;
      }
      unusable = reply;
    } catch (error) {
      // Whatever failed, only a new status says what is in use.
      if (error instanceof MalformedStatus) unusable = error;
    } finally {
      if (!disposed) state.pending = false;
    }
    if (disposed) return;
    const message = 'Couldn’t activate AI Correction. Check the key and model status, then allow access again.';
    const isCurrent = owner === state.epoch;
    if (unusable) distrust(unusable);
    if (isCurrent) state.error = message;
    await refresh();
    // Native may use another permission than the one asked for. Its status alone would look like success.
    if (isOther && !disposed && visible() && page.inspected === id) state.error = message;
  }

  async function stop(action: 'off' | 'revoke', generation?: string, grantId?: string) {
    const grant = page.status?.hosted;
    if (disposed || !visible() || state.stopping || !grant || grant.grantId !== grantId
      || !generation || generation !== page.status?.generation || (action === 'off' && !grant.active)) return;
    reset();
    state.stopping = grantId;
    state.stopError = false;
    try {
      acceptStatus(await (action === 'off' ? models.off(generation) : models.revoke(generation, grantId)));
    } catch (error) {
      const isNews = error instanceof MalformedStatus && distrust(error);
      const isSame = !disposed && page.status?.hosted?.grantId === grantId;
      if (isSame) state.stopError = true;
      if (isSame || isNews) void refresh();
    } finally {
      if (!disposed) state.stopping = null;
    }
  }

  return {
    state, usable, busy, blocked, proof, allowed, allow, activate, stop, reset, retract, active, timing, proposes,
    choose(id: HostedModelId, next: HostedTiming) {
      if (blocked() || id !== page.inspected || next === timing()) return;
      retract();
      state.timing = next;
    },
    change() {
      if (blocked() || !active()) return;
      reset();
      state.changing = true;
    },
    /** The user cancels the inspection of the key. Whatever it still finds cannot finish that Allow. */
    cancelInspection() {
      retract();
      cancelled = state.epoch;
    },
    /** Whether there is a proposal to discard. While a key operation runs, that has the only Cancel. */
    cancellable: () => !busy() && (state.changing || timing() !== 'final' || allowed()),
    statusChanged() {
      state.stopError = false;
      const { error } = state;
      const now = { generation: page.status?.generation, permission: permission() };
      if (seen.permission !== now.permission) reset();
      else if (seen.generation !== now.generation) retract();
      seen = now;
      // A failure stays readable until a model is in use again.
      state.error = page.status?.hosted?.active ? null : error;
    },
    /** Ends a permission step whose key stopped being usable. */
    reconcileKey() {
      const id = hostedId(page.inspected);
      if (!id || usable(id)) return;
      state.epoch++;
      state.allowed = null;
    },
    dispose() {
      disposed = true;
      reset();
    }
  };
}
