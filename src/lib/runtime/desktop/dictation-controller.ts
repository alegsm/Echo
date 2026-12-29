import type { CorrectionNotice, DictationActions, EchoSnapshot, HostedFinalDisplay, PreviewCorrections } from '#lib/core/types.ts';
import type { TranscriptRecord } from '#lib/core/transcript.ts';
import type { CaptureEnd, createCaptureIntentController } from '#lib/runtime/desktop/capture-intent-controller.ts';
import type { HotkeyClock } from './hotkey-controller';
import type { AudioArtifact, CaptureEvent } from '#lib/runtime/desktop/native-capture-client.ts';
import type { createNativeRuntimeState } from '#lib/runtime/desktop/native-runtime-state.ts';
import {
  isSttJobError,
  type ArtifactProof,
  type NativeTranscriptionClient,
  type NativeTranscriptionResult
} from '#lib/runtime/desktop/native-transcription-client.ts';
import { DeliveryReportError, type createTranscriptDeliveryQueue } from '#lib/runtime/desktop/transcript-delivery-queue.ts';

/** The longest that a hosted text waits to be seen, from the moment its result is accepted. */
const DISPLAY_LIMIT_MS = 400;

type Display = { painted: Promise<unknown>; withdraw?(): void };
/** `isHosted` once its hosted answer was accepted. */
type Job = { proof: ArtifactProof; isHosted?: boolean };

type DictationControllerOptions = {
  capture: ReturnType<typeof createCaptureIntentController>;
  delivery: ReturnType<typeof createTranscriptDeliveryQueue>;
  clock: HotkeyClock;
  onActions?(actions: DictationActions): void;
  /** An `interrupted` capture may go on once the user recovers it. */
  onSettled?(intentId: string, phase: 'completed' | 'cleared' | 'interrupted', sessionId?: string): void;
  /** The user chose to recover this interrupted capture. */
  onRecover?(intentId: string, sessionId: string): void;
  /** Whether another capture of the same dictation has taken over the screen. What fails for this one is reported all the same. */
  isReplaced?(proof: ArtifactProof): boolean;
  onFallbackDelivered?(transcript: TranscriptRecord, dictationId: string): void;
  /** Follows the delivery of the newest dictation, after `onFallbackDelivered`. */
  onCorrectionNotice?(notice: CorrectionNotice, transcriptId: string, dictationId: string, activation?: number): void;
  /** The newest text was delivered, but History could not note how. */
  onDeliveryReportError(error: unknown): void;
  onPersistenceError(): void;
  /** A capture that was replaced names no dictation. */
  onTranscript(transcript: TranscriptRecord, dictationId: string | undefined, corrections?: PreviewCorrections, recovered?: { saved: boolean },
    hostedFinal?: HostedFinalDisplay): void;
  /** Hands the preview to the finished text, if it still belongs to this job and to this activation of the hosted model. */
  claimPreview?(proof: ArtifactProof, jobSequence: number, activation: number): boolean;
  /** Runs an announcement of a hosted answer so that a listener that fails keeps it from no other one. */
  isolate?(announce: () => void): void;
  state: ReturnType<typeof createNativeRuntimeState>;
  transcription: NativeTranscriptionClient;
};

type Recovery = { interrupted?: boolean; historyOnly?: boolean; fallback?: boolean; proof: ArtifactProof; token: string; expiresAt: number };

/** Coordinates metadata-only PTT capture, native STT jobs and disposal. */
export function createDictationController(options: DictationControllerOptions) {
  return new DictationController(options);
}

class DictationController {
  private capture?: { ordinal: number; cancelled: boolean; stopping?: boolean };
  private isDisposed = false;
  private readonly jobs = new Map<number, Job>();
  private readonly recoveries = new Map<number, Recovery>();
  /** Ends the wait of a job for the display of its text. */
  private readonly displays = new Map<number, () => void>();
  private cancelTimer?: () => void;
  private destinationEpoch = 0;
  private nextOrdinal = 0;
  private stopping = 0;
  private deliveries = 0;
  private latest = 0;
  constructor(private readonly options: DictationControllerOptions) {}

  repeatOrdinal() {
    return this.isIdle() ? this.nextOrdinal + 1 : undefined;
  }

  isIdle() {
    return !this.capture && !this.hasOtherWork();
  }

  /** The ordinal of the recording that is held, unless other work of the user goes on beside it. */
  heldOrdinal() {
    if (this.hasOtherWork()) return;
    return this.capture?.ordinal;
  }

