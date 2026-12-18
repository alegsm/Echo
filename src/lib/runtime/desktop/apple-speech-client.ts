import type { NativeCaptureBoundary } from './native-capture-client';

export type AppleApproval = { locale: string; generation: string; revision: number };
export type AppleAsset = 'supported' | 'installed' | 'downloading' | 'unsupported';
export type AppleSnapshot = {
  sequence: number;
  availability: 'available' | 'unsupported' | 'unavailable' | 'failed';
  locales: Record<string, AppleAsset>;
  generation: string | null;
  revision: number | null;
  operation: { operationId: string; locale: string; phase: 'installing' | 'cancelling' | 'refreshing' } | null;
  outcome: 'installed' | 'cancelled' | 'failed' | 'full' | 'refused' | null;
};

export function createAppleSpeechClient(boundary: NativeCaptureBoundary) {
  return {
    listen: (receive: (status: AppleSnapshot) => void) =>
      boundary.listen<AppleSnapshot>('echo-apple-speech-status', event => receive(event.payload)),
    read: () => boundary.invoke<AppleSnapshot>('get_apple_speech_status'),
    install: (approval: AppleApproval) => boundary.invoke<AppleSnapshot>('install_apple_speech', { approval }),
    cancel: (operationId: string) => boundary.invoke<AppleSnapshot>('cancel_apple_speech_install', { operationId })
  };
}

export type AppleSpeechClient = ReturnType<typeof createAppleSpeechClient>;
