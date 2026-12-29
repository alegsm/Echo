import { expect, test } from 'bun:test';
import { defaultSettings } from '../src/lib/core/settings';
import type { EchoRuntimeEvent, EchoSnapshot } from '../src/lib/core/types';
import { createDesktopRuntime } from '../src/lib/runtime/desktop/desktop-runtime';
import type { NativeCaptureBoundary } from '../src/lib/runtime/desktop/native-capture-client';
import type { ArtifactProof, NativeTranscriptionResult } from '../src/lib/runtime/desktop/native-transcription-client';

const settle = async () => { for (let i = 0; i < 40; i++) await Promise.resolve(); };

// Keep: a Hosted recording that a local model finished is one successful dictation for the
// overlay. It is delivered once, with its own proof, and offers no retry.
test('a Hosted recording finished by the local fallback is delivered once', async () => {
  const invoked: { command: string; request: unknown }[] = [];
  const events: EchoRuntimeEvent[] = [];
  const listeners = new Map<string, (payload: unknown) => void>();
  let sequence = 0;
  let finish: (value: NativeTranscriptionResult) => void = () => { throw new Error('No job is running'); };
  const snapshot = (state: EchoSnapshot['state']) => ({
    sequence: ++sequence, snapshot: { mode: 'desktop' as const, state, activeShortcut: 'Fn',
      transcriptionSource: 'hosted' as const, activeProviderId: defaultSettings.providerId }
  });
  const boundary: NativeCaptureBoundary = {
    async invoke<T>(command: string, args?: Record<string, unknown>) {
      const request = args?.request as ArtifactProof;
      invoked.push({ command, request });
      let value: unknown;
      switch (command) {
        case 'get_desktop_runtime_snapshot': value = snapshot('idle'); break;
        case 'get_persisted_settings':
          value = { revision: 1, settings: { ...defaultSettings, transcriptionSource: 'hosted',
            hostedFallback: { model: 'parakeet-v3-q8-0' } } };
          break;
        case 'start_audio_capture':
          value = { ...request, sessionId: 'session' };
          listeners.get('echo-desktop-state')?.(snapshot('recording'));
          break;
        case 'stop_audio_capture': value = { ...request, artifactId: 'artifact' }; break;
        case 'transcribe_audio_artifact':
          value = new Promise<NativeTranscriptionResult>(resolve => { finish = resolve; });
          break;
        case 'deliver_transcript': value = 'pasted'; break;
        case 'report_transcript_delivery': break;
        default: throw new Error(command);
      }
      return value as T;
    },
    async listen<T>(name: string, receive: (event: { payload: T }) => void) {
      listeners.set(name, payload => receive({ payload: payload as T }));
      return () => { listeners.delete(name); };
    }
  };
  const runtime = createDesktopRuntime({ boundary, hotkeyOwner: true,
    hotkeyBoundary: { listenFn: async () => () => {}, register: async () => {}, unregister: async () => {}, setFnCaptureEnabled: async () => {} },
    syncDiagnostics: async () => {}
  });
  try {
    runtime.subscribe(event => { events.push(event); });
    await runtime.getSettings();
    await runtime.startRecording();
    const stopped = runtime.stopRecording();
    await settle();
    const job = invoked.find(call => call.command === 'transcribe_audio_artifact')!.request as ArtifactProof;
    for (const state of ['fallback_pending', 'fallback_running']) {
      listeners.get('echo-stt-job')!({ intentId: job.intentId, sessionId: job.sessionId, state });
    }
    await settle();
    expect(invoked.map(call => call.command)).not.toContain('deliver_transcript');

    finish({ jobSequence: 1, snapshot: snapshot('done'), persistence: { saved: true },
      delivery: { pasteAfterTranscription: true, restoreClipboard: true },
      transcript: { id: 'transcript', text: 'Local words', createdAt: '', durationMs: 300, source: 'desktop',
        providerId: 'local', providerModel: 'parakeet-v3-q8-0', fallbackFrom: defaultSettings.providerId,
        timings: { recordingMs: 300, blobReadyMs: 0, stopToTranscriptMs: 10, uploadMs: 0 },
        audio: { byteSize: 20, mimeType: 'audio/wav' }, insertionMode: 'manual' } });
    await stopped;
    await settle();

    const deliveries = invoked.filter(call => call.command === 'deliver_transcript');
    expect(deliveries).toHaveLength(1);
    expect(deliveries[0].request).toMatchObject({ proof: { ...job, transcriptId: 'transcript' } });
    const completed = events.filter(event => event.type === 'transcript_completed');
    expect(completed.map(event => event.transcript)).toMatchObject([
      { id: 'transcript', text: 'Local words', providerId: 'local', fallbackFrom: defaultSettings.providerId }
    ]);
    expect(events.some(event => event.type === 'error')).toBeFalse();
    expect(events.some(event => event.type === 'dictation_actions_changed' && event.recovery)).toBeFalse();
    expect(invoked.filter(call => call.command === 'transcribe_audio_artifact')).toHaveLength(1);
  } finally { await runtime.dispose(); }
});