  /** An earlier dictation still goes on, and no repeat may come between it and its text. */
  private hasOtherWork() {
    return this.stopping > 0 || this.jobs.size > 0 || this.deliveries > 0;
  }

  async start(intentId?: string, repeatOrdinal?: number, undecided = false) {
    if (this.options.capture.isHeld()) {
      await this.options.capture.press();
      return this.refreshSnapshot();
    }
    const capture = { ordinal: ++this.nextOrdinal, cancelled: false };
    this.latest = capture.ordinal;
    this.capture = capture;
    this.publishActions();
    try {
      const outcome = await this.options.capture.press(intentId, repeatOrdinal === capture.ordinal, undecided);
      if (capture.cancelled) return this.options.state.getSnapshot();
      if (outcome.status !== 'recording' && this.capture === capture) this.capture = undefined;
    } catch (error) {
      if (this.capture === capture) this.capture = undefined;
      throw error;
    }
    return this.refreshSnapshot();
  }

  matchesCapture(event: CaptureEvent) {
    return this.options.capture.matches(event);
  }

  /** `end` names a recording that native has ended. It can be older than the one that is held, and then changes nothing about that. */
  async stop(end?: CaptureEnd) {
    let capture = this.capture;
    // A recording that native refused to a second press is still the dictation that it was.
    const claimed = this.options.capture.claimedDictation(end);
    if (claimed) {
      capture = { ordinal: claimed.ordinal, cancelled: false };
      if (claimed.isHeld) this.capture = capture;
    }
    const releasing = this.options.capture.release(end);
    if (capture && !capture.stopping) {
      capture.stopping = true;
      this.publishActions();
    }
    this.stopping++;
    const outcome = await releasing.catch(error => {
      if (this.capture === capture) this.capture = undefined;
      this.publishActions();
      if (capture?.cancelled || this.isDisposed) return { status: 'cancelled' as const };
      throw error;
    }).finally(() => { this.stopping--; });
    if (outcome.status === 'duplicate') return this.refreshSnapshot();
    if (this.capture === capture) this.capture = undefined;
    if (outcome.status !== 'captured') {
      this.publishActions();
      return this.refreshSnapshot();
    }
    const proof = artifactProof(outcome.artifact, outcome.intentId);
    if (capture?.cancelled || this.isDisposed) {
      await this.options.transcription.cancel(proof.sessionId, proof.intentId)
        .then(({ snapshot }) => this.options.state.nameResult(snapshot)).catch(() => undefined);
      return this.options.state.getSnapshot();
    }
    if (!capture) this.latest = ++this.nextOrdinal;
    const ordinal = capture?.ordinal ?? this.latest;
    if (outcome.artifact.interrupted) {
      this.options.onSettled?.(proof.intentId, 'interrupted', proof.sessionId);
      const offer = outcome.artifact.interruption;
      if (offer && typeof offer.token === 'string' && offer.token && Number.isSafeInteger(offer.expiresInMs)
        && offer.expiresInMs > 0 && offer.expiresInMs <= 60_000) {
        this.recoveries.set(ordinal, { proof, token: offer.token, interrupted: true, historyOnly: true,
          expiresAt: this.options.clock.now() + offer.expiresInMs });
      }
      this.publishActions();
      return this.refreshSnapshot();
    }
    return this.runTranscription(proof, ordinal);
  }

  claimRepeat(intentId: string, ordinal?: number, gestureId?: string) {
    const allowed = ordinal === this.nextOrdinal && !this.hasOtherWork();
    const claim = this.options.capture.claimRepeat(intentId, allowed, gestureId, this.capture?.ordinal);
    if (!claim) return;
    if (this.capture) this.capture.cancelled = true;
    this.capture = undefined;
    this.publishActions();
    return claim;
  }

  async cancel(reason = 'dictation_cancelled') {
    if (!this.capture && !this.options.capture.isHeld()) {
      if (this.jobs.has(this.latest)) return this.cancelJob(this.latest);
      await this.options.capture.cancelRefused(reason);
      return this.options.state.getSnapshot();
    }
    if (this.capture) this.capture.cancelled = true;
    this.capture = undefined;
    this.publishActions();
    await this.options.capture.cancel(reason);
    return this.refreshSnapshot();
  }

