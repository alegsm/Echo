import { LEVEL_LIFETIME_MS, type RepeatOutcome } from '#lib/core/types.ts';

export type AudioLevel = {
  intentId: string;
  sessionId: string;
  sequence: number;
  measuredAtMs: number;
  level: number;
};

function validLevel(payload: unknown): payload is AudioLevel {
  if (!payload || typeof payload !== 'object') return false;
  const { intentId, sessionId, sequence, measuredAtMs, level } = payload as AudioLevel;
  if (!Number.isSafeInteger(measuredAtMs)) return false;
  const age = Date.now() - measuredAtMs;
  return typeof intentId === 'string' && !!intentId && typeof sessionId === 'string' && !!sessionId
    && Number.isSafeInteger(sequence) && sequence > 0
    && age >= 0 && age <= LEVEL_LIFETIME_MS
    && Number.isFinite(level) && level >= 0 && level <= 1;
}

export type CapturePurpose = 'push_to_talk';
type CapturePhase =
  | 'idle'
  | 'permission_pending'
  | 'opening'
  | 'waiting_for_first_callback'
  | 'recording'
  | 'stopping';

type CaptureErrorCode =
  | 'microphone_busy'
  | 'microphone_permission_denied'
  | 'microphone_unavailable'
  | 'voice_isolation_unavailable'
  | 'device_config_failed'
  | 'stream_build_failed'
  | 'stream_play_failed'
  | 'device_unavailable'
  | 'stream_invalidated'
  | 'buffer_underrun'
  | 'stream_backend_error'
  | 'first_callback_timeout'
  | 'recording_too_short'
  | 'low_signal'
  | 'pcm_memory_limit'
  | 'artifact_size_limit'
  | 'artifact_capacity_reached'
  | 'artifact_expired'
  | 'invalid_owner'
  | 'invalid_reservation'
  | 'session_not_found'
  | 'capture_cancelled'
  | 'coordinator_unavailable'
  | 'hosted_model_required'
  | 'update_installing';

type NativeCaptureError = {
  activePurpose: CapturePurpose | null;
  code: CaptureErrorCode;
  phase: CapturePhase;
  retryable: boolean;
  stage: string;
};

export type CaptureSession = {
  microphoneFallback?: boolean;
  /**
   * Native waits for `confirmLive`. A live recording holds all of its audio back until then. A Regular one
   * holds back only its AI Correction drafts.
   */
  liveConfirmationRequired?: true;
  channelCount: number;
  intentId: string;
  phase: 'recording';
  purpose: CapturePurpose;
  sampleFormat: string;
  sampleRate: number;
  sessionId: string;
};

export type AudioArtifact = {
  interrupted?: boolean;
  interruption?: { token: string; expiresInMs: number };
  artifactId: string;
  byteSize: number;
  channelCount: number;
  durationMs: number;
  mimeType: 'audio/wav';
  purpose: CapturePurpose;
  sampleRate: number;
  sessionId: string;
};

export type CaptureEvent = {
  interrupted?: boolean;
  microphoneFallback?: boolean;
  voiceIsolationActive?: boolean;
  elapsedMs: number;
  limitMs: number;
  artifactBytes: number;
  artifactCount: number;
  artifactId: string | null;
  callbackCount: number;
  error: CaptureErrorCode | null;
  hasObservedCallback: boolean;
  intentId: string | null;
  lastError: CaptureErrorCode | null;
  outcome: string;
  phase: CapturePhase;
  purpose: CapturePurpose | null;
  sampleCount: number;
  sequence: number;
  sessionId: string | null;
};

export type NativeCaptureBoundary = {
  invoke<T>(command: string, argumentsValue?: Record<string, unknown>): Promise<T>;
  listen<T>(event: string, listener: (event: { payload: T }) => void): Promise<() => void>;
};

/** One gesture in a recording that runs or still starts. The session is named once it is known. */
type RepeatGestureProof = { intentId: string; sessionId?: string; gestureId: string };

/** Typed renderer adapter for the metadata-only native audio coordinator. */
export function createNativeCaptureClient(boundary: NativeCaptureBoundary) {
  return {
    start: (purpose: CapturePurpose, intentId: string, armRepeat = false) =>
      boundary.invoke<CaptureSession>('start_audio_capture', { request: { purpose, intentId, ...(armRepeat && { armRepeat }) } }),
    repeat: (intentId: string, sessionId?: string) =>
      boundary.invoke<RepeatOutcome>('repeat_paste', { request: { intentId, sessionId } }),
    /** The first press went down. */
    armGesture: (gesture: RepeatGestureProof) =>
      boundary.invoke<'armed' | 'busy' | 'cancelled'>('repeat_paste', { request: { action: 'arm', ...gesture } }),
    /** The first press was a tap. Closes the microphone, and without a session discards the start of the recording. */
    stageGesture: (gesture: RepeatGestureProof) =>
      boundary.invoke<'staged' | 'discarded' | 'cancelled'>('repeat_paste', { request: { action: 'stage', ...gesture } }),
    /** The second press went down. Discards the recording and then repeats. */
    claimGesture: (gesture: RepeatGestureProof) =>
      boundary.invoke<RepeatOutcome>('repeat_paste', { request: { action: 'claim', ...gesture } }),
    /** Lets a live recording go. Native accepts it once, and only for the recording that runs. */
    confirmLive: (intentId: string, sessionId: string) =>
      boundary.invoke<void>('confirm_live_dictation', { request: { intentId, sessionId } }),
    stop: (sessionId: string, intentId: string) =>
      boundary.invoke<AudioArtifact>('stop_audio_capture', { request: { sessionId, intentId } }),
    cancel: (intentId: string, sessionId: string | undefined, reason: string) =>
      boundary.invoke<void>('cancel_audio_capture', { request: { intentId, sessionId, reason } }),
    async listenLevels(listener: (event: AudioLevel) => void) {
      return boundary.listen<unknown>('echo-audio-level', ({ payload }) => {
        if (validLevel(payload)) listener(payload);
      });
    },
    listen: (listener: (event: CaptureEvent) => void) =>
      boundary.listen<CaptureEvent>('echo-audio-capture', (event) => listener(event.payload))
  };
}

export type NativeCaptureClient = ReturnType<typeof createNativeCaptureClient>;

export function isNativeCaptureError(error: unknown): error is NativeCaptureError {
  if (!error || typeof error !== 'object') return false;
  return 'code' in error && typeof error.code === 'string' &&
    'phase' in error && typeof error.phase === 'string' &&
    'retryable' in error && typeof error.retryable === 'boolean' &&
    'stage' in error && typeof error.stage === 'string';
}
