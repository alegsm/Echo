import type { CaptureEvent, NativeCaptureBoundary } from '#lib/runtime/desktop/native-capture-client.ts';
import type { PartialTranscriptProjection } from '#lib/core/types.ts';

type PartialTranscript = Pick<PartialTranscriptProjection, 'dictationId' | 'ordinal' | 'text' | 'status' | 'changedWords' | 'corrections' | 'canCorrect'>;
/** The words of a recording that is sent while the user speaks. Each one replaces all of the text before it. */
type LivePreview = Required<Pick<PartialTranscript, 'dictationId' | 'ordinal' | 'text' | 'changedWords'>>
  & { live: true; sessionId: string; jobSequence: number };
type JobEvent = { intentId: string; sessionId?: string; jobSequence?: number; state: string };

/** Retains overlay preview text; final transcript delivery uses a separate path. */
export function createPartialTranscriptState(onChanged: (projection: PartialTranscriptProjection) => void = () => undefined) {
  let current: PartialTranscript | undefined;
  let projection: PartialTranscriptProjection | undefined;
  let isDisposed = false;
  let captureSequence = -1;
  let nativeCaptureId: string | undefined;
  // The native identity of the projected dictation. An event of another session or job changes nothing.
  let job: { sessionId?: string; sequence?: number; ended?: boolean } = {};
  // Live words may still arrive after the user stopped, and the preview no longer follows them.
  let hasStopped = false;
  const unlisteners: (() => void)[] = [];

  function clear(dictationId: string | undefined = projection?.dictationId, phase: 'completed' | 'cleared' = 'cleared') {
    if (isDisposed || !projection || projection.dictationId !== dictationId) return;
    job.ended = true;
    if (projection.phase === 'cleared' || projection.phase === phase) return;
    current = undefined;
    publish({ ...projection, text: '', changedWords: undefined, corrections: undefined, canCorrect: undefined, fallback: undefined, phase });
  }

  function applyJob({ intentId, sessionId, jobSequence: sequence, state }: JobEvent) {
    if (!projection || projection.dictationId !== intentId) return;
    if (job.sessionId && sessionId && sessionId !== job.sessionId) return;
    if (state === 'transcribing') {
      // A retry is a later job of the same dictation. A dictation that ended before its first job has none.
      if (sequence === undefined || (job.sequence === undefined ? job.ended : sequence <= job.sequence)) return;
      job = { sessionId, sequence };
      return;
    }
    if (job.sequence !== undefined && sequence !== undefined && sequence !== job.sequence) return;
    if (['failed', 'canceled', 'completed'].includes(state)) {
      clear(intentId, state === 'completed' ? 'completed' : 'cleared');
    } else if (state === 'fallback_pending' || state === 'fallback_running') {
      // Native starts a job before it reports that job's fallback.
      if (job.ended || !sessionId || sequence === undefined || sequence !== job.sequence) return;
      current = undefined;
      publish({ dictationId: intentId, ordinal: projection.ordinal, text: '', eligible: projection.eligible, phase: 'active',
        fallback: state === 'fallback_pending' ? 'pending' : 'running' });
    }
  }

  function publish(next: PartialTranscriptProjection) {
    projection = next;
    onChanged(next);
  }

  function apply(event: PartialTranscript) {
    if (isDisposed || !current || event.dictationId !== current.dictationId) return;
    if (event.status) {
      publish({ ...projection!, status: event.status, statusOrdinal: event.ordinal, eligible: true });
      return;
    }
    if (event.ordinal <= current.ordinal) return;
    current = event.changedWords ? event : {
      canCorrect: event.canCorrect,
      corrections: event.corrections,
      dictationId: event.dictationId,
      ordinal: event.ordinal,
      text: [current.text, event.text.trim()].filter(Boolean).join(' ')
    };
    publish({ ...current, eligible: projection!.eligible, phase: 'active' });
  }

  function applyLive({ dictationId, sessionId, jobSequence, ordinal, text, changedWords }: LivePreview) {
    if (isDisposed || hasStopped || !current || dictationId !== current.dictationId || ordinal <= current.ordinal) return;
    // Native starts the job before it sends the first words of it.
    if (job.sequence === undefined || jobSequence !== job.sequence || sessionId !== job.sessionId) return;
    current = { dictationId, ordinal, text, changedWords };
    publish({ ...current, eligible: true, phase: 'active' });
  }

  async function listen<T>(boundary: NativeCaptureBoundary, name: string, listener: (event: T) => void) {
    const unlisten = await boundary.listen<T>(name, (event) => listener(event.payload));
    if (isDisposed) unlisten();
    else unlisteners.push(unlisten);
  }

  return {
    async start(boundary: NativeCaptureBoundary, onCapture?: (event: CaptureEvent) => void) {
      await listen<PartialTranscript | LivePreview>(boundary, 'echo-partial-transcript',
        (event) => 'live' in event ? applyLive(event) : apply(event));
      if (isDisposed) return;
      await listen<CaptureEvent>(boundary, 'echo-audio-capture', (event) => {
        if (event.sequence <= captureSequence) return;
        captureSequence = event.sequence;
        onCapture?.(event);
        nativeCaptureId = event.intentId ?? nativeCaptureId;
        if (event.sessionId && event.intentId === projection?.dictationId) job.sessionId ??= event.sessionId;
        if ((event.phase === 'stopping' || event.phase === 'idle') && nativeCaptureId === projection?.dictationId) hasStopped = true;
        if (event.phase === 'idle' && event.error && nativeCaptureId) clear(nativeCaptureId);
        if (event.outcome === 'segment_closed' && event.intentId === current?.dictationId && projection && !projection.eligible) {
          publish({ ...projection, eligible: true });
        }
        if (event.phase === 'idle') nativeCaptureId = undefined;
      });
      if (isDisposed) return;
      await listen<JobEvent>(boundary, 'echo-stt-job', applyJob);
    },
    begin(dictationId: string) {
      if (isDisposed) return;
      job = {};
      hasStopped = false;
      current = { dictationId, ordinal: -1, text: '' };
      publish({ ...current, eligible: false, phase: 'active' });
    },
    /** The user recovers this interrupted dictation. Its job may show its fallback until the dictation ends again. */
    reopen(dictationId: string) {
      if (projection?.dictationId === dictationId) job.ended = false;
    },
    apply,
    clear,
    get: () => current,
    getProjection: () => projection,
    dispose() {
      isDisposed = true;
      current = undefined;
      projection = undefined;
      for (const unlisten of unlisteners.splice(0)) unlisten();
    }
  };
}