  async cancelJob(id: number): Promise<EchoSnapshot | undefined> {
    if (this.capture?.ordinal === id && this.capture.stopping) {
      const stopping = this.options.capture.getCapture();
      return this.cancel().catch((error: unknown) => {
        if (stopping) this.options.onSettled?.(stopping.intentId, 'cleared', stopping.sessionId);
        throw error;
      });
    }
    const job = this.jobs.get(id);
    if (!job) return this.options.state.getSnapshot();
    const { proof } = job;
    this.jobs.delete(id);
    this.displays.get(id)?.();
    this.tell(job, () => this.publishActions());
    this.tell(job, () => this.options.onSettled?.(proof.intentId, 'cleared', proof.sessionId));
    const result = await this.options.transcription.cancel(proof.sessionId, proof.intentId);
    this.tell(job, () => this.options.state.apply(result.snapshot));
    return this.options.state.getSnapshot();
  }

  // Only renderer ordinals and a countdown leave this controller. Each retry has a fresh ordinal.
  actions(): DictationActions {
    const pendingJob = this.capture?.stopping ? this.capture.ordinal : [...this.jobs.keys()].at(-1);
    const entries = [...this.recoveries.entries()];
    const first = entries.find(([, entry]) => entry.interrupted) ?? entries[0];
    if (!first) return { pendingJob };
    const [id, entry] = first;
    const secondsRemaining = Math.ceil((entry.expiresAt - this.options.clock.now()) / 1000);
    if (secondsRemaining <= 0) return { pendingJob };
    const count = entries.filter(([, other]) => other.interrupted === entry.interrupted).length;
    return { pendingJob, recovery: { id, secondsRemaining, count,
      ...(entry.interrupted && { interrupted: true }), ...(entry.historyOnly && { historyOnly: true }),
      ...(entry.fallback && { fallback: true }) } };
  }

  private publishActions() {
    if (!this.options.onActions || this.isDisposed) return;
    this.cancelTimer?.();
    this.cancelTimer = undefined;
    const now = this.options.clock.now();
    let delay = Infinity;
    for (const [id, entry] of this.recoveries) {
      const left = entry.expiresAt - now;
      if (left <= 0) this.recoveries.delete(id);
      else delay = Math.min(delay, left % 1000 || 1000);
    }
    if (delay < Infinity) this.cancelTimer = this.options.clock.schedule(() => this.publishActions(), delay);
    this.options.onActions(this.actions());
  }

  advanceEpoch(epoch?: number) {
    if (epoch === undefined || !Number.isSafeInteger(epoch) || epoch <= this.destinationEpoch) return;
    this.destinationEpoch = epoch;
    if (this.recoveries.size) {
      for (const [id, entry] of this.recoveries) if (!entry.interrupted) this.recoveries.delete(id);
      this.publishActions();
    }
  }

  async resolveInterruption(id: number, action: 'recover' | 'discard') {
    const entry = this.recoveries.get(id);
    if (!entry?.interrupted || this.isDisposed) return this.options.state.getSnapshot();
    this.recoveries.delete(id);
    if (entry.expiresAt <= this.options.clock.now()) {
      this.publishActions();
      return this.options.state.getSnapshot();
    }
    if (action === 'recover') {
      this.options.onRecover?.(entry.proof.intentId, entry.proof.sessionId);
      return this.runTranscription(entry.proof, ++this.nextOrdinal, entry);
    }
    this.publishActions();
    try {
      await this.options.transcription.discardInterrupted(entry.proof, entry.token);
    } catch (error) {
      // The native deadline starts at sealing, before the overlay receives its countdown.
      if (!isSttJobError(error) || error.code !== 'invalid_job' || error.stage !== 'settings' || error.retryable) throw error;
    }
    return this.refreshSnapshot();
  }

  async retryLocal(id: number) {
    const entry = this.recoveries.get(id);
    if (!entry || entry.interrupted || this.isDisposed) return this.options.state.getSnapshot();
    this.recoveries.delete(id);
    if (entry.expiresAt <= this.options.clock.now()) {
      this.publishActions();
      return this.options.state.getSnapshot();
    }
    // A retry must never take over another capture's preview or error state.
    const ordinal = ++this.nextOrdinal;
    if (!this.capture && !this.jobs.has(this.latest)) this.latest = ordinal;
    return this.runTranscription(entry.proof, ordinal, entry);
  }

  async dismissLocal(id: number) {
    const entry = this.recoveries.get(id);
    if (!entry || entry.interrupted) return;
    this.recoveries.delete(id);
    this.publishActions();
    await this.options.transcription.dismissLocal(entry.proof, entry.token).catch(() => undefined);
  }

  async dispose() {
    if (this.isDisposed) return;
    this.isDisposed = true;
    this.cancelTimer?.();
    this.options.delivery.dispose();
    await Promise.all([
      this.options.capture.dispose(),
      ...[...this.jobs.keys()].map(id => this.cancelJob(id).catch(() => undefined)),
      ...[...this.recoveries].map(([id, entry]) => entry.interrupted
        ? this.options.transcription.discardInterrupted(entry.proof, entry.token).catch(() => undefined)
        : this.dismissLocal(id))
    ]);
  }

