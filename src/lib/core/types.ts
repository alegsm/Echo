import type { EchoSettings, KeyProvider, TranscriptionSource } from './settings';
import type { ProviderId, RetiredAccount } from './settings';
import type { HistoryEntry, TranscriptRecord } from './transcript';

export type MicrophoneInput = { id: string | null; label: string; selectable: boolean };

export type PermissionKind = 'microphone' | 'accessibility' | 'input_monitoring';
export type PermissionItem = {
  status: string;
  granted: boolean;
  message: string | undefined;
};
export type DesktopPermissions = Record<PermissionKind, PermissionItem> & {
  platform: 'macos' | 'windows' | 'linux';
  voiceIsolationAvailable?: boolean;
};

export const voiceIsolationError = 'Voice isolation unavailable. Try again or turn it off in Settings > Microphone.';
export const hostedModelRequired = 'Choose a transcription model in Transcription > Hosted models.';

type EchoMode = 'desktop';

type EchoState =
  | 'idle'
  | 'requesting_microphone'
  | 'recording'
  | 'stopping'
  | 'transcribing'
  | 'inserting'
  | 'done'
  | 'error';

export type EchoErrorCode =
  | 'shortcut_conflict'
  | 'microphone_permission_denied'
  | 'microphone_unavailable'
  | 'voice_isolation_unavailable'
  | 'capture_failed'
  | 'empty_audio'
  | 'hosted_model_required'
  | 'missing_provider_key'
  | 'provider_timeout'
  | 'provider_failed'
  | 'local_failed'
  | 'clipboard_failed'
  | 'insertion_failed'
  | 'history_write_failed'
  | 'not_implemented';

export type EchoSnapshot = {
  voiceIsolationActive?: boolean;
  nativeModifierAvailable?: boolean | null;
  mode: EchoMode;
  state: EchoState;
  transcriptionSource?: TranscriptionSource;
  localModel?: EchoSettings['localModel'];
  appleSpeechLocale?: string;
  activeProviderId: string;
  /** Present when the next recording goes to the live version of that model. */
  live?: true;
  activeShortcut: string;
  lastError?: EchoErrorCode;
  lastTranscript?: TranscriptRecord;
};

/** Outcome of an explicit saved-key search; it never carries the key. */
export type ProviderKeySearchOutcome = 'found' | 'not_found' | 'invalid' | 'unavailable' | 'already_saved' | 'save_failed';

/** Outcome of deleting a saved key. `unconfirmed` means the key may still be in the credential store. */
export type ProviderKeyDeletion = 'deleted' | 'not_found' | 'unconfirmed';

/** What the selected model receives of the Phrasebook and custom prompt. Local has no provider. */
export type PhrasebookFit = { providerId: ProviderId | null; live?: true; saved: number; sent: number; promptCut: boolean };

export type PartialTranscriptStatus = 'retrying' | 'gap' | 'recovered';

/** Half-open UTF-16 ranges within bounded, complete word tails. */
export type PreviewCorrections = {
  baseOrdinal?: number;
  tailStart: number;
  edits: { start: number; end: number; fromStart?: number; fromEnd?: number }[];
};

/** A hosted model made or confirmed the finished text, and the text goes when this `activation` of it ends. The overlay can
 * show the text from `tailStart` on, in UTF-16 units. */
export type HostedFinal = { activation: number; tailStart: number };

/** What the overlay needs to show that text before its delivery. */
export type HostedFinalDisplay = HostedFinal & {
  /** Delays the delivery until `painted` settles, or until the runtime has waited long enough. Only the first promise counts, and
   * only while the event is sent. `withdraw` runs when the wait is over, before the delivery. Words that no frame has shown by
   * then must not come up any more.
   *
   * The overlay calls the returned function once the text does not show any more, or cannot. That ends the wait at once, whoever
   * asked for it. It never says that the text was seen. Without `painted` the call delays nothing and only returns that function. */
  awaitPaint(painted?: Promise<unknown>, withdraw?: () => void): () => void;
  /** Resolves once the delivery is over, however it went. */
  settled: Promise<unknown>;
};

export type PartialTranscriptProjection = {
  corrections?: PreviewCorrections;
  canCorrect?: boolean;
  /** Present on full snapshots, even with no emphasis. Half-open UTF-16 offsets. */
  changedWords?: { start: number; end: number }[];
  /** `text` is a correction of the speech, from a hosted model. This activation of the model made it, and the text goes when
   * that one ends. */
  activation?: number;
  status?: PartialTranscriptStatus;
  /** Piece the status describes; text ordering still follows `ordinal`. */
  statusOrdinal?: number;
  dictationId: string;
  ordinal: number;
  text: string;
  eligible: boolean;
  phase: 'active' | 'completed' | 'cleared';
  /** A local model took this Hosted dictation over. No Hosted text follows. */
  fallback?: 'pending' | 'running';
};

export type DictationActions = {
  pendingJob?: number;
  /** `fallback` marks the retry of a local model that had replaced a failed provider. */
  recovery?: { id: number; secondsRemaining: number; count: number; interrupted?: boolean; historyOnly?: boolean; fallback?: boolean };
};

export const LEVEL_LIFETIME_MS = 150;

export type RepeatOutcome = 'pasted' | 'copied' | 'empty' | 'history_unavailable' | 'busy'
  | 'target_unavailable' | 'cancelled' | 'clipboard_failed' | 'insertion_failed';

/** Why the local fallback of a Hosted dictation produced no text. */
export type FallbackFailure = 'unavailable' | 'failed';

/** A finished result as native named it: the sequence of that snapshot, its transcript id, and whether a local fallback produced it. */
export type NamedResult = { sequence: number; id: string; fallback: boolean };

