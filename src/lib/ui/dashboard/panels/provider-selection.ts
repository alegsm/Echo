import {
  chooseModel, deepgramLive, liveModel, needsHostedModel, providerOptions, retiredAccounts, savedKey, scribeLive, selectedProvider,
  type EchoSettings, type HostedMode, type LiveModel, type ProviderId
} from '#lib/core/settings.ts';
import type { DestinationConsent, EchoSnapshot } from '#lib/core/types.ts';
import type { DashboardContext } from '../context';
import { acceptsFavorites } from './languages-controller';

/** A Hosted model as it is named and priced. Live is one of its own here, not in the catalog. */
export type HostedModel = typeof providerOptions[number] | LiveModel;

export const names = {
    'whisper-large-v3-turbo': 'Whisper Large v3 Turbo',
    'gpt-transcribe': 'GPT-Transcribe',
    'scribe_v3': 'Scribe v3',
    'nova-3': 'Nova-3',
    [scribeLive.model]: scribeLive.name,
    [deepgramLive.model]: deepgramLive.name
  } satisfies Record<HostedModel['model'], string>;

export const chooseAnotherModel = 'Choose another model in Transcription > Hosted models.';

type ModeContext = Pick<DashboardContext, 'settings' | 'permissions' | 'snapshot'>;

/** Live runs only on a Mac. Native says so with the platform, or with a snapshot in which Live is in force.
 * Without either, this is not a Mac. */
export function offersLive(ctx: Pick<ModeContext, 'permissions' | 'snapshot'>) {
  return ctx.permissions()?.platform === 'macos' || ctx.snapshot().live === true;
}

/** What a Hosted selection records with. This alone decides whether a model is Live, as `runs_live` in
 * src-tauri does for a recording. */
export function hostedModel(ctx: ModeContext, providerId: EchoSettings['providerId']): HostedModel | undefined {
  const live = liveModel(providerId);
  return live && ctx.settings()[live.setting] === 'live' && offersLive(ctx) ? live : selectedProvider({ providerId });
}

/** A model's full name, or the request to choose one when Echo no longer offers it. */
export function modelLabel(model?: HostedModel) {
  return model ? `${model.label} ${names[model.model]}` : chooseModel;
}

/** Where a model runs, what it accepts and what its provider charges. */
export function modelFacts({ id, label, rate }: HostedModel) {
  const accepts = ['Phrasebook terms'];
  if (id === 'groq-whisper-turbo' || id === 'openai-gpt-4o-mini-transcribe') accepts.push('custom prompt');
  if (acceptsFavorites(id)) accepts.push('favorite languages in Dynamic mode');
  return [`Processed on ${label} servers`, `Uses ${accepts.join(', ')}`, rate];
}

export type ModelOption = { key: 'scribeKeepFillers' | 'deepgramShareAudio'; label: string; help: string };

/** The settings a user changes for one Hosted model. Help covers both positions of the switch. */
export const modelOptions: Partial<Record<ProviderId, ModelOption>> = {
  'elevenlabs-scribe-v3': {
    key: 'scribeKeepFillers',
    label: 'Keep filler words',
    help: 'Off: Scribe v3 leaves out filler words, false starts and non-speech sounds, and can drop a repeat you meant. On: Echo asks it to keep them. AI Correction can still remove them. Applies from your next recording.'
  },
  'deepgram-nova-3': {
    key: 'deepgramShareAudio',
    label: 'Share audio for training',
    help: 'Off: Deepgram keeps your audio only as long as it needs to process each request. On: your requests join Deepgram’s Model Improvement Program, and Deepgram keeps the audio. Echo can’t recall audio already shared. Applies from your next recording.'
  }
};

export const scribeRetention = "Zero retention requires an ElevenLabs enterprise account. Echo doesn't request it.";

