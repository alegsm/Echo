import type { RepeatOutcome } from '#lib/core/types.ts';
import {
  isNativeCaptureError,
  type AudioArtifact,
  type AudioLevel,
  type CapturePurpose,
  type CaptureEvent,
  type CaptureSession,
  type NativeCaptureClient
} from '#lib/runtime/desktop/native-capture-client.ts';
import type { HotkeyClock } from './hotkey-controller';

/** How long native may still take to close the microphone and say why the recording ended, before the overlay goes on or asks. */
const NATIVE_END_LIMIT_MS = 2_000;

type CaptureAttempt = {
  automaticSessionId?: string;
  /** The key press dictates. Until then a live recording is not confirmed. */
  decided: boolean;
  confirmation?: Promise<void>;
  /** Native said that this recording is over, so no reason is still on its way. */
  ended?: boolean;
  /** Why native ended the recording itself, while its confirmation was on the way. */
  nativeError?: unknown;
  /** Ends the wait for that reason. */
  stopWaiting?: () => void;
  finalization?: Promise<CaptureStopOutcome>;
  intentId: string;
  isHeld: boolean;
  startIssued?: boolean;
  repeatClaimed?: boolean;
  /** The newest gesture that began while this recording was held. Native knows it if it is armed. */
  gesture?: { id: string; isArmed: boolean };
  /** The newest first press can still end this capture before it starts. The start waits for the decision of that. */
  pending?: { decided: Promise<void>; decide(): void };
  /** That press was a tap and came before the reply to the start, so nothing of this capture may be sent. */
  isRetired?: boolean;
  /** Native is ending the recording itself, so no key has an effect. */
  isEnding?: boolean;
  /** Native has said that it is stopping the recording. `isInterrupted` if the device ended it. */
  isStopping?: boolean;
  isInterrupted?: boolean;
  /** Native has said that the audio of the recording is ready. */
  isSealed?: boolean;
  /** Native did not take this recording away for the second press. */
  isRefused?: boolean;
  /** The dictation that this recording belonged to when a second press claimed it. */
  ordinal?: number;
  /** Ends the wait for the next thing that native has to say about the end of the recording. */
  stopExpecting?: () => void;
  /** The start failed or was canceled, so nothing of it can record. */
  startOver?: boolean;
  levelsRetired?: boolean;
  levelSequence?: number;
  measuredAtMs?: number;
  /** What an event called this capture before the reply to its start. It proves which capture is meant, and permits nothing. */
  namedSessionId?: string;
  session?: CaptureSession;
  start: Promise<CaptureStartOutcome>;
};

type CaptureStartOutcome =
  | { status: 'recording'; session: CaptureSession }
  | { status: 'cancelled'; intentId?: string }
  | { status: 'duplicate'; intentId?: string };

type CaptureStopOutcome =
  | { status: 'captured'; artifact: AudioArtifact; intentId: string }
  | { status: 'cancelled'; intentId?: string }
  | { status: 'duplicate'; intentId?: string };

/** Names the recording whose outcome native has. */
export type CaptureEnd = Pick<CaptureEvent, 'intentId' | 'sessionId'>;

type CaptureIntentControllerOptions = {
  client: NativeCaptureClient;
  createIntentId?: () => string;
  onIntent?(intentId: string): void;
  /** The running recording cannot be sent. One that is being stopped reports it with its stop. */
  onConfirmationFailed?(error: unknown): void;
  clock?: HotkeyClock;
  /** Whether native still records. If not, the reason of a refused confirmation is on its way. */
  isRecording?(): Promise<boolean>;
  /** Whether native is still ending a recording. */
  isStopping?(): Promise<boolean>;
  /** Native has ended this recording, and the event with the outcome never came. `release` asks native for it. */
  onOutcomeLost?(end: CaptureEnd): void;
  purpose: CapturePurpose;
};

