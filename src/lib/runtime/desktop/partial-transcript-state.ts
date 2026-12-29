import type { CaptureEvent, NativeCaptureBoundary } from '#lib/runtime/desktop/native-capture-client.ts';
import { isKeyProvider, type KeyProvider } from '#lib/core/settings.ts';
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
type SlowCorrection = { company: KeyProvider; activation: number };
/** Every slow request of one job. A later revision replaces all of it, and a field that is absent has nothing slow. */
type HostedWaitEvent = { intentId: string; sessionId: string; jobSequence: number; revision: number;
  speech?: KeyProvider; draft?: SlowCorrection; final?: SlowCorrection };
type JobEvent = { intentId: string; sessionId?: string; jobSequence?: number; state: string };

/** Retains overlay preview text; final transcript delivery uses a separate path. `endsWait`: this projection is also how the overlay
 * hears that nothing more follows for a company that was named. `captureReplaced`: this projection starts another capture of the
 * same dictation. No projection keeps that, so whoever asks for the current one later is not told. */
export function createPartialTranscriptState(
  onChanged: (projection: PartialTranscriptProjection, endsWait: boolean, captureReplaced?: true) => void = () => undefined,
  onWaitChanged: (company: KeyProvider | undefined) => void = () => undefined) {
  let current: PartialTranscript | undefined;
  let projection: PartialTranscriptProjection | undefined;
  let isDisposed = false;
  let captureSequence = -1;
  let nativeCaptureId: string | undefined;
  let nativeSessionId: string | undefined;
  // The native identity of the projected dictation. An event of another session or job changes nothing, and `ended` is about this
  // one only. An interrupted job may go on, so it keeps what native says meanwhile. `hasFallback` once the local model has
  // replaced the company.
  let job: { sessionId?: string; sequence?: number; ended?: 'completed' | 'cleared' | 'interrupted'; showsFinal?: boolean;
    hasFallback?: boolean } = {};
  // Live words may still arrive after the user stopped, and the preview no longer follows them.
  let hasStopped = false;
  // The user let go, which native has yet to hear. No draft may follow.
  let hasReleased = false;
  // What arrived while the first press of a gesture is undecided and its microphone closed. It shows only if the recording is sent.
  let withheld: (() => void)[] | undefined;
  // The speech of the last draft, also while the projection shows its edit. A job keeps to the route of its first draft.
  let base: { revision: number; isLive: boolean; speech: PartialTranscript } | undefined;
  // The running capture has finished a piece of speech. Only this lets a Regular draft show, whatever a status says.
  let hasClosedSegment = false;
  // Captures of this dictation that a later one replaced. Nothing that still arrives of them counts.
  const replacedSessions = new Set<string>();
  // Activations count up through every recording, and the end of one can overtake its edits.
  let endedActivation = 0;
  // What native last said about the slow requests of `job`, and the company that was named for it.
  let wait: HostedWaitEvent | undefined;
  let slowCompany: KeyProvider | undefined;
  // A company was named for this capture, and the overlay has not heard since then that the capture is over.
  let owesEnd = false;
  const unlisteners: (() => void)[] = [];

  /** Names the company that the user still waits for. Speech goes first, because no correction can follow without it. */
  function updateWait() {
    const isOpen = (slow?: SlowCorrection) => slow && isKeyProvider(slow.company) && Number.isSafeInteger(slow.activation)
      && slow.activation > endedActivation ? slow.company : undefined;
    let company: KeyProvider | undefined;
    if (wait && !job.ended) {
      const speech = !job.hasFallback && isKeyProvider(wait.speech) ? wait.speech : undefined;
      company = speech ?? isOpen(wait.final) ?? (hasStopped || hasReleased || job.hasFallback ? undefined : isOpen(wait.draft));
    }
    if (company === slowCompany) return;
    slowCompany = company;
    if (company) owesEnd = true;
    onWaitChanged(company);
  }

  /** Whether this capture belongs to the projected dictation and another one has taken its place. */
  const isReplaced = ({ intentId, sessionId }: { intentId: string; sessionId?: string }) =>
    projection?.dictationId === intentId && Boolean(sessionId && job.sessionId && sessionId !== job.sessionId);

  const isTerminal = () => job.ended !== undefined && job.ended !== 'interrupted';

  function applyWait(event: HostedWaitEvent) {
    if (isDisposed || !projection || event.intentId !== projection.dictationId || isTerminal()) return;
    // Native starts the job long before a request of it can be slow.
    if (job.sequence === undefined || event.jobSequence !== job.sequence || event.sessionId !== job.sessionId) return;
    if (!Number.isSafeInteger(event.revision) || event.revision <= (wait?.revision ?? 0)) return;
    wait = event;
    updateWait();
  }

  function setJob(next: typeof job) {
    job = next;
    wait = undefined;
    updateWait();
  }

  /** Takes the preview away. What clears an interrupted dictation again leaves it interrupted, because it can still be recovered.
   * The end of a capture that names its `sessionId` leaves the one that replaced it alone. */
  function clear(dictationId: string | undefined = projection?.dictationId, end: 'completed' | 'cleared' | 'interrupted' = 'cleared',
    sessionId?: string) {
    if (isDisposed || !projection || projection.dictationId !== dictationId || isReplaced({ intentId: dictationId, sessionId })) return;
    withheld = undefined;
    if (!job.ended || (job.ended === 'completed' && end === 'cleared')) job.ended = end;
    updateWait();
    const phase = end === 'completed' ? end : 'cleared';
    // The finished text of a retry comes up over a preview that the failure before it has cleared, and has to go as well. So has
    // the room for a company that was named after the preview had gone.
    const withdraws = phase === 'cleared' && (job.showsFinal || owesEnd);
    if (!withdraws && (projection.phase === 'cleared' || projection.phase === phase)) return;
    if (withdraws) job.showsFinal = false;
    current = base = undefined;
    publish({ ...projection, text: '', changedWords: undefined, corrections: undefined, canCorrect: undefined, activation: undefined,
      fallback: undefined, phase });
  }

  /** Ends what the user asked of a dictation. Until native has answered the start, the action knows no session. It is about the
   * first one that native named then, because a press starts only one. This serves the screen alone and goes into no command. */
  function settle(dictationId: string, end: 'completed' | 'cleared' | 'interrupted', sessionId?: string) {
    const [first = job.sessionId] = replacedSessions;
    clear(dictationId, end, sessionId ?? first);
  }

  /** The text of another job or capture counts from the start. A notice on screen has its own time and stays. */
  function restart(dictationId: string, captureReplaced?: true) {
    base = undefined;
    current = { dictationId, ordinal: -1, text: '' };
    publish({ ...current, eligible: hasClosedSegment, phase: 'active' }, captureReplaced);
  }

  function replaceCapture(sessionId: string) {
    const isOver = isTerminal();
    replacedSessions.add(job.sessionId!);
    if (job.showsFinal || (isOver && owesEnd)) publish({ ...projection!, phase: 'cleared' });
    setJob({ sessionId });
    hasStopped = hasReleased = hasClosedSegment = owesEnd = false;
    withheld = undefined;
    if (!isOver) restart(projection!.dictationId, true);
  }

  function applyJob({ intentId, sessionId, jobSequence: sequence, state }: JobEvent) {
    if (!projection || projection.dictationId !== intentId) return;
    if (job.sessionId && sessionId && sessionId !== job.sessionId) return;
    if (state === 'transcribing') {
      // A retry is a later job of the same dictation. A dictation that ended before its first job has none.
      if (sequence === undefined || (job.sequence === undefined ? isTerminal() : sequence <= job.sequence)) return;
      setJob({ sessionId, sequence, ended: isTerminal() ? undefined : job.ended });
      if (current && base) restart(intentId);
      return;
    }
    if (job.sequence !== undefined && sequence !== undefined && sequence !== job.sequence) return;
    if (['failed', 'canceled', 'completed'].includes(state)) {
      // Native has ended the job itself, and nothing is left of it to recover.
      if (!isTerminal()) job.ended = undefined;
      clear(intentId, state === 'completed' ? 'completed' : 'cleared');
    } else if (state === 'fallback_pending' || state === 'fallback_running') {
      // Native starts a job before it reports that job's fallback.
      if (!sessionId || sequence === undefined || sequence !== job.sequence) return;
      job.hasFallback = true;
      updateWait();
      const own = job;
      change(() => {
        if (!projection || job !== own || job.ended) return;
        current = base = undefined;
        publish({ dictationId: intentId, ordinal: projection.ordinal, text: '', eligible: projection.eligible, phase: 'active',
          fallback: state === 'fallback_pending' ? 'pending' : 'running' });
      });
    }
  }

  function publish(next: PartialTranscriptProjection, captureReplaced?: true) {
    const endsWait = owesEnd && next.phase === 'cleared';
    if (endsWait) owesEnd = false;
    projection = next;
    onChanged(next, endsWait, captureReplaced);
  }

  /** Changes what the preview shows, once that may move. */
  function change(run: () => void) {
    if (withheld) withheld.push(run);
    else run();
  }

  function release() {
    const runs = withheld;
    withheld = undefined;
    for (const run of runs ?? []) run();
  }

  function closeSegment() {
    hasClosedSegment = true;
    // A status beside the hidden draft has shown its notice already.
    if (current && projection && !projection.eligible) publish({ ...projection, status: undefined, statusOrdinal: undefined, eligible: true });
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
        (event) => change(() => 'draft' in event ? applyDraft(event) : 'live' in event ? applyLive(event) : apply(event)));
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
        const replaces = isProjected && Boolean(sessionId && job.sessionId && sessionId !== job.sessionId);
        // The late end of one capture does not end another that runs.
        if (isOver && (replaces || (intentId && !isProjected && nativeCaptureId === projection?.dictationId))) return;
        if (intentId) [nativeCaptureId, nativeSessionId] = [intentId, sessionId ?? undefined];
        if (replaces) replaceCapture(sessionId!);
        else if (isProjected && sessionId) job.sessionId ??= sessionId;
        if (isOver && nativeCaptureId === projection?.dictationId) {
          hasStopped = true;
          updateWait();
          // A recording that ends with an error takes its preview away, and what was withheld with it.
          if (!event.error) release();
        }
        if (event.phase === 'idle' && nativeCaptureId && (event.error || event.interrupted)) {
          clear(nativeCaptureId, event.error ? 'cleared' : 'interrupted', nativeSessionId);
        }
        if (event.outcome === 'segment_closed' && event.intentId === current?.dictationId) change(closeSegment);
        if (event.phase === 'idle') nativeCaptureId = undefined;
      });
      if (isDisposed) return;
      await listen<JobEvent>(boundary, 'echo-stt-job', applyJob);
      if (isDisposed) return;
      await listen<HostedWaitEvent>(boundary, 'echo-hosted-wait', applyWait);
    },
    begin(dictationId: string) {
      if (isDisposed) return;
      setJob({});
      hasStopped = hasReleased = hasClosedSegment = owesEnd = false;
      withheld = undefined;
      replacedSessions.clear();
      restart(dictationId);
    },
    /** The user recovers this interrupted capture. Its job may show its fallback, and what is slow by now, until the dictation
     * ends again. */
    reopen(dictationId: string, sessionId?: string) {
      if (projection?.dictationId !== dictationId || isTerminal() || isReplaced({ intentId: dictationId, sessionId })) return;
      job.ended = undefined;
      updateWait();
    },
    /** Whether the finished text of this job may take the preview over, which it then does. Nothing may have canceled or replaced
     * the job, and a retry of a dictation that failed has a newer job of its own. */
    claimPreview({ intentId, sessionId }: { intentId: string; sessionId: string }, jobSequence: number, activation: number) {
      const isOwn = projection?.dictationId === intentId && activation > endedActivation && (!job.ended || job.ended === 'completed')
        && !replacedSessions.has(sessionId) && (job.sessionId ?? sessionId) === sessionId
        && (job.sequence ?? (projection.phase === 'cleared' ? undefined : jobSequence)) === jobSequence;
      if (isOwn) job.showsFinal = true;
      return isOwn;
    },
    /** The user ends the recording. */
    stop() {
      hasReleased = true;
      updateWait();
      release();
    },
    /** The microphone of this dictation is closed, but a second press can still discard it. Until `stop` or its end the preview
     * stands still. */
    freeze(dictationId: string) {
      if (isDisposed || projection?.dictationId !== dictationId) return;
      hasReleased = true;
      withheld ??= [];
      updateWait();
    },
    /** This activation of a hosted model and every earlier one ended, and what they made must not show any more. While the user
     * still speaks, the speech takes its place at once. Native leaves an ordinal free for that. */
    correctionEnded(activation: number) {
      endedActivation = Math.max(endedActivation, activation);
      if (!isDisposed) updateWait();
      if (isDisposed || !current || !base || (current.activation ?? Infinity) > endedActivation) return;
      const { corrections: _, ...speech } = base.speech;
      current = { ...speech, ordinal: speech.ordinal + 2, text: hasStopped || hasReleased ? '' : speech.text, changedWords: [] };
      publish({ ...current, eligible: projection!.eligible, phase: 'active' });
    },
    apply,
    clear,
    settle,
    isReplaced,
    get: () => current,
    getProjection: () => projection,
    getSlowCompany: () => slowCompany,
    dispose() {
      isDisposed = true;
      current = base = withheld = undefined;
      projection = wait = slowCompany = undefined;
      for (const unlisten of unlisteners.splice(0)) unlisten();
    }
  };
}