  private async runTranscription(
    proof: ArtifactProof,
    ordinal: number,
    retry?: Recovery
  ): Promise<EchoSnapshot | undefined> {
    const live = () => !this.isDisposed && this.jobs.has(ordinal);
    const isLatest = () => ordinal === this.latest;
    const isReplaced = () => this.options.isReplaced?.(proof) ?? false;
    const job: Job = { proof };
    this.jobs.set(ordinal, job);
    const epoch = this.destinationEpoch;
    const request = retry?.interrupted
      ? this.options.transcription.recoverInterrupted(proof, retry.token)
      : retry ? this.options.transcription.retryLocal(proof, retry.token)
      : this.options.transcription.transcribe(proof);
    let isPublished = false;
    const tell = (announce: () => void) => this.tell(job, announce);
    const publish = (completed: NativeTranscriptionResult, hostedFinal?: HostedFinalDisplay) => {
      isPublished = true;
      tell(() => this.options.onSettled?.(proof.intentId, 'completed', proof.sessionId));
      tell(() => this.options.state.apply(completed.snapshot));
      // The marks of a hosted answer go with the display of it.
      tell(() => this.options.onTranscript(completed.transcript, isReplaced() ? undefined : proof.intentId,
        completed.hostedFinal && !hostedFinal ? undefined : completed.corrections,
        retry?.historyOnly ? { saved: completed.persistence.saved } : undefined, hostedFinal));
    };
    // The overlay hears of a hosted answer before the delivery, and can hold that one back until it has shown the text.
    const publishHosted = (completed: NativeTranscriptionResult) => {
      // The publication itself takes time too, so the limit counts from here.
      const until = this.options.clock.now() + DISPLAY_LIMIT_MS;
      job.isHosted = true;
      const { hostedFinal, jobSequence } = completed;
      const owned = isLatest() && !isReplaced() && this.options.claimPreview?.(proof, jobSequence, hostedFinal!.activation);
      const displays: Display[] = [];
      let isOpen = true, isAbandoned = false;
      const abandon = () => {
        isAbandoned = true;
        this.displays.get(ordinal)?.();
      };
      publish(completed, owned ? { ...hostedFinal!, settled: deliveryOutcome!, awaitPaint: (promise, withdraw) => {
        // A display that fails is over, also one that does not count.
        const painted = promise && Promise.resolve(promise).catch(() => undefined);
        if (!isOpen) return () => undefined;
        if (painted) displays.push({ painted, withdraw });
        return abandon;
      } } : undefined);
      isOpen = false;
      return displays.length ? this.awaitDisplay(ordinal, isAbandoned ? 0 : until, displays) : undefined;
    };
    if (!retry?.historyOnly) this.deliveries++;
    const deliveryOutcome = retry?.historyOnly ? undefined : this.options.delivery.enqueue(
      request.then(value => {
        const task = { delivery: value.delivery, persistence: value.persistence, proof, transcript: value.transcript };
        const painted = value.hostedFinal && live() ? publishHosted(value) : undefined;
        return painted ? painted.then(() => task) : task;
      }), live
    ).then(
      (deliveredAs) => ({ deliveredAs, ok: true as const, unreported: undefined }),
      (error: unknown) => error instanceof DeliveryReportError
        ? { deliveredAs: error.deliveredAs, ok: true as const, unreported: error }
        : { error, ok: false as const }
    ).finally(() => { this.deliveries--; });
    this.publishActions();
    try {
      const completed = await request;
      if (!live()) {
        if (!this.isDisposed) this.options.state.nameResult(completed.snapshot);
        return this.options.state.getSnapshot();
      }
      if (!isPublished) publish(completed);
      if (!deliveryOutcome) return this.options.state.getSnapshot();
      if (!completed.persistence.saved && isLatest()) tell(() => this.options.onPersistenceError());
      const deliveryResult = await deliveryOutcome;
      if (!deliveryResult.ok) throw deliveryResult.error;
      if (deliveryResult.unreported) {
        if (live()) await this.reportFailed(proof, () => isLatest() && live(), deliveryResult.unreported.cause, tell);
      } else if (completed.transcript.fallbackFrom && live() && !isReplaced()) {
        tell(() => this.options.onFallbackDelivered?.(completed.transcript, proof.intentId));
      }
      const { correctionNotice } = completed;
      if (correctionNotice && deliveryResult.deliveredAs && isLatest() && !isReplaced() && live()) {
        tell(() => this.options.onCorrectionNotice?.(correctionNotice, completed.transcript.id, proof.intentId,
          completed.correctionActivation));
      }
      return isLatest() && live() ? completed.snapshot.snapshot : this.options.state.getSnapshot();
    } catch (error) {
      if (!live()) return this.options.state.getSnapshot();
      tell(() => this.options.onSettled?.(proof.intentId, 'cleared', proof.sessionId));
      // Stop can briefly exclude admission without consuming the native proof.
      if (retry && !retry.interrupted && isSttJobError(error) && error.stage === 'local' && error.code === 'artifact_busy' && error.retryable) {
        if (epoch === this.destinationEpoch && retry.expiresAt > this.options.clock.now()) {
          this.recoveries.set(ordinal, retry);
        }
        return this.options.state.getSnapshot();
      }
      if (this.options.onActions && isSttJobError(error) && error.code === 'local_failed' && error.stage === 'local'
        && typeof error.recovery?.token === 'string' && error.recovery.token
        && Number.isInteger(error.recovery.expiresInMs) && error.recovery.expiresInMs > 0 && error.recovery.expiresInMs <= 60_000) {
        const { token, expiresInMs, destinationEpoch, fallback } = error.recovery;
        if (!Number.isSafeInteger(destinationEpoch) || destinationEpoch < this.destinationEpoch) {
          return this.refreshSnapshot();
        }
        this.advanceEpoch(destinationEpoch);
        this.recoveries.set(ordinal, { proof, token, historyOnly: retry?.historyOnly, fallback: fallback === true,
          expiresAt: this.options.clock.now() + expiresInMs });
        this.jobs.delete(ordinal);
        this.publishActions();
        return this.refreshSnapshot();
      }
      // After a hosted answer only its delivery can fail, and nothing takes the place of that error.
      const snapshot = await this.refreshSnapshot().catch((failure: unknown) => {
        if (!job.isHosted) throw failure;
        return this.options.state.getSnapshot();
      });
      if (!live() || (!isLatest() && !retry?.historyOnly)) return snapshot;
      if (retry && !retry.interrupted && isSttJobError(error) && error.stage !== 'history') {
        throw { code: 'local_failed', message: 'Local transcription failed.', stage: 'local', retryable: false,
          ...(error.fallback && { fallback: error.fallback }) };
      }
      throw error;
    } finally {
      if (this.jobs.delete(ordinal)) tell(() => this.publishActions());
    }
  }