/** Owns renderer press/release intent while Rust owns capture truth and audio. */
export function createCaptureIntentController(options: CaptureIntentControllerOptions) {
  return new CaptureIntentController(options);
}

class CaptureIntentController {
  private attempt: CaptureAttempt | undefined;
  /** The attempts that a second press took. Native can still refuse that, and then their outcome is still to come. A newer
   * attempt changes nothing about them. */
  private readonly claimed = new Set<CaptureAttempt>();
  /** The newest attempt that asked for its confirmation, also after a next press. */
  private confirming: CaptureAttempt | undefined;
  private captureBarrier = Promise.resolve();
  private isDisposed = false;
  private readonly createIntentId: () => string;

  constructor(private readonly options: CaptureIntentControllerOptions) {
    this.createIntentId = options.createIntentId ?? (() => crypto.randomUUID());
  }

  /** `undecided`: the press may still become a repeat gesture, and `decide` tells when it cannot. */
  press(intentId?: string, armRepeat = false, undecided = false): Promise<CaptureStartOutcome> {
    if (this.isDisposed) {
      return Promise.resolve({ status: 'cancelled', intentId: this.attempt?.intentId });
    }
    if (this.attempt?.isHeld) {
      return Promise.resolve({ status: 'duplicate', intentId: this.attempt.intentId });
    }
    const candidate = {
      intentId: intentId ?? this.createIntentId(),
      isHeld: true,
      decided: !undecided,
      start: undefined as unknown as Promise<CaptureStartOutcome>
    };
    this.attempt = candidate;
    this.options.onIntent?.(candidate.intentId);
    candidate.start = this.captureBarrier.then(() => this.begin(candidate, armRepeat));
    this.setBarrier(candidate.start);
    return candidate.start;
  }

  /** The press of `intentId` dictates. Native may not have replied to its start yet. */
  decide(intentId: string) {
    const attempt = this.attempt;
    if (!attempt?.isHeld || attempt.intentId !== intentId) return;
    attempt.decided = true;
    this.confirmHeld(attempt);
  }

  acceptLevel(event: AudioLevel) {
    const attempt = this.attempt;
    const session = attempt?.session;
    if (this.isDisposed || !attempt?.isHeld || attempt.levelsRetired || session?.phase !== 'recording'
      || event.intentId !== attempt.intentId || event.intentId !== session.intentId
      || event.sessionId !== session.sessionId || event.sequence <= (attempt.levelSequence ?? 0)
      || event.measuredAtMs < (attempt.measuredAtMs ?? 0)) return false;
    attempt.levelSequence = event.sequence;
    attempt.measuredAtMs = event.measuredAtMs;
    return true;
  }

  retireLevels(intentId?: string) {
    const attempt = this.attempt;
    if (!attempt || attempt.levelsRetired || (intentId !== undefined && intentId !== attempt.intentId)) return;
    attempt.levelsRetired = true;
    return attempt.session;
  }

  /** Whether this event is about the recording that is held. */
  matches(event: CaptureEvent) {
    // The first press of a gesture discarded this start. Its second press may still come.
    if (this.attempt?.isRetired && event.error === 'capture_cancelled') return false;
    // Native start failures arrive before start() rejects and must keep that rejection visible.
    if (event.phase === 'idle' && event.error
      && (event.outcome === 'start_failed' || event.outcome === 'first_callback_timeout')) return false;
    return !!this.attempt?.isHeld && event.sessionId !== null && isCaptureOf(this.attempt, event);
  }

  /** Native can name the session of a capture long before it replies to the start, and also after a second press. The end of a
   * start that was discarded can be the first event to name it. */
  noteSession({ intentId, sessionId }: CaptureEnd) {
    if (!sessionId) return;
    for (const attempt of [this.attempt, ...this.claimed]) {
      if (attempt?.intentId === intentId) attempt.namedSessionId ??= sessionId;
    }
  }

