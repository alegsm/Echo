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

/** How long native may still take to close the microphone and say why the recording ended. */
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
  levelsRetired?: boolean;
  levelSequence?: number;
  measuredAtMs?: number;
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

type CaptureIntentControllerOptions = {
  client: NativeCaptureClient;
  createIntentId?: () => string;
  onIntent?(intentId: string): void;
  /** The running recording cannot be sent. One that is being stopped reports it with its stop. */
  onConfirmationFailed?(error: unknown): void;
  clock?: HotkeyClock;
  /** Whether native still records. If not, the reason of a refused confirmation is on its way. */
  isRecording?(): Promise<boolean>;
  purpose: CapturePurpose;
};

/** Owns renderer press/release intent while Rust owns capture truth and audio. */
export function createCaptureIntentController(options: CaptureIntentControllerOptions) {
  return new CaptureIntentController(options);
}

class CaptureIntentController {
  private attempt: CaptureAttempt | undefined;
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

  matches(event: CaptureEvent) {
    // Native start failures arrive before start() rejects and must keep that rejection visible.
    if (event.phase === 'idle' && event.error
      && (event.outcome === 'start_failed' || event.outcome === 'first_callback_timeout')) return false;
    return !!this.attempt?.isHeld && event.intentId === this.attempt.intentId
      && event.sessionId !== null
      && (!this.attempt.session || event.sessionId === this.attempt.session.sessionId);
  }

  /** Native ended a recording. The reason counts for its confirmation too, which native refuses then. */
  noteEnd(event: CaptureEvent) {
    const attempt = this.confirming;
    if (event.phase !== 'idle' || !attempt || event.intentId !== attempt.intentId
      || event.sessionId !== attempt.session?.sessionId) return;
    if (event.error && event.error !== 'capture_cancelled') {
      attempt.nativeError = { code: event.error, stage: event.interrupted ? 'interruption' : 'stop',
        phase: 'idle', retryable: false, activePurpose: null };
    }
    attempt.ended = true;
    attempt.stopWaiting?.();
  }

  release(event?: CaptureEvent): Promise<CaptureStopOutcome> {
    const candidate = this.attempt;
    if (!candidate?.isHeld || (event && !this.matches(event))) {
      return Promise.resolve({ status: 'duplicate', intentId: candidate?.intentId });
    }
    candidate.isHeld = false;
    candidate.automaticSessionId = event?.sessionId ?? undefined;
    candidate.finalization ??= this.finalize(candidate, event?.sessionId ?? undefined);
    this.setBarrier(candidate.finalization);
    return candidate.finalization;
  }

  claimRepeat(intentId: string, allowed: boolean) {
    const candidate = this.attempt;
    if (!candidate?.isHeld || candidate.intentId !== intentId) return;
    const session = this.retireLevels(intentId);
    candidate.isHeld = false;
    candidate.repeatClaimed = true;
    this.attempt = undefined;
    // A press queued behind a previous stop never reached native. Leave that barrier intact.
    if (!candidate.startIssued) return { session };
    const cancellation = allowed
      ? this.options.client.repeat(intentId, candidate.session?.sessionId)
      : this.options.client.cancel(intentId, candidate.session?.sessionId, 'repeat_blocked').then(() => 'busy' as const);
    // Native confirmation also covers a permission prompt that may outlive the gesture.
    this.setBarrier(cancellation);
    return { session, cancellation };
  }

  async cancel(reason = 'renderer_cancelled') {
    const candidate = this.attempt;
    if (!candidate) return;
    candidate.isHeld = false;
    this.attempt = undefined;
    this.stopConfirming(candidate);
    await this.options.client.cancel(candidate.intentId, candidate.session?.sessionId, reason);
    await candidate.start.catch(() => undefined);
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
    const candidate = this.attempt;
    this.attempt = undefined;
    if (!candidate) return;
    candidate.isHeld = false;
    this.stopConfirming(candidate);
    const cancellation = this.options.client
      .cancel(candidate.intentId, candidate.session?.sessionId, 'renderer_disposed')
      .catch(() => undefined);
    await Promise.all([cancellation, candidate.start.catch(() => undefined)]);
  }

  private async begin(candidate: CaptureAttempt, armRepeat: boolean): Promise<CaptureStartOutcome> {
    if (!this.isCurrent(candidate) || !candidate.isHeld) {
      return { status: 'cancelled', intentId: candidate.intentId };
    }
    try {
      candidate.startIssued = true;
      const session = await this.options.client.start(this.options.purpose, candidate.intentId, armRepeat);
      // The terminal event may have already reclaimed this session, even if
      // a new press now owns the controller. Do not cancel the sealed bundle.
      if (candidate.repeatClaimed || candidate.automaticSessionId === session.sessionId) {
        return { status: 'cancelled', intentId: candidate.intentId };
      }
      if (!this.isCurrent(candidate) || !candidate.isHeld) {
        await this.options.client.cancel(candidate.intentId, session.sessionId, 'released_during_start');
        return { status: 'cancelled', intentId: candidate.intentId };
      }
      candidate.session = session;
      if (candidate.decided) this.confirmHeld(candidate);
      return { status: 'recording', session };
    } catch (error) {
      candidate.startIssued = false;
      if (!this.isCurrent(candidate) || !candidate.isHeld || isCancellation(error)) {
        return { status: 'cancelled', intentId: candidate.intentId };
      }
      throw error;
    }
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
      if (this.isCurrent(candidate) && candidate.isHeld) this.options.onConfirmationFailed?.(error);
    });
  }

  private async finalize(candidate: CaptureAttempt, automaticSessionId?: string): Promise<CaptureStopOutcome> {
    const sessionId = candidate.session?.sessionId ?? automaticSessionId;
    if (!sessionId) {
      await this.options.client.cancel(candidate.intentId, undefined, 'released_before_start');
      await candidate.start;
      return { status: 'cancelled', intentId: candidate.intentId };
    }
    // A manual stop decides as well. Native ending the recording does not.
    if (candidate.session?.liveConfirmationRequired && !automaticSessionId) {
      try {
        await this.confirm(candidate, candidate.session);
      } catch (error) {
        await this.options.client.cancel(candidate.intentId, sessionId, 'confirmation_failed').catch(() => undefined);
        throw error;
      }
    }
    const artifact = await this.options.client.stop(sessionId, candidate.intentId);
    return { status: 'captured', artifact, intentId: candidate.intentId };
  }

  private isCurrent(candidate: CaptureAttempt) {
    return !this.isDisposed && this.attempt === candidate;
  }

  private setBarrier(result: Promise<unknown>) {
    this.captureBarrier = result.then(() => undefined, () => undefined);
  }
}

function isCancellation(error: unknown) {
  return isNativeCaptureError(error) && error.code === 'capture_cancelled';
}
