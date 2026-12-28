import type { CaptureEvent, NativeCaptureBoundary } from '#lib/runtime/desktop/native-capture-client.ts';
import type { PartialTranscriptProjection } from '#lib/core/types.ts';

type PartialTranscript = Pick<PartialTranscriptProjection, 'dictationId' | 'ordinal' | 'text' | 'status' | 'changedWords' | 'corrections' | 'canCorrect' | 'activation'>;
/** The words of a recording that is sent while the user speaks. Each one replaces all of the text before it. */
type LivePreview = Required<Pick<PartialTranscript, 'dictationId' | 'ordinal' | 'text' | 'changedWords'>>
  & { live: true; sessionId: string; jobSequence: number };
/** All of the text of a recording whose drafts a hosted model corrects. `revision` counts the changes of the speech, so it says
 * which speech an edit was made of. Only an edit has an `activation`. */
type DraftPreview = Omit<PartialTranscript, 'activation'>
  & { live?: true; sessionId: string; jobSequence: number; draft: { revision: number; activation?: number } };
/** Native names the capture and the job of a delta, a snapshot or a status too. */
type PieceEvent = PartialTranscript & { sessionId?: string; jobSequence?: number };
type JobEvent = { intentId: string; sessionId?: string; jobSequence?: number; state: string };