/** What an overlay that reloads itself hands on, never any text: the sequence of the state it holds, and by rising sequence the
 * results that can still own a state. */
export type CarriedState = { sequence?: number; namings: readonly NamedResult[] };

/** Why a hosted AI Correction left a delivered text as it was. */
export type CorrectionNotice = 'timeout' | 'skipped';

export type EchoRuntimeEvent =
  | { type: 'recording_level'; intentId: string; sessionId: string; measuredAtMs: number; level: number | null }
  | ({ type: 'dictation_actions_changed' } & DictationActions)
  /** `owner` is the result this state belongs to by the native order, also when the state no longer names it. */
  | { type: 'state_changed'; snapshot: EchoSnapshot; owner?: NamedResult }
  | { type: 'hands_free_changed'; active: boolean }
  | { type: 'recording_progress'; microphoneFallback?: boolean; intentId: string; sessionId: string; elapsedMs: number; limitMs: number }
  /** `captureReplaced` once, as another capture of the same dictation takes over from one that can still be recovered. */
  | { type: 'partial_transcript_changed'; projection: PartialTranscriptProjection; captureReplaced?: true }
  /** The company that is slow to answer a request of the dictation on screen, or none. Only the overlay hears of it. */
  | { type: 'hosted_wait_changed'; company?: KeyProvider }
  | { type: 'transcript_completed'; recovered?: { saved: boolean }; transcript: TranscriptRecord; dictationId?: string; corrections?: PreviewCorrections;
      hostedFinal?: HostedFinalDisplay }
  /** Another result is the newest one native named, or a late name changed the `owner` of the state sent last. The name of the
   * newest result comes before the state that shows it, or after a newer state overtook that. Without a `result` the
   * ones named so far were carried over a reload and proved wrong. */
  | { type: 'result_named'; result?: NamedResult; owner?: NamedResult }
  /** The text of a local fallback was delivered, and its dictation was not canceled meanwhile. */
  | { type: 'fallback_delivered'; transcript: TranscriptRecord; dictationId: string }
  /** The text was pasted or copied without its AI Correction. Only the overlay hears of it. `activation` numbers the time
   * that the model was on, by rising order. */
  | { type: 'correction_notice'; notice: CorrectionNotice; transcriptId: string; dictationId: string; activation?: number }
  /** The model was turned off or switched, or lost its key. This activation and every earlier one ended. It can come before
   * the notice of a dictation that used it. */
  | { type: 'correction_ended'; activation: number }
  | { type: 'history_changed'; recordId?: string }
  | { type: 'credentials_updated' }
  | { type: 'settings_changed' }
  | { type: 'repeat_result'; outcome: RepeatOutcome }
  | { type: 'recycle_requested'; carried?: CarriedState }
  | { type: 'error'; code: EchoErrorCode; message: string; interrupted?: boolean; fallback?: FallbackFailure };

export type DestinationConsent = {
  revision: number;
  from: 'local';
  fromLocalModel: EchoSettings['localModel'];
  fromAppleSpeechLocale?: string;
  discardRetries: true;
} & (
  | { to: 'hosted'; providerId: ProviderId; keySaved: boolean }
  | { to: 'local'; toLocalModel: EchoSettings['localModel']; toAppleSpeechLocale?: string }
);

export type DestinationChange = { revision: number; consent?: DestinationConsent };

export interface EchoRuntime {
  getSettingsRevision?(): number;
  mode: EchoMode;
  kind: 'tauri';
  startRecording(): Promise<EchoSnapshot>;
  stopRecording(): Promise<EchoSnapshot>;
  cancelRecording(pendingJob?: number): Promise<EchoSnapshot>;
  resolveInterruption(id: number, action: 'recover' | 'discard'): Promise<void>;
  retryLocal(id: number): Promise<void>;
  dismissLocal(id: number): Promise<void>;
  copyTranscript(id: string): Promise<void>;
  /** Copies the entry's text before AI Correction, as the list gave it. */
  copyOriginalText(entry: HistoryEntry): Promise<void>;
  listHistory(limit: number): Promise<HistoryEntry[]>;
  getHistoryCount(): Promise<number>;
  deleteTranscript(id: string): Promise<number>;
  clearHistory(): Promise<number>;
  previewHistoryRetention(retentionDays: number | undefined): Promise<{
    deleteCount: number;
    retainCount: number;
  }>;
  getSettings(): Promise<EchoSettings>;
  updateSettings(patch: Partial<EchoSettings>, change?: DestinationChange): Promise<EchoSettings>;
  getPhrasebookFit(): Promise<PhrasebookFit>;
  getSnapshot(): Promise<EchoSnapshot>;
  subscribe(listener: (event: EchoRuntimeEvent) => void): () => void;
  listMicrophoneInputs(): Promise<MicrophoneInput[]>;
  getDesktopPermissions(): Promise<DesktopPermissions>;
  requestDesktopPermission(kind: PermissionKind): Promise<DesktopPermissions>;
  openDesktopPermissionSettings(kind: PermissionKind): Promise<void>;
  probeProviderKey(params: {
    providerId: ProviderId;
  }): Promise<{ ok: true; providerId: string; providerModel: string; timings: { backendMs: number } }>;
  /** Deletes the key of a removed model. The key editor removes every other key. */
  deleteProviderApiKey(providerId: RetiredAccount): Promise<ProviderKeyDeletion>;
  findProviderApiKey(providerId: ProviderId): Promise<ProviderKeySearchOutcome>;
  getProviderApiKeyPresence(): Promise<Record<ProviderId, boolean>>;
  dispose(): void | Promise<void>;
}
