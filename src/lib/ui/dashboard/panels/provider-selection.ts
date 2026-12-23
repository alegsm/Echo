import { providerOptions, savedKey, type EchoSettings, type ProviderId } from '#lib/core/settings.ts';
import type { DestinationConsent, EchoSnapshot } from '#lib/core/types.ts';
import type { DashboardContext } from '../context';
import { acceptsFavorites } from './languages-controller';

export const names = {
    'whisper-large-v3-turbo': 'Whisper Large v3 Turbo',
    'gpt-transcribe': 'GPT-Transcribe',
    'grok-voice-transcribe-2.0': 'Grok Voice 2.0',
    'scribe_v2': 'Scribe v2',
    'scribe_v3': 'Scribe v3',
    'nova-3': 'Nova-3',
    'voxtral-mini-transcribe-3-0': 'Voxtral Mini 3'
  } satisfies Record<typeof providerOptions[number]['model'], string>;

export const chooseAnotherModel = 'Choose another model in Transcription > Hosted models.';

export function modelLabel(id: ProviderId) {
  const option = providerOptions.find((provider) => provider.id === id)!;
  return `${option.label} ${names[option.model]}`;
}

/** Where a model runs, what it accepts and what its provider charges. */
export function modelFacts({ id, label, rate }: typeof providerOptions[number]) {
  const accepts = ['Phrasebook terms'];
  if (id === 'groq-whisper-turbo' || id === 'openai-gpt-4o-mini-transcribe') accepts.push('custom prompt');
  if (acceptsFavorites(id)) accepts.push('favorite languages in Dynamic mode');
  return [`Processed on ${label} servers`, `Uses ${accepts.join(', ')}`, rate];
}

export type ProviderOperation = {
  busy: boolean;
  appleInstalling?: boolean;
  appleSequence?: number;
  checking: ProviderId | null;
  finding?: ProviderId | null;
  confirmDestination?: (consent: DestinationConsent) => Promise<boolean>;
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

export function selectionLocked(ctx: SelectionContext, operation: ProviderOperation) {
  return operation.busy || !!operation.appleInstalling || recording(ctx);
}

type Destination = Partial<Pick<EchoSettings, 'providerId' | 'transcriptionSource' | 'localModel' | 'appleSpeechLocale'>>;

export async function saveDestination(
  ctx: SelectionContext, operation: ProviderOperation, patch: Destination, stillAvailable?: () => boolean
) {
  if (selectionLocked(ctx, operation)) return;
  const previous = ctx.settings();
  const next = { ...previous, ...patch };
  const matches = (settings: EchoSettings) => settings.transcriptionSource === next.transcriptionSource
    && settings.providerId === next.providerId && settings.localModel === next.localModel
    && settings.appleSpeechLocale === next.appleSpeechLocale;
  const unchanged = () => ctx.settings().providerId === previous.providerId
    && ctx.settings().transcriptionSource === previous.transcriptionSource
    && ctx.settings().localModel === previous.localModel
    && ctx.settings().appleSpeechLocale === previous.appleSpeechLocale;
  if (matches(previous)) return;
  operation.busy = true;
  try {
    const revision = ctx.settingsRevision?.();
    let consent: DestinationConsent | undefined;
    if (previous.transcriptionSource === 'local' && (next.transcriptionSource === 'hosted'
      || previous.localModel !== next.localModel
      || (next.localModel === 'apple-speech' && previous.appleSpeechLocale !== next.appleSpeechLocale))) {
      if (revision === undefined || !operation.confirmDestination) return 'Open Transcription again to confirm the switch.';
      const common = { revision, from: 'local', fromLocalModel: previous.localModel, discardRetries: true,
        ...(previous.localModel === 'apple-speech' && { fromAppleSpeechLocale: previous.appleSpeechLocale }) } as const;
      const providerId = next.providerId;
      consent = next.transcriptionSource === 'hosted'
        ? { ...common, to: 'hosted', providerId, keySaved: savedKey(previous, providerId) }
        : { ...common, to: 'local', toLocalModel: next.localModel, ...(next.localModel === 'apple-speech' && { toAppleSpeechLocale: next.appleSpeechLocale }) };
      if (!await operation.confirmDestination(consent)) return;
      if (recording(ctx) || !unchanged() || revision !== ctx.settingsRevision?.()
        || (consent.to === 'hosted' && consent.keySaved !== savedKey(ctx.settings(), providerId))) {
        return 'Settings or dictation changed. Check the destination and try again.';
      }
    }
    if (operation.appleInstalling || (stillAvailable && !stillAvailable())) {
      return 'Model status changed. Check the destination and try again.';
    }
    const committed = revision === undefined ? await ctx.updateSettings(patch)
      : await ctx.updateSettings(patch, { revision, consent });
    if (!matches(committed) && unchanged()) return 'Settings changed. Check the selected source.';
  } catch (error) {
    if (unchanged()) {
      if (error === 'apple_speech_unavailable') return 'Apple Speech is unavailable for this language. Check its installation and try again.';
      return 'Echo couldn’t confirm the change. Check the selected source and try again.';
    }
  } finally {
    operation.busy = false;
  }
}