/** Retains overlay preview text; final transcript delivery uses a separate path. */
export function createPartialTranscriptState(onChanged: (projection: PartialTranscriptProjection) => void = () => undefined) {
  let current: PartialTranscript | undefined;
  let projection: PartialTranscriptProjection | undefined;
  let isDisposed = false;
  let captureSequence = -1;
  let nativeCaptureId: string | undefined;
  let nativeSessionId: string | undefined;
  // The native identity of the projected dictation. An event of another session or job changes nothing.
  let job: { sessionId?: string; sequence?: number; ended?: 'completed' | 'cleared'; showsFinal?: boolean } = {};
  // Live words may still arrive after the user stopped, and the preview no longer follows them.
  let hasStopped = false;
  // The user let go, which native has yet to hear. No draft may follow.
  let hasReleased = false;
  // The speech of the last draft, also while the projection shows its edit. A job keeps to the route of its first draft.
  let base: { revision: number; isLive: boolean; speech: PartialTranscript } | undefined;
  // The running capture has finished a piece of speech. Only this lets a Regular draft show, whatever a status says.
  let hasClosedSegment = false;
  // Captures of this dictation that a later one replaced. Nothing that still arrives of them counts.
  const replacedSessions = new Set<string>();
  // Activations count up through every recording, and the end of one can overtake its edits.
  let endedActivation = 0;
  const unlisteners: (() => void)[] = [];

  function clear(dictationId: string | undefined = projection?.dictationId, phase: 'completed' | 'cleared' = 'cleared') {
    if (isDisposed || !projection || projection.dictationId !== dictationId) return;
    if (job.ended !== 'cleared') job.ended = phase;
    // The finished text of a retry comes up over a preview that the failure before it has cleared, and has to go as well.
    const withdraws = phase === 'cleared' && job.showsFinal;
    if (!withdraws && (projection.phase === 'cleared' || projection.phase === phase)) return;
    if (withdraws) job.showsFinal = false;
    current = base = undefined;
    publish({ ...projection, text: '', changedWords: undefined, corrections: undefined, canCorrect: undefined, activation: undefined,
      fallback: undefined, phase });
  }

  /** The text of another job or capture counts from the start. A notice on screen has its own time and stays. */
  function restart(dictationId: string) {
    base = undefined;
    current = { dictationId, ordinal: -1, text: '' };
    publish({ ...current, eligible: hasClosedSegment, phase: 'active' });
  }

  function replaceCapture(sessionId: string) {
    replacedSessions.add(job.sessionId!);
    if (job.showsFinal) publish({ ...projection!, phase: 'cleared' });
    job = { sessionId, ended: job.ended };
    hasStopped = hasReleased = hasClosedSegment = false;
    if (current) restart(current.dictationId);
  }

  function applyJob({ intentId, sessionId, jobSequence: sequence, state }: JobEvent) {
    if (!projection || projection.dictationId !== intentId) return;
    if (job.sessionId && sessionId && sessionId !== job.sessionId) return;
    if (state === 'transcribing') {
      // A retry is a later job of the same dictation. A dictation that ended before its first job has none.
      if (sequence === undefined || (job.sequence === undefined ? job.ended : sequence <= job.sequence)) return;
      job = { sessionId, sequence };
      if (current && base) restart(intentId);
      return;
    }
    if (job.sequence !== undefined && sequence !== undefined && sequence !== job.sequence) return;
    if (['failed', 'canceled', 'completed'].includes(state)) {
      clear(intentId, state === 'completed' ? 'completed' : 'cleared');
    } else if (state === 'fallback_pending' || state === 'fallback_running') {
      // Native starts a job before it reports that job's fallback.
      if (job.ended || !sessionId || sequence === undefined || sequence !== job.sequence) return;
      current = base = undefined;
      publish({ dictationId: intentId, ordinal: projection.ordinal, text: '', eligible: projection.eligible, phase: 'active',
        fallback: state === 'fallback_pending' ? 'pending' : 'running' });
    }
  }

  function publish(next: PartialTranscriptProjection) {
    projection = next;
    onChanged(next);
  }

  function apply(event: PieceEvent) {
    if (isDisposed || !current || event.dictationId !== current.dictationId) return;
    if ((event.sessionId && job.sessionId && event.sessionId !== job.sessionId)
      || (event.jobSequence !== undefined && job.sequence !== undefined && event.jobSequence < job.sequence)) return;
    if (event.status) {
      // The notice shows either way. Without drafts it has always let the text show as well.
      publish({ ...projection!, status: event.status, statusOrdinal: event.ordinal, eligible: base ? projection!.eligible : true });
      return;
    }
    // A delta has no place in a draft, which is always the whole text.
    if (base || event.ordinal <= current.ordinal) return;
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
    if (isDisposed || hasStopped || !current || base || dictationId !== current.dictationId || ordinal <= current.ordinal) return;
    // Native starts the job before it sends the first words of it.
    if (job.sequence === undefined || jobSequence !== job.sequence || sessionId !== job.sessionId) return;
    current = { dictationId, ordinal, text, changedWords };
    publish({ ...current, eligible: true, phase: 'active' });
  }

  /** Shows newer speech, or an edit in place of exactly the speech it was made of. Its ordinal alone proves neither. */
  function applyDraft({ dictationId, sessionId, jobSequence, live, draft, ordinal, text, changedWords, corrections, canCorrect }: DraftPreview) {
    if (isDisposed || hasStopped || hasReleased || !current || dictationId !== current.dictationId || dictationId !== nativeCaptureId
      || !sessionId || sessionId !== nativeSessionId || sessionId !== job.sessionId || jobSequence === undefined || jobSequence !== job.sequence
      || ordinal <= current.ordinal || !Number.isSafeInteger(draft?.revision) || draft.revision < 0 || !changedWords) return;
    const { revision, activation } = draft;
    const isLive = live === true;
    if (base && isLive !== base.isLive) return;
    if (activation === undefined) {
      if (base && revision <= base.revision) return;
      // Source offsets count only against the text that the overlay shows. Without them the changed words still glow.
      const isShown = (corrections?.baseOrdinal ?? -1) === current.ordinal;
      current = { dictationId, ordinal, text, changedWords, ...(canCorrect !== undefined && { canCorrect }), ...(corrections && isShown && { corrections }) };
      base = { revision, isLive, speech: current };
    } else {
      if (!base || revision !== base.revision || ordinal !== base.speech.ordinal + 1
        || !Number.isSafeInteger(activation) || activation <= endedActivation) return;
      current = { ...base.speech, corrections: undefined, ordinal, text, changedWords, activation };
    }
    publish({ ...current, eligible: isLive || hasClosedSegment, phase: 'active' });
  }

  async function listen<T>(boundary: NativeCaptureBoundary, name: string, listener: (event: T) => void) {
    const unlisten = await boundary.listen<T>(name, (event) => listener(event.payload));
    if (isDisposed) unlisten();
    else unlisteners.push(unlisten);
  }

  return {
    async start(boundary: NativeCaptureBoundary, onCapture?: (event: CaptureEvent) => void) {
      await listen<PieceEvent | LivePreview | DraftPreview>(boundary, 'echo-partial-transcript',
        (event) => 'draft' in event ? applyDraft(event) : 'live' in event ? applyLive(event) : apply(event));
      if (isDisposed) return;
      await listen<CaptureEvent>(boundary, 'echo-audio-capture', (event) => {
        if (event.sequence <= captureSequence) return;
        captureSequence = event.sequence;
        const { intentId, sessionId } = event;
        // The runtime still knows this dictation by its first capture, whose late end would end the one that runs.
        if (sessionId && replacedSessions.has(sessionId)) return;
        onCapture?.(event);
        const isOver = event.phase === 'stopping' || event.phase === 'idle';
        const isProjected = Boolean(intentId) && intentId === projection?.dictationId;
        const isReplaced = isProjected && Boolean(sessionId && job.sessionId && sessionId !== job.sessionId);
        // The late end of one capture does not end another that runs.
        if (isOver && (isReplaced || (intentId && !isProjected && nativeCaptureId === projection?.dictationId))) return;
        if (intentId) [nativeCaptureId, nativeSessionId] = [intentId, sessionId ?? undefined];
        if (isReplaced) replaceCapture(sessionId!);
        else if (isProjected && sessionId) job.sessionId ??= sessionId;
        if (isOver && nativeCaptureId === projection?.dictationId) hasStopped = true;
        if (event.phase === 'idle' && event.error && nativeCaptureId) clear(nativeCaptureId);
        if (event.outcome === 'segment_closed' && event.intentId === current?.dictationId && projection) {
          hasClosedSegment = true;
          // A status beside the hidden draft has shown its notice already.
          if (!projection.eligible) publish({ ...projection, status: undefined, statusOrdinal: undefined, eligible: true });
        }
        if (event.phase === 'idle') nativeCaptureId = undefined;
      });
      if (isDisposed) return;
      await listen<JobEvent>(boundary, 'echo-stt-job', applyJob);
    },
    begin(dictationId: string) {
      if (isDisposed) return;
      job = {};
      hasStopped = hasReleased = hasClosedSegment = false;
      replacedSessions.clear();
      restart(dictationId);
    },
    /** The user recovers this interrupted dictation. Its job may show its fallback until the dictation ends again. */
    reopen(dictationId: string) {
      if (projection?.dictationId === dictationId) job.ended = undefined;
    },
    /** Whether the finished text of this job may take the preview over, which it then does. Nothing may have canceled or replaced
     * the job, and a retry of a dictation that failed has a newer job of its own. */
    claimPreview({ intentId, sessionId }: { intentId: string; sessionId: string }, jobSequence: number, activation: number) {
      const isOwn = projection?.dictationId === intentId && activation > endedActivation && job.ended !== 'cleared'
        && !replacedSessions.has(sessionId) && (job.sessionId ?? sessionId) === sessionId
        && (job.sequence ?? (projection.phase === 'cleared' ? undefined : jobSequence)) === jobSequence;
      if (isOwn) job.showsFinal = true;
      return isOwn;
    },
    /** The user ends the recording. */
    stop() { hasReleased = true; },
    /** This activation of a hosted model and every earlier one ended, and what they made must not show any more. While the user
     * still speaks, the speech takes its place at once. Native leaves an ordinal free for that. */
    correctionEnded(activation: number) {
      endedActivation = Math.max(endedActivation, activation);
      if (isDisposed || !current || !base || (current.activation ?? Infinity) > endedActivation) return;
      const { corrections: _, ...speech } = base.speech;
      current = { ...speech, ordinal: speech.ordinal + 2, text: hasStopped || hasReleased ? '' : speech.text, changedWords: [] };
      publish({ ...current, eligible: projection!.eligible, phase: 'active' });
    },
    apply,
    clear,
    get: () => current,
    getProjection: () => projection,
    dispose() {
      isDisposed = true;
      current = base = undefined;
      projection = undefined;
      for (const unlisten of unlisteners.splice(0)) unlisten();
    }
  };
}
