import type { EchoSettings } from '#lib/core/settings.ts';
import type { NativeCaptureBoundary } from './native-capture-client';
import type { KeySource, PolishProvider } from './polish-credentials-client';

export type HostedModelId = 'qwen' | 'gpt' | 'haiku' | 'sonnet' | 'ministral';
export type HostedGrant = {
  modelId: HostedModelId;
  provider: PolishProvider;
  source: KeySource;
  credentialGeneration: string;
  grantId: string;
  active: boolean;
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

export function createPolishClient(boundary: NativeCaptureBoundary) {
  const scoped = (command: string) => (modelId: LocalModelId, generation: string) =>
    boundary.invoke<PolishEnvelope>(command, { modelId, generation });
  return {
    listen: (receive: (value: PolishEnvelope) => void) =>
      boundary.listen<PolishEnvelope>('echo-polish-status', event => receive(event.payload)),
    read: () => boundary.invoke<PolishEnvelope>('get_polish_status', {}),
    preferences: () => boundary.invoke<PolishPreferences>('get_polish_preferences', {}),
    savePreferences: (args: SavePreferences) => boundary.invoke<PolishPreferences>('save_polish_preferences', args),
    preview: (modelId: LocalModelId | HostedModelId, strength: Strength, custom: string | null, settings: EchoSettings) =>
      boundary.invoke<PromptPreview>('preview_polish_prompt', {
        modelId, strength, custom: strength === 'custom' ? custom : null,
        transcriptionSource: settings.transcriptionSource, localModel: settings.localModel,
        languageMode: settings.languageMode, language: settings.language ?? null,
        favoriteLanguages: [...settings.favoriteLanguages], appleSpeechLocale: settings.appleSpeechLocale ?? null
      }),
    useHosted: (modelId: HostedModelId, provider: PolishProvider, source: KeySource,
      generation: string, credentialGeneration: string) =>
      boundary.invoke<PolishEnvelope>('use_hosted_polish', { modelId, provider, source, generation, credentialGeneration, consent: true }),
    revoke: (generation: string, grantId: string) =>
      boundary.invoke<PolishEnvelope>('revoke_hosted_polish', { generation, grantId }),
    download: scoped('download_polish_model'),
    use: scoped('use_polish_model'),
    stop: scoped('stop_polish_model'),
    off: (generation: string) => boundary.invoke<PolishEnvelope>('turn_off_polish', { generation }),
    remove: scoped('remove_polish_model'),
    cancel: (operationId: string) => boundary.invoke<PolishEnvelope>('cancel_polish', { operationId })
  };
}

export type PolishClient = ReturnType<typeof createPolishClient>;