  /** Native has begun to end the recording that is held. Answers with `true` the first time that it says so. */
  noteEnding() {
    const attempt = this.attempt;
    if (!attempt?.isHeld || attempt.isEnding) return false;
    attempt.isEnding = true;
    return true;
  }

  isEnding() {
    return this.attempt?.isHeld === true && this.attempt.isEnding === true;
  }

  /** Native ends a recording. The reason counts for its confirmation too, which native refuses then. Answers with `true` if this is
   * the outcome of a recording whose place a newer press has taken. */
  noteEnd(event: CaptureEvent) {
    let isOlder = false;
    if (event.phase === 'stopping') {
      const stopping = this.findOpen(event);
      if (stopping) {
        stopping.isStopping = true;
        stopping.isInterrupted ||= event.interrupted;
        // Until its answer the second press may still have won.
        if (stopping.isRefused) this.holdAgain(stopping);
        this.expectOutcome(stopping);
      } else if (this.confirming && isCaptureOf(this.confirming, event)) {
        // The user has stopped it already, and that stop still waits for the confirmation.
        this.confirming.isStopping = true;
        this.confirming.isInterrupted ||= event.interrupted;
      }
    } else if (event.phase === 'idle') {
      const claimed = this.findClaimed(event);
      if (claimed) {
        claimed.ended = true;
        claimed.stopExpecting?.();
        // Native finishes no recording that a second press took away, so this one was ending already.
        const isFault = (claimed.isStopping || claimed.isRefused) && event.error && event.error !== 'capture_cancelled';
        const isOwn = claimed.gesture && (event.outcome === 'artifact_created' || isFault);
        isOlder = !!isOwn && !this.holdAgain(claimed);
        // Only the artifact of an older one still has to be fetched.
        if (!isOlder || isFault) this.claimed.delete(claimed);
      }
    }
    const attempt = this.confirming;
    if (event.phase !== 'idle' || !attempt || event.intentId !== attempt.intentId
      || event.sessionId !== attempt.session?.sessionId) return isOlder;
    if (event.error && event.error !== 'capture_cancelled') {
      attempt.nativeError = { code: event.error, stage: event.interrupted ? 'interruption' : 'stop',
        phase: 'idle', retryable: false, activePurpose: null };
    }
    attempt.isSealed = event.outcome === 'artifact_created' && !!event.artifactId;
    attempt.ended = true;
    attempt.stopWaiting?.();
    return isOlder;
  }

  /** Native ends this recording itself and has its outcome, or still will. It refuses the confirmation then, which says nothing
   * about the audio. */
  private isLeftToNative(candidate: CaptureAttempt) {
    return candidate.isSealed || (candidate.isStopping && !candidate.ended);
  }

  private findClaimed(end: CaptureEnd) {
    return [...this.claimed].find(attempt => isCaptureOf(attempt, end));
  }

  /** The recording that is held or was claimed, and that `end` names. */
  private findOpen(end: CaptureEnd) {
    return this.attempt?.isHeld && isCaptureOf(this.attempt, end) ? this.attempt : this.findClaimed(end);
  }

  /** The dictation of a recording that a second press claimed and did not get. Without an `end` only if it is held again. */
  claimedDictation(end?: CaptureEnd) {
    const attempt = end ? this.findOpen(end) : this.attempt;
    if (attempt?.ordinal === undefined || !(end || attempt.isHeld)) return;
    return { ordinal: attempt.ordinal, isHeld: attempt.isHeld };
  }

  /** The second press lost a recording to its end, so that goes on as if there had been none: no press starts another one
   * before the outcome. Once a newer press has its own recording, that one stays, and the outcome of this one comes beside it. */
  private holdAgain(candidate: CaptureAttempt) {
    if (this.isDisposed || this.attempt) return false;
    candidate.isHeld = candidate.isEnding = true;
    this.attempt = candidate;
    this.claimed.delete(candidate);
    // An answer to its confirmation that is still on the way waits for the outcome as well.
    if (candidate.confirmation) this.confirming = candidate;
    return true;
  }

