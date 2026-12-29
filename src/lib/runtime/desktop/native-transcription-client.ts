import type { TranscriptRecord } from '#lib/core/transcript.ts';
import type { CorrectionNotice, EchoSnapshot, HostedFinal, PreviewCorrections } from '#lib/core/types.ts';
import type { NativeCaptureBoundary } from '#lib/runtime/desktop/native-capture-client.ts';

export type ArtifactProof = {
  artifactId: string;
  intentId: string;
  sessionId: string;
};

type SttJobErrorCode =
  | 'local_failed' | 'invalid_job' | 'job_canceled' | 'too_many_jobs' | 'unsupported_provider'
  | 'hosted_model_required' | 'missing_provider_key' | 'credential_unavailable' | 'provider_credential_rejected'
  | 'artifact_not_found' | 'artifact_expired' | 'artifact_busy' | 'invalid_audio'
  | 'provider_timeout' | 'provider_failed' | 'provider_invalid_response'
  | 'provider_empty_transcript' | 'provider_silence' | 'provider_low_confidence' | 'history_write_failed';

type SttJobError = {
  code: SttJobErrorCode;
  message: string;
  retryable: boolean;
  /** Why the local fallback of a Hosted recording produced no text. */
  fallback?: 'unavailable' | 'failed';
  recovery?: { token: string; expiresInMs: number; destinationEpoch: number; fallback?: boolean };
  stage: 'local' | 'settings' | 'credential' | 'artifact' | 'provider' | 'history';
};

export type NativeTranscriptionResult = {
  corrections?: PreviewCorrections;
  correctionNotice?: CorrectionNotice;
  /** Comes with the notice, which is void once native reports the end of this activation. */
  correctionActivation?: number;
  /** Only for the overlay, and only while that answer still counts. */
  hostedFinal?: HostedFinal;
  delivery: { pasteAfterTranscription: boolean; restoreClipboard: boolean };
  jobSequence: number;
  persistence: { errorCode?: 'history_write_failed'; saved: boolean };
  snapshot: { sequence: number; snapshot: EchoSnapshot };
  transcript: TranscriptRecord;
};

type TranscriptDeliveryReport = {
  errorCode?: 'clipboard_failed' | 'insertion_failed';
  intentId: string;
  insertionMode: 'pasted' | 'copied' | 'failed';
  sessionId: string;
  transcriptId: string;
};

/** Starts native-owned transcription and history persistence using artifact identity only. */
export function createNativeTranscriptionClient(boundary: Pick<NativeCaptureBoundary, 'invoke'>) {
  return {
    transcribe(proof: ArtifactProof) {
      return boundary.invoke<NativeTranscriptionResult>('transcribe_audio_artifact', { request: proof });
    },
    recoverInterrupted(proof: ArtifactProof, token: string) {
      return boundary.invoke<NativeTranscriptionResult>('recover_interrupted_dictation', {
        action: 'recover', request: { ...proof, token }
      });
    },
    discardInterrupted(proof: ArtifactProof, token: string) {
      return boundary.invoke<void>('recover_interrupted_dictation', {
        action: 'discard', request: { ...proof, token }
      });
    },
    retryLocal(proof: ArtifactProof, token: string) {
      return boundary.invoke<NativeTranscriptionResult>('retry_local_dictation', { request: { ...proof, token } });
    },
    dismissLocal(proof: ArtifactProof, token: string) {
      return boundary.invoke<void>('dismiss_local_dictation', { request: { ...proof, token } });
    },
    cancel(sessionId: string, intentId: string) {
      return boundary.invoke<{
        canceled: boolean;
        snapshot: { sequence: number; snapshot: EchoSnapshot };
      }>(
        'cancel_transcription_job',
        { request: { sessionId, intentId } }
      );
    },
    reportDelivery(report: TranscriptDeliveryReport) {
      return boundary.invoke<{
        historyRevision: number;
        transcript: { record: TranscriptRecord; revision: number };
      }>('report_transcript_delivery', { request: report });
    }
  };
}

export type NativeTranscriptionClient = ReturnType<typeof createNativeTranscriptionClient>;

export function isSttJobError(error: unknown): error is SttJobError {
  if (!error || typeof error !== 'object') return false;
  return 'code' in error && typeof error.code === 'string' &&
    'message' in error && typeof error.message === 'string' &&
    'retryable' in error && typeof error.retryable === 'boolean' &&
    'stage' in error && typeof error.stage === 'string';
}
