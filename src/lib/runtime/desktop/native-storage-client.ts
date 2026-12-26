import type { DestinationConsent } from '#lib/core/types.ts';
import { parakeet, parakeetQ8, type EchoSettings, type HostedFallback } from '#lib/core/settings.ts';
import type { TranscriptRecord } from '#lib/core/transcript.ts';
import type { NativeCaptureBoundary } from '#lib/runtime/desktop/native-capture-client.ts';

export type PersistedSettings = { revision: number; settings: EchoSettings; destinationEpoch?: number };
/** Settings that native storage sends and expects as null when they are unset. */
const nullableFields = ['microphoneInput', 'fallbackShortcut', 'language', 'unlistedLanguage', 'customPrompt',
  'historyRetentionDays', 'hostedFallback'] as const;
type NullableField = typeof nullableFields[number];
type NativeSettingsPatch = Omit<Partial<EchoSettings>, NullableField>
  & { [Field in NullableField]?: EchoSettings[Field] | null };
export type CleanupStatus = 'complete' | 'pending';

type SettingsCommit = {
  cleanupStatus: CleanupStatus;
  changedFields: string[];
  current: PersistedSettings;
  previous: PersistedSettings;
};
export type RevisedTranscript = { record: TranscriptRecord; revision: number };
export type HistoryCursor = { createdAt: string; id: string };
type HistoryPage = {
  cleanupStatus: CleanupStatus;
  nextCursor?: HistoryCursor;
  records: RevisedTranscript[];
  /** By transcript ID, the text before the AI Correction that changed it. Absent when no record on the page has one. */
  originals?: Record<string, string>;
  revision: number;
  totalCount: number;
};
type HistoryMutation = {
  cleanupStatus?: CleanupStatus;
  affectedCount: number;
  historyRevision: number;
  recordId?: string;
  transcript?: RevisedTranscript;
};
type HistoryRetentionPreview = {
  deleteCount: number;
  historyRevision: number;
  retainCount: number;
  retentionDays: number | null;
};
type SettingsCommittedEvent = { changedFields: string[]; revision: number };
export type HistoryCommittedEvent = {
  action: 'append' | 'update' | 'delete' | 'clear' | 'purge';
  affectedCount?: number;
  historyRevision: number;
  recordId?: string;
};

/** Typed access to revision-checked native settings and transcript history. */
export function createNativeStorageClient(boundary: NativeCaptureBoundary) {
  return {
    async getSettings() {
      return normalizeSettingsEnvelope(await boundary.invoke<PersistedSettings>('get_persisted_settings'));
    },
    async updateSettings(expectedRevision: number, patch: Partial<EchoSettings>, consent?: DestinationConsent) {
      const result = await boundary.invoke<SettingsCommit>('update_persisted_settings', {
        expectedRevision,
        ...(consent && { consent }),
        patch: encodeSettingsPatch(patch)
      });
      return {
        ...result,
        current: normalizeSettingsEnvelope(result.current),
        previous: normalizeSettingsEnvelope(result.previous)
      };
    },
    listHistory: (limit: number, cursor?: HistoryCursor) =>
      boundary.invoke<HistoryPage>('list_persisted_history', { limit, cursor }),
    deleteTranscript: (id: string, expectedRecordRevision: number) =>
      boundary.invoke<HistoryMutation>('delete_persisted_transcript', {
        id,
        expectedRecordRevision
      }),
    clearHistory: (expectedHistoryRevision: number) =>
      boundary.invoke<HistoryMutation>('clear_persisted_history', { expectedHistoryRevision }),
    getTranscript: (id: string) =>
      boundary.invoke<RevisedTranscript | null>('get_persisted_transcript', { id }),
    previewRetention: (retentionDays: number | null) =>
      boundary.invoke<HistoryRetentionPreview>('preview_history_retention', { retentionDays }),
    listenSettings: (listener: (event: SettingsCommittedEvent) => void) =>
      boundary.listen<SettingsCommittedEvent>('echo-settings-committed', (event) => listener(event.payload)),
    listenHistory: (listener: (event: HistoryCommittedEvent) => void) =>
      boundary.listen<HistoryCommittedEvent>('echo-history-committed', (event) => listener(event.payload))
  };
}

