import { providerOptions, type EchoSettings, type ProviderId } from '#lib/core/settings.ts';
import type { DestinationConsent, EchoSnapshot } from '#lib/core/types.ts';
import type { DashboardContext } from '../context';

export const names = {
    'whisper-large-v3-turbo': 'Whisper Large v3 Turbo',
    'gpt-transcribe': 'GPT Transcribe',
    'grok-voice-transcribe-2.0': 'Grok Voice 2.0',
    'scribe_v2': 'Scribe v2',
    'nova-3': 'Nova 3',
    'voxtral-mini-transcribe-3-0': 'Voxtral Mini 3'
  } satisfies Record<typeof providerOptions[number]['model'], string>;

export type ProviderOperation = {
  busy: boolean;
  checking: ProviderId | null;
  finding?: ProviderId | null;
  confirmHosted?: (consent: DestinationConsent) => Promise<boolean>;
};
type SelectionContext = Pick<DashboardContext, 'settings' | 'updateSettings' | 'settingsRevision'> & {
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
    const revision = ctx.settingsRevision?.();
    let consent: DestinationConsent | undefined;
    if (previous.transcriptionSource === 'local' && 'transcriptionSource' in patch && patch.transcriptionSource === 'hosted') {
      if (revision === undefined || !operation.confirmHosted) return 'Open Providers again to confirm the switch.';
      const providerId = 'providerId' in patch ? patch.providerId : previous.providerId;
      consent = { revision, from: 'local', to: 'hosted', providerId,
        keySaved: previous.providerKeySaved?.[providerId] === true, discardRetries: true };
      if (!await operation.confirmHosted(consent)) return;
      if (recording(ctx) || !unchanged() || revision !== ctx.settingsRevision?.()
        || consent.keySaved !== (ctx.settings().providerKeySaved?.[providerId] === true)) {
        return 'Settings or dictation changed. Check the destination and try again.';
      }
    }
    const committed = revision === undefined ? await ctx.updateSettings(patch)
      : await ctx.updateSettings(patch, { revision, consent });
    if (!matches(committed) && unchanged()) return 'Settings changed. Check the selected source.';
  } catch {
    if (unchanged()) {
      return 'Echo couldn’t confirm the change. Check the selected source and try again.';
    }
  } finally {
    operation.busy = false;
  }
}
