import { hostedModelRequired, voiceIsolationError, type EchoErrorCode } from '#lib/core/types.ts';
import { isNativeCaptureError, type CaptureEvent } from '#lib/runtime/desktop/native-capture-client.ts';
import { isSttJobError } from '#lib/runtime/desktop/native-transcription-client.ts';

export function runtimeErrorCode(error: unknown): EchoErrorCode {
  if (hasEchoErrorCode(error)) return error.code;
  if (isNativeCaptureError(error)) {
    if (error.code === 'voice_isolation_unavailable' || error.code === 'hosted_model_required') return error.code;
    if (error.code === 'microphone_permission_denied') return 'microphone_permission_denied';
    // Matches capture_error in src-tauri/src/services/runtime.rs, which classifies capture events.
    if (error.code === 'microphone_unavailable' || error.code === 'device_unavailable') return 'microphone_unavailable';
    if (error.code === 'recording_too_short' || error.code === 'low_signal') return 'empty_audio';
    return 'capture_failed';
  }
  if (isSttJobError(error)) {
    if (error.code === 'provider_silence' || error.code === 'invalid_audio') return 'empty_audio';
    if (error.code === 'local_failed' || error.code === 'hosted_model_required') return error.code;
    if (error.code === 'missing_provider_key' || error.code === 'provider_credential_rejected') return 'missing_provider_key';
    if (error.code === 'provider_timeout') return 'provider_timeout';
    if (error.code === 'history_write_failed') return 'history_write_failed';
  }
  return 'provider_failed';
}

export function interruptionMessage(code: CaptureEvent['error']) {
  if (code === 'recording_too_short') return 'Recording interrupted. Too short to recover.';
  if (code === 'low_signal') return 'Recording interrupted. No speech to recover.';
  if (code === 'voice_isolation_unavailable') return 'Recording interrupted. Voice isolation failed.';
  return 'Recording interrupted. Recovery unavailable.';
}

export function runtimeErrorMessage(error: unknown, code: EchoErrorCode) {
  if (isNativeCaptureError(error) && error.stage === 'interruption') return interruptionMessage(error.code);
  if (code === 'voice_isolation_unavailable') return voiceIsolationError;
  if (code === 'hosted_model_required') return hostedModelRequired;
  if (code === 'local_failed' && isSttJobError(error) && error.fallback === 'unavailable') {
    return 'The local fallback is unavailable. Check Transcription > Local models.';
  }
  if (code === 'local_failed') return 'Local transcription failed. Check Transcription > Local models.';
  if (isSttJobError(error)) return error.message;
  if (code === 'empty_audio') return 'No usable speech was captured.';
  if (code === 'microphone_permission_denied') return 'Microphone permission was denied. Open Settings to allow access.';
  if (code === 'microphone_unavailable') {
    if (isNativeCaptureError(error) && error.stage === 'permission_unconfirmed') return 'Microphone access could not be confirmed. Open Settings to check access.';
    if (isNativeCaptureError(error) && error.stage === 'permission') return 'Check microphone access in Settings > Permissions.';
    return 'Check your input in Settings > Microphone and try again.';
  }
  if (isNativeCaptureError(error) && error.code === 'microphone_busy') {
    return 'Dictation is using the microphone.';
  }
  if (isNativeCaptureError(error) && ['device_config_failed', 'stream_build_failed', 'stream_play_failed',
    'stream_invalidated', 'first_callback_timeout', 'stream_backend_error'].includes(error.code)) {
    return 'Could not start the microphone. Check Settings > Microphone and try again.';
  }
  return error instanceof Error ? error.message : 'Desktop runtime operation failed.';
}

function hasEchoErrorCode(error: unknown): error is { code: EchoErrorCode } {
  if (!error || typeof error !== 'object' || !('code' in error)) return false;
  return ['clipboard_failed', 'insertion_failed', 'history_write_failed', 'provider_failed']
    .includes(String(error.code));
}
