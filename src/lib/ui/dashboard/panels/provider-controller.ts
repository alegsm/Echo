import { keyAccount, savedKey, type ProviderId } from '#lib/core/settings.ts';
import type { EchoSnapshot } from '#lib/core/types.ts';
import type { DashboardContext } from '../context';
import { operationFor, saveDestination, selectionLocked, type ProviderOperation } from './provider-selection';

type ProviderContext = Pick<DashboardContext, 'settings' | 'openModels' | 'deleteRetiredKey'
  | 'providerKeyPresence' | 'setActionError' | 'updateSettings'> & {
  snapshot: () => Pick<EchoSnapshot, 'state'>;
};

/** Reads saved metadata only. Rust reports it without opening the credential store. */
export function keySaved(ctx: Pick<DashboardContext, 'settings' | 'providerKeyPresence'>, id: ProviderId) {
  return ctx.settings().transcriptionSource === 'local'
    ? savedKey(ctx.settings(), id) : ctx.providerKeyPresence()[id] === true;
}

export function keyInvalid(ctx: Pick<DashboardContext, 'settings'>, id: ProviderId) {
  return ctx.settings().providerKeyStatuses?.[keyAccount(id)] === 'invalid';
}

/** Chooses the Hosted model in Setup. The key editor below the tiles has its own controller. */
export function createProviderController(ctx: ProviderContext, initial: ProviderOperation) {
  const operation = operationFor(ctx, initial);
  let active = true;
  const providerLocked = () => selectionLocked(ctx, operation);

  async function selectProvider(id: ProviderId) {
    if (!active || providerLocked() || id === ctx.settings().providerId) return;
    const error = await saveDestination(ctx, operation, { providerId: id });
    if (active && error) ctx.setActionError(error);
  }

  return {
    providerLocked, selectProvider,
    configured: (id: ProviderId) => keySaved(ctx, id),
    warning: (id: ProviderId) => keyInvalid(ctx, id),
    dispose() { active = false; }
  };
}
