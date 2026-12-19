import type { DictationActions, EchoSnapshot, PreviewCorrections } from '#lib/core/types.ts';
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
import type { createTranscriptDeliveryQueue } from '#lib/runtime/desktop/transcript-delivery-queue.ts';

type DictationControllerOptions = {
  capture: ReturnType<typeof createCaptureIntentController>;
  delivery: ReturnType<typeof createTranscriptDeliveryQueue>;
  clock: HotkeyClock;
  onActions?(actions: DictationActions): void;
  onSettled?(intentId: string, phase: 'completed' | 'cleared'): void;
  onPersistenceError(): void;
  onTranscript(transcript: TranscriptRecord, dictationId: string, corrections?: PreviewCorrections): void;
  state: ReturnType<typeof createNativeRuntimeState>;
  transcription: NativeTranscriptionClient;
};

type Recovery = { proof: ArtifactProof; token: string; expiresAt: number };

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
  private latest = 0;
  constructor(private readonly options: DictationControllerOptions) {}

  async start() {
    if (this.options.capture.isHeld()) {
      await this.options.capture.press();
      return this.refreshSnapshot();
    }
    const capture = { ordinal: ++this.nextOrdinal, cancelled: false };
    this.latest = capture.ordinal;
    this.capture = capture;
    this.publishActions();
    try {
      const outcome = await this.options.capture.press();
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
    const outcome = await releasing.catch(error => {
      if (this.capture === capture) this.capture = undefined;
      this.publishActions();
      if (capture?.cancelled || this.isDisposed) return { status: 'cancelled' as const };
      throw error;
    });
    if (outcome.status === 'duplicate') return this.refreshSnapshot();
    if (this.capture === capture) this.capture = undefined;
    if (outcome.status !== 'captured') {
      this.publishActions();
      return this.refreshSnapshot();
    }
    const proof = artifactProof(outcome.artifact, outcome.intentId);
    if (capture?.cancelled || this.isDisposed) {
      await this.options.transcription.cancel(proof.sessionId, proof.intentId).catch(() => undefined);
      return this.options.state.getSnapshot();
    }
    if (!capture) this.latest = ++this.nextOrdinal;
    return this.runTranscription(proof, capture?.ordinal ?? this.latest);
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
    const first = this.recoveries.entries().next().value;
    if (!first) return { pendingJob };
    const [id, entry] = first;
    const secondsRemaining = Math.ceil((entry.expiresAt - this.options.clock.now()) / 1000);
    if (secondsRemaining <= 0) return { pendingJob };
    return { pendingJob, recovery: { id, secondsRemaining, count: this.recoveries.size } };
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
      this.recoveries.clear();
      this.publishActions();
    }
  }

  async retryLocal(id: number) {
    const entry = this.recoveries.get(id);
    if (!entry || this.isDisposed) return this.options.state.getSnapshot();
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
    if (!entry) return;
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
      ...[...this.recoveries.keys()].map(id => this.dismissLocal(id))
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
    const request = retry
      ? this.options.transcription.retryLocal(proof, retry.token)
      : this.options.transcription.transcribe(proof);
    const deliveryTask = request.then((value) => ({
      delivery: value.delivery,
      persistence: value.persistence,
      proof,
      transcript: value.transcript
    }));
    const delivered = this.options.delivery.enqueue(deliveryTask, live);
    const deliveryOutcome = delivered.then(
      () => ({ ok: true as const }),
      (error: unknown) => ({ error, ok: false as const })
    );
    this.publishActions();
    try {
      const completed = await request;
      if (!live()) return this.options.state.getSnapshot();
      this.options.onSettled?.(proof.intentId, 'completed');
      this.options.state.apply(completed.snapshot);
      this.options.onTranscript(completed.transcript, proof.intentId, completed.corrections);
      if (!completed.persistence.saved && ordinal === this.latest) this.options.onPersistenceError();
      const deliveryResult = await deliveryOutcome;
      if (!deliveryResult.ok) throw deliveryResult.error;
      return ordinal === this.latest && live() ? completed.snapshot.snapshot : this.options.state.getSnapshot();
    } catch (error) {
      if (!live()) return this.options.state.getSnapshot();
      this.options.onSettled?.(proof.intentId, 'cleared');
      // Stop can briefly exclude admission without consuming the native proof.
      if (retry && isSttJobError(error) && error.stage === 'local' && error.code === 'artifact_busy' && error.retryable) {
        if (epoch === this.destinationEpoch && retry.expiresAt > this.options.clock.now()) {
          this.recoveries.set(ordinal, retry);
        }
        return this.options.state.getSnapshot();
      }
      if (this.options.onActions && isSttJobError(error) && error.code === 'local_failed' && error.stage === 'local'
        && typeof error.recovery?.token === 'string' && error.recovery.token
        && Number.isInteger(error.recovery.expiresInMs) && error.recovery.expiresInMs > 0 && error.recovery.expiresInMs <= 60_000) {
        const { token, expiresInMs, destinationEpoch } = error.recovery;
        if (!Number.isSafeInteger(destinationEpoch) || destinationEpoch < this.destinationEpoch) {
          return this.refreshSnapshot();
        }
        this.advanceEpoch(destinationEpoch);
        this.recoveries.set(ordinal, { proof, token, expiresAt: this.options.clock.now() + expiresInMs });
        this.jobs.delete(ordinal);
        this.publishActions();
        return this.refreshSnapshot();
      }
      const snapshot = await this.refreshSnapshot();
      if (!live() || ordinal !== this.latest) return snapshot;
      if (retry && isSttJobError(error) && error.stage !== 'history') {
        throw { code: 'local_failed', message: 'Local transcription failed.', stage: 'local', retryable: false };
      }
      throw error;
    } finally {
      if (this.jobs.delete(ordinal)) this.publishActions();
    }
  }

  private async refreshSnapshot() {
    await this.options.state.refresh();
    return this.options.state.getSnapshot();
  }
}

function artifactProof(artifact: AudioArtifact, intentId: string): ArtifactProof {
  return { artifactId: artifact.artifactId, intentId, sessionId: artifact.sessionId };
}
