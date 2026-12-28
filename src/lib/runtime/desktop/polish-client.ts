import type { EchoSettings, KeyProvider } from '#lib/core/settings.ts';
import type { NativeCaptureBoundary } from './native-capture-client';

export type HostedModelId = 'gpt' | 'haiku' | 'luna';
/** When a hosted model gets text: after Stop only, or in drafts while the user speaks as well. */
export type HostedTiming = 'final' | 'live';
export type HostedGrant = {
  modelId: HostedModelId;
  provider: KeyProvider;
  credentialGeneration: string;
  grantId: string;
  active: boolean;
  drafts: boolean;
};
export type LocalModelId = 'onivo' | 's1';
export type Strength = 'low' | 'medium' | 'custom';
export type PolishPreferences = { revision: number; strength: Strength; custom: string | null };
type SavePreferences = Omit<PolishPreferences, 'revision'> & {
  expectedRevision: number;
  generation: string;
  confirmedGrantId: string | null;
};
export type PromptPreview = {
  low: string;
  medium: string;
  customCapacity: number;
  language: 'english' | 'spanish' | 'automatic' | 'bilingual' | 'unsupported';
  eligible: boolean;
  system: string | null;
  userTemplate: string | null;
};

export type PolishError = 'unsupported_platform' | 'import_missing' | 'invalid_files' | 'installation_changed'
  | 'io_failed' | 'start_failed' | 'engine_lost' | 'busy' | 'stale_generation' | 'invalid_request'
  | 'network_failed' | 'insufficient_space' | 'download_invalid';

export type PolishRow = {
  generation: string;
  state: 'unavailable' | 'missing' | 'setting_up' | 'installed' | 'starting' | 'active' | 'stopping'
    | 'removing' | 'failed' | 'downloading' | 'verifying' | 'partial';
  installed: boolean;
  downloadedBytes: number;
  totalBytes: number;
  modelBytes: number;
  runtimeBytes: number;
  errorCode: PolishError | null;
};

export type PolishEnvelope = {
  hosted: HostedGrant | null;
  sequence: number;
  generation: string;
  operationId: string | null;
  operationModelId: LocalModelId | null;
  selectedModelId: LocalModelId | null;
  activeModelId: LocalModelId | null;
  models: Record<LocalModelId, PolishRow>;
  archiveBytes: number;
  // Legacy ONIVO projection. It cannot describe S1 or concurrent operations.
  state: Exclude<PolishRow['state'], 'partial' | 'downloading' | 'verifying'>;
  selected: boolean;
  installed: boolean;
  progress: number | null;
  modelBytes: number;
  runtimeBytes: number;
  importLocation: string | null;
  errorCode: PolishError | null;
};

/** A status that says nothing certain about the permission. Nobody may act on what it holds. */
export class MalformedStatus extends Error {
  /** `null` when that is unknown as well. */
  readonly sequence: number | null;
  constructor(status: unknown) {
    super('malformed_status');
    const sequence = fields(status)?.sequence;
    this.sequence = isSequence(sequence) ? sequence : null;
  }
}
const providers: Record<HostedModelId, KeyProvider> = { gpt: 'groq', haiku: 'anthropic', luna: 'openai' };
const fields = (value: unknown) => typeof value === 'object' && value ? value as Record<string, unknown> : null;
const isId = (value: unknown) => typeof value === 'string'
  && /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(value);
const isSequence = (value: unknown): value is number => Number.isSafeInteger(value) && Number(value) >= 0;

function isGrant(value: unknown) {
  const grant = fields(value);
  return !!grant && typeof grant.modelId === 'string' && Object.hasOwn(providers, grant.modelId)
    && providers[grant.modelId as HostedModelId] === grant.provider
    && isId(grant.credentialGeneration) && isId(grant.grantId)
    && typeof grant.active === 'boolean' && typeof grant.drafts === 'boolean';
}

function isStatus(value: unknown): value is PolishEnvelope {
  const status = fields(value);
  return !!status && isSequence(status.sequence) && isId(status.generation)
    && (status.hosted === null || isGrant(status.hosted));
}

export function createPolishClient(boundary: NativeCaptureBoundary) {
  async function ask(command: string, args: Record<string, unknown>) {
    const reply = await boundary.invoke<unknown>(command, args);
    if (!isStatus(reply)) throw new MalformedStatus(reply);
    return reply;
  }
  const scoped = (command: string) => (modelId: LocalModelId, generation: string) => ask(command, { modelId, generation });
  return {
    listen: (receive: (value: PolishEnvelope) => void, doubt: (value: MalformedStatus) => void) =>
      boundary.listen<unknown>('echo-polish-status', ({ payload }) =>
        isStatus(payload) ? receive(payload) : doubt(new MalformedStatus(payload))),
    read: () => ask('get_polish_status', {}),
    preferences: () => boundary.invoke<PolishPreferences>('get_polish_preferences', {}),
    savePreferences: (args: SavePreferences) => boundary.invoke<PolishPreferences>('save_polish_preferences', args),
    preview: (modelId: LocalModelId | HostedModelId, strength: Strength, custom: string | null, settings: EchoSettings) =>
      boundary.invoke<PromptPreview>('preview_polish_prompt', {
        modelId, strength, custom: strength === 'custom' ? custom : null,
        transcriptionSource: settings.transcriptionSource, localModel: settings.localModel,
        languageMode: settings.languageMode, language: settings.language ?? null,
        favoriteLanguages: [...settings.favoriteLanguages], appleSpeechLocale: settings.appleSpeechLocale ?? null
      }),
    /** Drafts are a consent of their own, so only Live names them. */
    useHosted: (modelId: HostedModelId, provider: KeyProvider, generation: string, credentialGeneration: string,
      timing: HostedTiming) =>
      ask('use_hosted_polish', { modelId, provider, generation, credentialGeneration, consent: true,
        ...(timing === 'live' ? { timing, draftConsent: true } : {}) }),
    revoke: (generation: string, grantId: string) => ask('revoke_hosted_polish', { generation, grantId }),
    download: scoped('download_polish_model'),
    use: scoped('use_polish_model'),
    stop: scoped('stop_polish_model'),
    off: (generation: string) => ask('turn_off_polish', { generation }),
    remove: scoped('remove_polish_model'),
    cancel: (operationId: string) => ask('cancel_polish', { operationId })
  };
}

export type PolishClient = ReturnType<typeof createPolishClient>;