  /** Native has discarded the recording for the second press. Nothing that it still says about it counts. */
  private noteDiscarded(candidate: CaptureAttempt) {
    candidate.ended = true;
    candidate.stopExpecting?.();
    this.claimed.delete(candidate);
  }

  /** Native neither took the recording away nor lets it be canceled, because it is ending it. */
  private noteRefused(candidate: CaptureAttempt) {
    if (candidate.ended || !this.claimed.has(candidate)) return;
    // What only the first of the two presses started is an accident and stays discarded.
    if (candidate.startOver || !candidate.gesture) {
      this.claimed.delete(candidate);
      return;
    }
    candidate.isRefused = true;
    if (candidate.isStopping) {
      this.holdAgain(candidate);
      return;
    }
    const { clock } = this.options;
    // Native has yet to say so. A start without a reply may as well be over, and no end follows then.
    if (!clock || !candidate.session || !this.holdAgain(candidate)) return;
    candidate.stopExpecting = clock.schedule(() => {
      if (this.attempt !== candidate || !candidate.isHeld) return;
      candidate.isHeld = candidate.isEnding = false;
      this.attempt = undefined;
      this.claimed.add(candidate);
    }, NATIVE_END_LIMIT_MS);
  }

  /** Native has said that it is stopping this recording, so an outcome follows. The event with it can get lost, so after a while
   * the overlay looks whether native still stops. Only an answer of native settles the recording, never the time. */
  private expectOutcome(candidate: CaptureAttempt) {
    candidate.stopExpecting?.();
    candidate.stopExpecting = this.options.clock?.schedule(() => void this.askForOutcome(candidate), NATIVE_END_LIMIT_MS);
  }

  private async askForOutcome(candidate: CaptureAttempt) {
    const { isStopping, onOutcomeLost } = this.options;
    const isOpen = () => !this.isDisposed
      && (this.claimed.has(candidate) || (this.attempt === candidate && candidate.isHeld));
    if (!isStopping || !isOpen()) return;
    const mayAsk = !await isStopping().catch(() => true);
    if (!isOpen()) return;
    // A second press without its answer may still have won.
    if (!mayAsk || (this.claimed.has(candidate) && !candidate.isRefused)) this.expectOutcome(candidate);
    else onOutcomeLost?.({ intentId: candidate.intentId, sessionId: sessionOf(candidate) ?? null });
  }

  /** Ends the recording that is held. Native has the outcome already if it names the recording by its `end`, which can then also
   * be an older one. That holds up no other start. */
  release(end?: CaptureEnd): Promise<CaptureStopOutcome> {
    const claimed = end && this.findClaimed(end);
    const candidate = claimed ?? this.attempt;
    if (!candidate || !(claimed || candidate.isHeld) || (end && (end.sessionId === null || !isCaptureOf(candidate, end)))) {
      return Promise.resolve({ status: 'duplicate', intentId: candidate?.intentId });
    }
    candidate.isHeld = false;
    candidate.stopExpecting?.();
    candidate.pending?.decide();
    candidate.automaticSessionId = end?.sessionId ?? undefined;
    candidate.finalization ??= this.finalize(candidate, end?.sessionId ?? undefined);
    if (claimed) {
      this.claimed.delete(claimed);
      return candidate.finalization;
    }
    this.setBarrier(candidate.finalization);
    return candidate.finalization;
  }

  /** Binds a first press to the recording that is held. Answers with the intent of that. */
  armGesture(gestureId: string) {
    const attempt = this.attempt;
    if (!attempt?.isHeld) return;
    attempt.gesture = { id: gestureId, isArmed: attempt.startIssued === true };
    // Behind an earlier stop native knows of no recording yet, and a tap must not let it start.
    if (!attempt.gesture.isArmed) attempt.pending = pendingDecision();
    // Its stage and its second press ask again. Neither of them waits for this.
    else void this.options.client.armGesture(gestureProof(attempt, gestureId)).catch(() => undefined);
    return attempt.intentId;
  }

