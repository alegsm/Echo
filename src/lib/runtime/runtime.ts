import { createTauriRuntime } from './tauri-runtime';
import type { CarriedState, EchoRuntime } from '#lib/core/types.ts';

type EchoRuntimeOptions = {
  hotkeyOwner?: boolean;
  /** Only an overlay that reloaded itself passes this on. */
  carried?: CarriedState;
};

export function createEchoRuntime(options: EchoRuntimeOptions = {}): EchoRuntime {
  if (typeof window === 'undefined' || !window.__TAURI_INTERNALS__) {
    throw new Error('Echo requires the Tauri desktop app.');
  }
  return createTauriRuntime({ ...options, hotkeyOwner: options.hotkeyOwner ?? true });
}
