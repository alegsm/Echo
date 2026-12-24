import { createTauriRuntime } from './tauri-runtime';
import type { EchoRuntime, NamedResult } from '#lib/core/types.ts';

type EchoRuntimeOptions = {
  hotkeyOwner?: boolean;
  /** Only an overlay that reloaded itself passes this on. */
  carriedOwner?: NamedResult;
};

export function createEchoRuntime(options: EchoRuntimeOptions = {}): EchoRuntime {
  if (typeof window === 'undefined' || !window.__TAURI_INTERNALS__) {
    throw new Error('Echo requires the Tauri desktop app.');
  }
  return createTauriRuntime({ hotkeyOwner: options.hotkeyOwner ?? true, carriedOwner: options.carriedOwner });
}