/** Shown wherever recordings can start going to a provider that hears them live, would train on them, or both. */
export function switchNotice(ctx: ModeContext, id: ProviderId) {
  const model = hostedModel(ctx, id);
  const option = modelOptions[id];
  return [
    model && 'notice' in model && model.notice,
    option?.key === 'deepgramShareAudio' && ctx.settings().deepgramShareAudio && `${option.label} is on for Deepgram.`
  ].filter(Boolean).join(' ');
}

/** What the last status read says about a local model or language. `unsupported` means this device or build cannot run it. */
export type Readiness = 'checking' | 'ready' | 'missing' | 'not_ready' | 'unsupported';

export type ProviderOperation = {
  busy: boolean;
  appleInstalling?: boolean;
  appleSequence?: number;
  confirmDestination?: (consent: DestinationConsent) => Promise<boolean>;
};
type SelectionContext = Pick<DashboardContext, 'settings' | 'updateSettings' | 'settingsRevision'
  | 'openModels' | 'deleteRetiredKey'> & {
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

const optionFailed = 'Setting could not be saved. Try again.';

/** Flips one model setting and returns an error message if the committed value did not change. */
export async function saveModelOption(ctx: SelectionContext, operation: ProviderOperation, key: ModelOption['key']) {
  if (operation.busy) return;
  const next = !ctx.settings()[key];
  operation.busy = true;
  try {
    await ctx.updateSettings({ [key]: next });
  } catch {
    // The store reloads before rejecting, so a commit whose reply was lost already shows.
    if (ctx.settings()[key] !== next) return optionFailed;
  } finally {
    operation.busy = false;
  }
}

/** Saves one model's mode, and nothing else, against the revision on screen. Returns a message if it was not committed. */
export async function saveModeChoice(ctx: SelectionContext, operation: ProviderOperation, setting: LiveModel['setting'], mode: HostedMode) {
  if (selectionLocked(ctx, operation)) return;
  const revision = ctx.settingsRevision?.();
  operation.busy = true;
  try {
    await ctx.updateSettings({ [setting]: mode }, revision === undefined ? undefined : { revision });
  } catch {
    // The store reloads before rejecting, so a commit whose reply was lost already shows.
    if (ctx.settings()[setting] !== mode) return optionFailed;
  } finally {
    operation.busy = false;
  }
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
  const target = selectedProvider(next);
  if (next.transcriptionSource === 'hosted' && !target) {
    // The saved Hosted model is gone. Nothing changes until the user chooses another one.
    ctx.openModels?.('hosted');
    return;
  }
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
      consent = target && next.transcriptionSource === 'hosted'
        ? { ...common, to: 'hosted', providerId: target.id, keySaved: savedKey(previous, target.id) }
        : { ...common, to: 'local', toLocalModel: next.localModel, ...(next.localModel === 'apple-speech' && { toAppleSpeechLocale: next.appleSpeechLocale }) };
      if (!await operation.confirmDestination(consent)) return;
      if (recording(ctx) || !unchanged() || revision !== ctx.settingsRevision?.()
        || (consent.to === 'hosted' && consent.keySaved !== savedKey(ctx.settings(), consent.providerId))) {
        return 'Settings or dictation changed. Check the destination and try again.';
      }
    }
    if (operation.appleInstalling || (stillAvailable && !stillAvailable())) {
      return 'Model status changed. Check the destination and try again.';
    }
    const committed = revision === undefined ? await ctx.updateSettings(patch)
      : await ctx.updateSettings(patch, { revision, consent });
    if (!matches(committed)) return unchanged() ? 'Settings changed. Check the selected source.' : undefined;
    // The notice warned that this choice deletes the removed model's key.
    const replaced = needsHostedModel(previous) && retiredAccounts.find((id) => id === previous.providerId);
    if (replaced && committed.providerKeySaved?.[replaced]) await ctx.deleteRetiredKey?.(replaced);
  } catch (error) {
    if (unchanged()) {
      if (error === 'apple_speech_unavailable') return 'Apple Speech is unavailable for this language. Check its installation and try again.';
      return 'Echo couldn’t confirm the change. Check the selected source and try again.';
    }
  } finally {
    operation.busy = false;
  }
}
