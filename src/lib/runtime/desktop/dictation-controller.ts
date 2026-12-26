import type { CorrectionNotice, DictationActions, EchoSnapshot, PreviewCorrections } from '#lib/core/types.ts';
import type { TranscriptRecord } from '#lib/core/transcript.ts';
import type { createCaptureIntentController } from '#lib/runtime/desktop/capture-intent-controller.ts';
import type { HotkeyClock } from './hotkey-controller';
import type { AudioArtifact, CaptureEvent } from '#lib/runtime/desktop/native-capture-client.ts';
import type { createNativeRuntimeState } from '#lib/runtime/desktop/native-runtime-state.ts';
import {
  isSttJobError,
  type ArtifactProof,
  type NativeTranscriptionClient
} from '#lib/runtime/desktop/native-transcription-client.ts';
import { DeliveryReportError, type createTranscriptDeliveryQueue } from '#lib/runtime/desktop/transcript-delivery-queue.ts';

type DictationControllerOptions = {
  capture: ReturnType<typeof createCaptureIntentController>;
  delivery: ReturnType<typeof createTranscriptDeliveryQueue>;
  clock: HotkeyClock;
  onActions?(actions: DictationActions): void;
  onSettled?(intentId: string, phase: 'completed' | 'cleared'): void;
  /** The user chose to recover this interrupted dictation. */
  onRecover?(intentId: string): void;
  onFallbackDelivered?(transcript: TranscriptRecord, dictationId: string): void;
  /** Follows the delivery of the newest dictation, after `onFallbackDelivered`. */
  onCorrectionNotice?(notice: CorrectionNotice, transcriptId: string, dictationId: string, activation?: number): void;
  /** The newest text was delivered, but History could not note how. */
  onDeliveryReportError(error: unknown): void;
  onPersistenceError(): void;
  onTranscript(transcript: TranscriptRecord, dictationId: string, corrections?: PreviewCorrections, recovered?: { saved: boolean }): void;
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
  private readonly jobs = new Map<number, ArtifactProof>();
  private readonly recoveries = new Map<number, Recovery>();
  private cancelTimer?: () => void;
  private destinationEpoch = 0;
  private nextOrdinal = 0;
  private stopping = 0;
  private deliveries = 0;
  private latest = 0;
  constructor(private readonly options: DictationControllerOptions) {}

  repeatOrdinal() {
    if (this.capture || this.stopping || this.jobs.size || this.deliveries) return;
    return this.nextOrdinal + 1;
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

  async stop(event?: CaptureEvent) {
    const capture = this.capture;
    const releasing = this.options.capture.release(event);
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
      this.options.onSettled?.(proof.intentId, 'cleared');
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

  claimRepeat(intentId: string, ordinal?: number) {
    const allowed = ordinal === this.nextOrdinal && !this.stopping && !this.jobs.size && !this.deliveries;
    const claim = this.options.capture.claimRepeat(intentId, allowed);
    if (!claim) return;
    if (this.capture) this.capture.cancelled = true;
    this.capture = undefined;
    this.publishActions();
    return claim;
  }

  async cancel(reason = 'dictation_cancelled') {
    if (!this.capture && !this.options.capture.isHeld()) {
      if (this.jobs.has(this.latest)) return this.cancelJob(this.latest);
      return this.options.state.getSnapshot();
    }
    if (this.capture) this.capture.cancelled = true;
    this.capture = undefined;
    this.publishActions();
    await this.options.capture.cancel(reason);
    return this.refreshSnapshot();
  }

  async cancelJob(id: number): Promise<EchoSnapshot | undefined> {
    if (this.capture?.ordinal === id && this.capture.stopping) return this.cancel();
    const proof = this.jobs.get(id);
    if (!proof) return this.options.state.getSnapshot();
    this.jobs.delete(id);
    this.publishActions();
    this.options.onSettled?.(proof.intentId, 'cleared');
    const result = await this.options.transcription.cancel(proof.sessionId, proof.intentId);
    this.options.state.apply(result.snapshot);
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
      this.options.onRecover?.(entry.proof.intentId);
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
    this.jobs.set(ordinal, proof);
    const epoch = this.destinationEpoch;
    const request = retry?.interrupted
      ? this.options.transcription.recoverInterrupted(proof, retry.token)
      : retry ? this.options.transcription.retryLocal(proof, retry.token)
      : this.options.transcription.transcribe(proof);
    if (!retry?.historyOnly) this.deliveries++;
    const deliveryOutcome = retry?.historyOnly ? undefined : this.options.delivery.enqueue(
      request.then(value => ({
        delivery: value.delivery, persistence: value.persistence, proof, transcript: value.transcript
      })), live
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
      this.options.onSettled?.(proof.intentId, 'completed');
      this.options.state.apply(completed.snapshot);
      this.options.onTranscript(completed.transcript, proof.intentId, completed.corrections,
        retry?.historyOnly ? { saved: completed.persistence.saved } : undefined);
      if (!deliveryOutcome) return this.options.state.getSnapshot();
      if (!completed.persistence.saved && ordinal === this.latest) this.options.onPersistenceError();
      const deliveryResult = await deliveryOutcome;
      if (!deliveryResult.ok) throw deliveryResult.error;
      if (deliveryResult.unreported) {
        if (live()) await this.reportFailed(proof.intentId, () => ordinal === this.latest && live(), deliveryResult.unreported.cause);
      } else if (completed.transcript.fallbackFrom && live()) {
        this.options.onFallbackDelivered?.(completed.transcript, proof.intentId);
      }
      if (completed.correctionNotice && deliveryResult.deliveredAs && ordinal === this.latest && live()) {
        this.options.onCorrectionNotice?.(completed.correctionNotice, completed.transcript.id, proof.intentId,
          completed.correctionActivation);
      }
      return ordinal === this.latest && live() ? completed.snapshot.snapshot : this.options.state.getSnapshot();
    } catch (error) {
      if (!live()) return this.options.state.getSnapshot();
      this.options.onSettled?.(proof.intentId, 'cleared');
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
      const snapshot = await this.refreshSnapshot();
      if (!live() || (ordinal !== this.latest && !retry?.historyOnly)) return snapshot;
      if (retry && !retry.interrupted && isSttJobError(error) && error.stage !== 'history') {
        throw { code: 'local_failed', message: 'Local transcription failed.', stage: 'local', retryable: false,
          ...(error.fallback && { fallback: error.fallback }) };
      }
      throw error;
    } finally {
      if (this.jobs.delete(ordinal)) this.publishActions();
    }
  }

  /** Settles a delivered dictation as a failed one, so that its error comes before anything else about it. */
  private async reportFailed(intentId: string, current: () => boolean, error: unknown) {
    this.options.onSettled?.(intentId, 'cleared');
    await this.options.state.refresh().catch(() => undefined);
    if (current()) this.options.onDeliveryReportError(error);
  }

  private async refreshSnapshot() {
    await this.options.state.refresh();
    return this.options.state.getSnapshot();
  }
}

function artifactProof(artifact: AudioArtifact, intentId: string): ArtifactProof {
  return { artifactId: artifact.artifactId, intentId, sessionId: artifact.sessionId };
}