  /** Resolves once the first display has settled, or at `until`, or with the end of the job. Without time left, or without the
   * job, there is nothing to wait for. */
  private awaitDisplay(ordinal: number, until: number, displays: Display[]): Promise<void> | undefined {
    const withdraw = () => {
      for (const display of displays) {
        try { display.withdraw?.(); } catch { /* The text goes out in any case. */ }
      }
    };
    const left = until - this.options.clock.now();
    if (left <= 0 || !this.jobs.has(ordinal)) {
      withdraw();
      return;
    }
    return new Promise(resolve => {
      const end = () => {
        if (!this.displays.delete(ordinal)) return;
        stop();
        withdraw();
        resolve();
      };
      const stop = this.options.clock.schedule(end, left);
      this.displays.set(ordinal, end);
      void displays[0].painted.then(end);
    });
  }

  /** A hosted answer is told before its text goes out. Whoever fails to hear of it, or of its end, must cost the user neither the
   * text, nor its cancellation, nor the error of its delivery. */
  private tell(job: Job, announce: () => void) {
    if (!job.isHosted) return announce();
    try {
      if (this.options.isolate) this.options.isolate(announce);
      else announce();
    } catch { /* Nobody can be told of this. */ }
  }

  /** Settles a delivered dictation as a failed one, so that its error comes before anything else about it. */
  private async reportFailed({ intentId, sessionId }: ArtifactProof, current: () => boolean, error: unknown, tell: (announce: () => void) => void) {
    tell(() => this.options.onSettled?.(intentId, 'cleared', sessionId));
    await this.options.state.refresh().catch(() => undefined);
    if (current()) tell(() => this.options.onDeliveryReportError(error));
  }

  private async refreshSnapshot() {
    await this.options.state.refresh();
    return this.options.state.getSnapshot();
  }
}

function artifactProof(artifact: AudioArtifact, intentId: string): ArtifactProof {
  return { artifactId: artifact.artifactId, intentId, sessionId: artifact.sessionId };
}
