import type { EchoSettings, ProviderId } from '#lib/core/settings.ts';
import type { EchoSnapshot } from '#lib/core/types.ts';
import type { DashboardContext } from '../context';

export type ProviderOperation = { busy: boolean; checking: ProviderId | null; finding?: ProviderId | null };
type SelectionContext = Pick<DashboardContext, 'settings' | 'updateSettings'> & {
  snapshot: () => Pick<EchoSnapshot, 'state'>;
};

// Keep one reactive lock across Setup, both catalogs and editor remounts.
const operations = new WeakMap<SelectionContext, ProviderOperation>();

export function operationFor(ctx: SelectionContext, initial: ProviderOperation) {
  const operation = operations.get(ctx) ?? initial;
  operations.set(ctx, operation);
  return operation;
}

export function recording(ctx: SelectionContext) {
  return ['requesting_microphone', 'recording', 'stopping', 'transcribing', 'inserting'].includes(ctx.snapshot().state);
}

type Destination = Pick<EchoSettings, 'providerId'> | Pick<EchoSettings, 'transcriptionSource'>
  | Pick<EchoSettings, 'providerId' | 'transcriptionSource'>;

export async function saveDestination(ctx: SelectionContext, operation: ProviderOperation, patch: Destination) {
  if (operation.busy || recording(ctx)) return;
  const previous = ctx.settings();
  const matches = (settings: EchoSettings) =>
    (!('providerId' in patch) || patch.providerId === settings.providerId)
    && (!('transcriptionSource' in patch) || patch.transcriptionSource === settings.transcriptionSource);
  const unchanged = () => ctx.settings().providerId === previous.providerId
    && ctx.settings().transcriptionSource === previous.transcriptionSource;
  if (matches(previous)) return;
  operation.busy = true;
  try {
    const committed = await ctx.updateSettings(patch);
    if (!matches(committed) && unchanged()) return 'Settings changed. Check the selected source.';
  } catch {
    if (unchanged()) {
      return 'Echo couldn’t confirm the change. Check the selected source and try again.';
    }
  } finally {
    operation.busy = false;
  }
}
