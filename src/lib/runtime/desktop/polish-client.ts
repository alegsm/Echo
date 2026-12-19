import type { NativeCaptureBoundary } from './native-capture-client';

export type PolishError = 'unsupported_platform' | 'import_missing' | 'invalid_files' | 'installation_changed'
  | 'io_failed' | 'start_failed' | 'engine_lost' | 'busy' | 'stale_generation' | 'invalid_request';

export type PolishEnvelope = {
  sequence: number;
  generation: string;
  operationId: string | null;
  state: 'unavailable' | 'missing' | 'setting_up' | 'installed' | 'starting' | 'active' | 'stopping' | 'removing' | 'failed';
  selected: boolean;
  installed: boolean;
  progress: number | null;
  modelBytes: number;
  runtimeBytes: number;
  importLocation: string | null;
  errorCode: PolishError | null;
};

export function createPolishClient(boundary: NativeCaptureBoundary) {
  return {
    listen: (receive: (value: PolishEnvelope) => void) =>
      boundary.listen<PolishEnvelope>('echo-polish-status', event => receive(event.payload)),
    read: () => boundary.invoke<PolishEnvelope>('get_polish_status', {}),
    setup: (generation: string) => boundary.invoke<PolishEnvelope>('setup_onivo', { generation }),
    use: (generation: string) => boundary.invoke<PolishEnvelope>('use_onivo', { generation }),
    stop: (generation: string) => boundary.invoke<PolishEnvelope>('stop_onivo', { generation }),
    off: (generation: string) => boundary.invoke<PolishEnvelope>('turn_off_polish', { generation }),
    remove: (generation: string) => boundary.invoke<PolishEnvelope>('remove_onivo', { generation }),
    cancel: (operationId: string) => boundary.invoke<PolishEnvelope>('cancel_polish', { operationId })
  };
}

export type PolishClient = ReturnType<typeof createPolishClient>;
