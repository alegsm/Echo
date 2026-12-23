import { expect, test } from 'bun:test';
import { runtimeErrorCode, runtimeErrorMessage } from '../src/lib/runtime/desktop/desktop-error';

// Merge: native code and stage select permission recovery without inventing denial.
// Contract: the classification matches capture_error in src-tauri/src/services/runtime.rs, so a
// rejected start and a capture event give the owner the same message for the same native code.
test.each([
  ['voice_isolation_unavailable', 'voice_isolation', 'voice_isolation_unavailable', 'Voice isolation unavailable. Try again or turn it off in Settings > Microphone.'],
  ['hosted_model_required', 'start', 'hosted_model_required', 'Choose a transcription model in Transcription > Hosted models.'],
  ['microphone_permission_denied', 'stream_build', 'microphone_permission_denied', 'Microphone permission was denied. Open Settings to allow access.'],
  ['microphone_unavailable', 'permission_unconfirmed', 'microphone_unavailable', 'Microphone access could not be confirmed. Open Settings to check access.'],
  ['microphone_unavailable', 'permission', 'microphone_unavailable', 'Check microphone access in Settings > Permissions.'],
  ['device_unavailable', 'default_config', 'microphone_unavailable', 'Check your input in Settings > Microphone and try again.'],
  ['device_unavailable', 'first_callback', 'microphone_unavailable', 'Check your input in Settings > Microphone and try again.']
] as const)('%s at %s becomes %s with its recovery message', (nativeCode, stage, code, message) => {
  const error = { code: nativeCode, phase: stage.startsWith('permission') ? 'permission_pending' : 'opening', retryable: true, stage };
  expect(runtimeErrorCode(error)).toBe(code);
  expect(runtimeErrorMessage(error, runtimeErrorCode(error))).toBe(message);
});