  /** The first press is no tap, so the recording goes on until its release. */
  holdGesture(gestureId: string) {
    const attempt = this.attempt;
    if (attempt?.isHeld && attempt.gesture?.id === gestureId) attempt.pending?.decide();
  }

  /** The first press was a tap, so the recording ends now. Whether it is sent is decided by `release` or `claimRepeat`. */
  stageGesture(gestureId: string) {
    const attempt = this.attempt;
    if (!attempt?.isHeld || attempt.gesture?.id !== gestureId) return;
    if (!attempt.session) {
      attempt.isRetired = true;
      attempt.pending ??= pendingDecision();
    }
    // A late or refused stage closes nothing. The decision ends the recording in any case.
    if (attempt.gesture.isArmed) void this.options.client.stageGesture(gestureProof(attempt, gestureId)).catch(() => undefined);
  }

  /** The second press. Without a `gestureId` it belongs to the press that started the recording. `ordinal` is the dictation of that,
   * which stays the same if native refuses. */
  claimRepeat(intentId: string, allowed: boolean, gestureId?: string, ordinal?: number) {
    const candidate = this.attempt;
    if (!candidate?.isHeld || candidate.intentId !== intentId) return;
    if (gestureId !== undefined && candidate.gesture?.id !== gestureId) return;
    const session = this.retireLevels(intentId);
    candidate.isHeld = false;
    candidate.repeatClaimed = true;
    candidate.ordinal = ordinal;
    this.attempt = undefined;
    this.stopConfirming(candidate);
    candidate.pending?.decide();
    // A press queued behind a previous stop never reached native. Leave that barrier intact.
    if (!candidate.startIssued) return { session };
    this.claimed.add(candidate);
    const cancellation = allowed ? this.requestRepeat(candidate, gestureId) : this.block(candidate);
    // Native confirmation also covers a permission prompt that may outlive the gesture.
    this.setBarrier(cancellation);
    return { session, cancellation };
  }

  private async requestRepeat(candidate: CaptureAttempt, gestureId?: string): Promise<RepeatOutcome> {
    const { client } = this.options;
    const outcome = await (gestureId === undefined
      ? client.repeat(candidate.intentId, sessionOf(candidate))
      : client.claimGesture(gestureProof(candidate, gestureId))).catch(() => 'cancelled' as const);
    // Native discards nothing for a gesture that it does not know. The next recording waits until this one is over.
    if (outcome !== 'cancelled') this.noteDiscarded(candidate);
    else if (await this.canRecord(candidate)) await this.block(candidate).catch(() => undefined);
    else this.noteRefused(candidate);
    return outcome;
  }

  /** Discards the capture without a repeat. */
  private async block(candidate: CaptureAttempt): Promise<RepeatOutcome> {
    try {
      await this.options.client.cancel(candidate.intentId, sessionOf(candidate), 'repeat_blocked');
      this.noteDiscarded(candidate);
    } catch (error) {
      this.noteRefused(candidate);
      // Its first press has discarded the start already.
      if (!candidate.isRetired || !candidate.startOver) throw error;
    }
    return 'busy';
  }

  private async canRecord(candidate: CaptureAttempt) {
    // The end that native reported counts before its state, which can still be the older one.
    const isOver = () => candidate.ended || candidate.startOver;
    if (isOver()) return false;
    // While it starts, the native state is not about a recording yet.
    if (!candidate.session || !this.options.isRecording) return true;
    return await this.options.isRecording().catch(() => true) && !isOver();
  }

  async cancel(reason = 'renderer_cancelled') {
    const candidate = this.attempt;
    if (!candidate) return;
    candidate.isHeld = false;
    candidate.stopExpecting?.();
    this.attempt = undefined;
    this.stopConfirming(candidate);
    candidate.pending?.decide();
    await this.options.client.cancel(candidate.intentId, sessionOf(candidate), reason);
    await candidate.start.catch(() => undefined);
  }