export type NativeStorageClient = ReturnType<typeof createNativeStorageClient>;

function encodeSettingsPatch(patch: Partial<EchoSettings>): NativeSettingsPatch {
  const result: NativeSettingsPatch = { ...patch };
  for (const field of nullableFields) {
    if (field in patch && patch[field] === undefined) result[field] = null;
  }
  return result;
}

function normalizeSettingsEnvelope(envelope: PersistedSettings): PersistedSettings {
  // Native storage resolves legacy rows before IPC. A missing source here is never evidence of Hosted.
  if (envelope.settings.transcriptionSource !== 'hosted' && envelope.settings.transcriptionSource !== 'local') {
    throw new Error('Transcription source unavailable.');
  }
  const settings = { ...envelope.settings } as EchoSettings & Record<string, unknown>;
  for (const field of nullableFields) {
    if (settings[field] === null) settings[field] = undefined;
  }
  if (settings.microphoneInput !== undefined &&
    (typeof settings.microphoneInput !== 'string' || !/^[0-9a-f]{64}$/.test(settings.microphoneInput))) {
    throw new Error('Invalid microphone input.');
  }
  if (settings.recordingSounds === undefined) settings.recordingSounds = false;
  if (settings.recordingSoundVolume === undefined) settings.recordingSoundVolume = 50;
  if (typeof settings.recordingSounds !== 'boolean' || !Number.isInteger(settings.recordingSoundVolume)
    || settings.recordingSoundVolume < 0 || settings.recordingSoundVolume > 100) {
    throw new Error('Invalid recording sound settings.');
  }
  if (settings.voiceIsolation === undefined) settings.voiceIsolation = false;
  if (typeof settings.voiceIsolation !== 'boolean') throw new Error('Invalid voice isolation setting.');
  for (const field of ['scribeKeepFillers', 'deepgramShareAudio'] as const) {
    if (settings[field] === undefined) settings[field] = false;
    if (typeof settings[field] !== 'boolean') throw new Error('Invalid model setting.');
  }
  for (const field of ['scribeMode', 'deepgramMode'] as const) {
    if (settings[field] === undefined) settings[field] = 'regular';
    if (settings[field] !== 'regular' && settings[field] !== 'live') throw new Error('Invalid model setting.');
  }
  if (settings.languageMode === undefined) settings.languageMode = settings.language ? 'fixed' : 'automatic';
  if (settings.favoriteLanguages === undefined) settings.favoriteLanguages = [];
  const { localModel, appleSpeechLocale } = settings;
  if (localModel === undefined && appleSpeechLocale === undefined) {
    // A pre-Apple client envelope has neither field.
    settings.localModel = parakeet;
  } else if ((localModel !== parakeet && localModel !== parakeetQ8 && localModel !== 'apple-speech')
    || (localModel === 'apple-speech' && appleSpeechLocale == null)
    || (appleSpeechLocale != null && !isAppleLocale(appleSpeechLocale))) {
    throw new Error('Local model unavailable.');
  }
  if (settings.appleSpeechLocale === null) settings.appleSpeechLocale = undefined;
  if (settings.hostedFallback !== undefined && !isHostedFallback(settings.hostedFallback)) {
    throw new Error('Hosted fallback unavailable.');
  }
  return { ...envelope, settings };
}

function isAppleLocale(value: unknown): value is string {
  return typeof value === 'string' && value.length <= 128 && /^[a-zA-Z]{2,8}(?:-[a-zA-Z0-9]{1,8})*$/.test(value);
}

function isHostedFallback(value: unknown): value is HostedFallback {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) return false;
  const { model, locale, ...unknown } = value as Record<string, unknown>;
  if (Object.keys(unknown).length > 0) return false;
  return model === 'apple-speech' ? isAppleLocale(locale) : (model === parakeet || model === parakeetQ8) && !('locale' in value);
}
