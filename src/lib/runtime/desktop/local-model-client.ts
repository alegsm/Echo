import type { parakeet, parakeetQ8 } from '#lib/core/settings.ts';
import type { NativeCaptureBoundary } from '#lib/runtime/desktop/native-capture-client.ts';

export type ModelId = typeof parakeet | typeof parakeetQ8;

export type ModelCatalog = {
  modelId: ModelId;
  source: string;
  revision: string;
  filename: string;
  bytes: number;
  sha256: string;
  languages: string[];
  notice: string;
  license: string;
};

export type ModelStatus = {
  state: 'missing' | 'partial' | 'discard_required' | 'downloading' | 'verifying' | 'cancelling'
    | 'present_unverified' | 'installed' | 'invalid' | 'unavailable';
  downloadedBytes: number;
  totalBytes: number;
  generation: string;
  operationId: string | null;
  error: 'unsafe_path' | 'conflict' | 'filesystem' | 'space' | 'http' | 'redirect'
    | 'protocol' | 'overflow' | 'incomplete' | 'network' | 'timeout' | 'checksum' | 'worker' | null;
};

export type EngineStatus = {
  modelId: ModelId | null;
  sequence: number;
  state: 'stopped' | 'loading' | 'running' | 'idle' | 'stopping' | 'failed';
  idleGeneration: number | null;
  footprintBytes: number | null;
};

export type ModelEnvelope = { modelId: ModelId; catalog?: ModelCatalog; sequence: number; engineAvailable: boolean; status: ModelStatus };

export function createLocalModelClient(boundary: NativeCaptureBoundary) {
  return {
    listenEngine: (receive: (value: EngineStatus) => void) =>
      boundary.listen<EngineStatus>('echo-local-engine-status', event => receive(event.payload)),
    engine: () => boundary.invoke<EngineStatus>('get_local_engine_status'),
    stop: (modelId: ModelId, idleGeneration: number) => boundary.invoke<EngineStatus>('stop_local_engine', { modelId, idleGeneration }),
    listen: (receive: (value: ModelEnvelope) => void) =>
      boundary.listen<ModelEnvelope>('echo-local-model-status', (event) => receive(event.payload)),
    read: (modelId: ModelId) => boundary.invoke<ModelEnvelope & { catalog: ModelCatalog }>('get_local_model_status', { modelId }),
    download: (modelId: ModelId) => boundary.invoke<ModelEnvelope>('download_local_model', { modelId }),
    verify: (modelId: ModelId) => boundary.invoke<ModelEnvelope>('verify_local_model', { modelId }),
    cancel: (modelId: ModelId, operationId: string) => boundary.invoke<ModelEnvelope>('cancel_local_model_download', { modelId, operationId }),
    discard: (modelId: ModelId, generation: string) => boundary.invoke<ModelEnvelope>('discard_local_model_partial', { modelId, generation }),
    remove: (modelId: ModelId, generation: string) => boundary.invoke<ModelEnvelope>('remove_local_model', { modelId, generation })
  };
}

export type LocalModelClient = ReturnType<typeof createLocalModelClient>;