  /** Drops every recording that native refused to a second press and still ends. */
  async cancelRefused(reason: string) {
    const refused = [...this.claimed].filter(({ isRefused }) => isRefused);
    await Promise.all(refused.map(candidate => {
      candidate.stopExpecting?.();
      this.claimed.delete(candidate);
      return this.options.client.cancel(candidate.intentId, sessionOf(candidate), reason);
    }));
  }

  isHeld() {
    return this.attempt?.isHeld ?? false;
  }

  /** The newest capture, also while it stops. It has no session until native has named one. */
  getCapture() {
    const attempt = this.attempt;
    return attempt && { intentId: attempt.intentId, sessionId: attempt.session?.sessionId ?? attempt.automaticSessionId };
  }

  async dispose() {
    if (this.isDisposed) return;
    this.isDisposed = true;
    const refused = this.cancelRefused('renderer_disposed').catch(() => undefined);
    for (const claimed of this.claimed) claimed.stopExpecting?.();
    const candidate = this.attempt;
    this.attempt = undefined;
    if (!candidate) return refused;
    candidate.isHeld = false;
    candidate.stopExpecting?.();
    this.stopConfirming(candidate);
    candidate.pending?.decide();
    const cancellation = this.options.client
      .cancel(candidate.intentId, sessionOf(candidate), 'renderer_disposed')
      .catch(() => undefined);
    await Promise.all([refused, cancellation, candidate.start.catch(() => undefined)]);
  }

  private async begin(candidate: CaptureAttempt, armRepeat: boolean): Promise<CaptureStartOutcome> {
    if (candidate.pending) await candidate.pending.decided;
    if (!this.isCurrent(candidate) || !candidate.isHeld) {
      return { status: 'cancelled', intentId: candidate.intentId };
    }
    try {
      candidate.startIssued = true;
      const session = await this.options.client.start(this.options.purpose, candidate.intentId, armRepeat);
      // Whatever becomes of the capture, native is told about exactly this one from now on.
      candidate.session = session;
      // The terminal event may have already reclaimed this session, even if
      // a new press now owns the controller. Do not cancel the sealed bundle.
      if (candidate.repeatClaimed || candidate.automaticSessionId === session.sessionId) {
        return { status: 'cancelled', intentId: candidate.intentId };
      }
      if (!this.isCurrent(candidate) || !candidate.isHeld) {
        await this.options.client.cancel(candidate.intentId, session.sessionId, 'released_during_start');
        return { status: 'cancelled', intentId: candidate.intentId };
      }
      // The reply crossed the tap that discards this capture. Its decision cancels whatever still runs.
      if (candidate.isRetired) return await this.awaitDecision(candidate);
      if (candidate.decided) this.confirmHeld(candidate);
      return { status: 'recording', session };
    } catch (error) {
      candidate.startOver = true;
      if (candidate.isRetired && isCancellation(error)) return this.awaitDecision(candidate);
      candidate.startIssued = false;
      if (!this.isCurrent(candidate) || !candidate.isHeld || isCancellation(error)) {
        return { status: 'cancelled', intentId: candidate.intentId };
      }
      throw error;
    }
  }

  /** To answer earlier would tell the shortcut that its recording is over, and its second press would start another one. */
  private async awaitDecision(candidate: CaptureAttempt): Promise<CaptureStartOutcome> {
    await candidate.pending?.decided;
    return { status: 'cancelled', intentId: candidate.intentId };
  }

  private confirm(candidate: CaptureAttempt, session: CaptureSession) {
    if (!candidate.confirmation) {
      this.confirming = candidate;
      candidate.confirmation = this.options.client.confirmLive(candidate.intentId, session.sessionId)
        .catch(async (refusal: unknown) => {
          await this.waitForNativeEnd(candidate);
          throw candidate.nativeError ?? refusal;
        });
    }
    return candidate.confirmation;
  }

  private stopConfirming(candidate: CaptureAttempt) {
    if (this.confirming === candidate) this.confirming = undefined;
    candidate.stopWaiting?.();
  }

  /** Native refuses a recording that it is ending itself, and says why only once the microphone is closed.
   * A cancel before that would make it forget the reason. */
  private async waitForNativeEnd(candidate: CaptureAttempt) {
    const { clock, isRecording } = this.options;
    const isOpen = () => this.confirming === candidate && !candidate.ended;
    if (!clock || !isRecording || !isOpen() || await isRecording().catch(() => true) || !isOpen()) return;
    await new Promise<void>(resolve => {
      const stopTimer = clock.schedule(resolve, NATIVE_END_LIMIT_MS);
      candidate.stopWaiting = () => { stopTimer(); resolve(); };
    });
  }

  private confirmHeld(candidate: CaptureAttempt) {
    if (!candidate.session?.liveConfirmationRequired) return;
    void this.confirm(candidate, candidate.session).catch((error: unknown) => {
      if (this.isCurrent(candidate) && candidate.isHeld && !this.isLeftToNative(candidate)) this.options.onConfirmationFailed?.(error);
    });
  }

  private async finalize(candidate: CaptureAttempt, automaticSessionId?: string): Promise<CaptureStopOutcome> {
    const sessionId = candidate.session?.sessionId ?? automaticSessionId;
    if (!sessionId || candidate.isRetired) {
      await this.options.client.cancel(candidate.intentId, sessionId ?? sessionOf(candidate), 'released_before_start');
      await candidate.start;
      return { status: 'cancelled', intentId: candidate.intentId };
    }
    let isRefused = false;
    // A manual stop decides as well. Native ending the recording does not.
    if (candidate.session?.liveConfirmationRequired && !automaticSessionId) {
      try {
        await this.confirm(candidate, candidate.session);
      } catch (error) {
        // Whatever takes the recording away also ends its confirmation.
        if (this.confirming !== candidate || !this.isLeftToNative(candidate)) {
          await this.options.client.cancel(candidate.intentId, sessionId, 'confirmation_failed').catch(() => undefined);
          throw error;
        }
        isRefused = true;
      }
    }
    const artifact = await this.options.client.stop(sessionId, candidate.intentId).catch((error: unknown) => {
      // Native no longer knows why the recording ended by itself, but its event may have said so.
      if (isRefused && candidate.nativeError) throw candidate.nativeError;
      // The event that names the reason never came. Native has said at least that the device ended this recording.
      throw candidate.isInterrupted && isNativeCaptureError(error) ? { ...error, stage: 'interruption' } : error;
    });
    return { status: 'captured', artifact, intentId: candidate.intentId };
  }

  private isCurrent(candidate: CaptureAttempt) {
    return !this.isDisposed && this.attempt === candidate;
  }

  private setBarrier(result: Promise<unknown>) {
    this.captureBarrier = result.then(() => undefined, () => undefined);
  }
}

function pendingDecision() {
  let decide = () => {};
  return { decided: new Promise<void>(resolve => { decide = resolve; }), decide };
}

/** The session of this capture as far as native has named it, in the reply to the start or before that. */
function sessionOf({ session, namedSessionId }: CaptureAttempt) {
  return session?.sessionId ?? namedSessionId;
}

/** Whether `end` names exactly this capture, as far as its session is known. */
function isCaptureOf(attempt: CaptureAttempt, { intentId, sessionId }: CaptureEnd) {
  return intentId === attempt.intentId && sessionId === (sessionOf(attempt) ?? sessionId);
}

function gestureProof(attempt: CaptureAttempt, gestureId: string) {
  const sessionId = sessionOf(attempt);
  return { intentId: attempt.intentId, ...(sessionId && { sessionId }), gestureId };
}

function isCancellation(error: unknown) {
  return isNativeCaptureError(error) && error.code === 'capture_cancelled';
}
