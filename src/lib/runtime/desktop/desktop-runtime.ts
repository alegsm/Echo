import { voiceIsolationError, type DestinationChange } from '#lib/core/types.ts';
import type { EchoSettings, ProviderId, RetiredAccount } from '#lib/core/settings.ts';
import type { HistoryEntry } from '#lib/core/transcript.ts';
import type {
  CarriedState,
  DesktopPermissions,
  MicrophoneInput,
  EchoErrorCode,
  EchoRuntime,
  EchoRuntimeEvent,
  EchoSnapshot,
  FallbackFailure,
  PermissionKind,
  PhrasebookFit,
  RepeatOutcome,
  ProviderKeyDeletion,
  ProviderKeySearchOutcome
} from '#lib/core/types.ts';
import { createCaptureIntentController, type CaptureEnd } from '#lib/runtime/desktop/capture-intent-controller.ts';
import { interruptionMessage, runtimeErrorCode, runtimeErrorMessage } from '#lib/runtime/desktop/desktop-error.ts';
import { createDictationController } from '#lib/runtime/desktop/dictation-controller.ts';
import {
  createHotkeyController,
  HotkeyConfigurationError,
  monotonicClock,
  type HotkeyBoundary,
  type HotkeyClock
} from '#lib/runtime/desktop/hotkey-controller.ts';
import {
  createNativeCaptureClient,
  isNativeCaptureError,
  type CaptureEvent,
  type CaptureSession,
  type NativeCaptureBoundary
} from '#lib/runtime/desktop/native-capture-client.ts';
import { createNativeHistoryStore } from '#lib/runtime/desktop/native-history-store.ts';
import { createNativeRuntimeState } from '#lib/runtime/desktop/native-runtime-state.ts';
import { createNativeSettingsStore } from '#lib/runtime/desktop/native-settings-store.ts';
import { createNativeStorageClient } from '#lib/runtime/desktop/native-storage-client.ts';
import { createNativeTranscriptionClient, isSttJobError } from '#lib/runtime/desktop/native-transcription-client.ts';
import { createPartialTranscriptState } from '#lib/runtime/desktop/partial-transcript-state.ts';
import { createDesktopTranscriptDelivery } from '#lib/runtime/desktop/transcript-delivery.ts';
import { createReportedTranscriptDelivery } from '#lib/runtime/desktop/reported-transcript-delivery.ts';
import { setNativeDebugLoggingEnabled } from '#lib/runtime/debug-logging.ts';

/** `gestureId` names a gesture in a recording that ran already. The press that starts one needs none. */
type RepeatGesture = { intentId: string; gestureId?: string; ordinal?: number; claimed: boolean; decided: boolean; outcome: RepeatOutcome };

type DesktopRuntimeOptions = {
  boundary: NativeCaptureBoundary;
  hotkeyBoundary: HotkeyBoundary;
  hotkeyClock?: HotkeyClock;
  hotkeyOwner: boolean;
  /** What the overlay's runtime held when the overlay reloaded itself. */
  carried?: CarriedState;
  syncDiagnostics(enabled: boolean): Promise<void>;
};

/** Composes the disposable metadata-only desktop runtime over native authority. */
export function createDesktopRuntime(options: DesktopRuntimeOptions): EchoRuntime {
  return new DesktopRuntime(options);
}

class DesktopRuntime implements EchoRuntime {
  readonly kind = 'tauri' as const;
  readonly mode = 'desktop' as const;
  private readonly capture;
  private readonly dictation;
  private unlistenLevels?: () => void;
  private readonly history;
  private readonly hotkeys;
  private isDisposed = false;
  private readonly listeners = new Set<(event: EchoRuntimeEvent) => void>();
  /** An event of a hosted answer is on its way to every listener, whichever of them fails. */
  private isIsolated = false;
  /** The last dictation with a hosted answer. Its withdrawal and its error reach every listener too. */
  private hostedId?: string;
  private readonly ready: Promise<void>;
  private readonly partialTranscript = createPartialTranscriptState((projection, endsWait, captureReplaced) => {
    if (!this.options.hotkeyOwner) return;
    const announce = () => {
      if (projection.phase !== 'active') this.retireLevels(projection.dictationId);
      this.emit({ type: 'partial_transcript_changed', projection, ...(captureReplaced && { captureReplaced }) });
    };
    // What withdraws a hosted text or ends a wait goes on after this, such as a cancellation.
    if (endsWait || (projection.phase === 'cleared' && projection.dictationId === this.hostedId)) this.isolate(announce);
    else announce();
  }, (company) => {
    // A wait ends on the way to a native stop or cancel, which a listener that fails must not hold back.
    if (this.options.hotkeyOwner) this.isolate(() => this.emit({ type: 'hosted_wait_changed', company }));
  });
  private readonly settings;
  private readonly state;
  private readonly transcriptDelivery;
  private unlistenEpoch?: () => void;
  private unlistenCredentials: (() => void) | undefined;
  private unlistenRecycle: (() => void) | undefined;
  private unlistenCorrection: (() => void) | undefined;
  private readonly clock: HotkeyClock;
  private recopyOnDoubleTap = false;
  constructor(private readonly options: DesktopRuntimeOptions) {
    this.clock = options.hotkeyClock ?? monotonicClock;
    const captureClient = createNativeCaptureClient(options.boundary);
    const storageClient = createNativeStorageClient(options.boundary);
    this.settings = createNativeSettingsStore(storageClient);
    this.state = createNativeRuntimeState(options.boundary, (result, owner) => this.emit({ type: 'result_named', result, owner }),
      options.carried);
    this.history = createNativeHistoryStore({
      client: storageClient,
      onChanged: (event) => this.emit({ type: 'history_changed', recordId: event.recordId })
    });
    this.transcriptDelivery = createDesktopTranscriptDelivery({
      boundary: options.boundary
    });
    const transcription = createNativeTranscriptionClient(options.boundary);
    const delivery = createReportedTranscriptDelivery({
      client: transcription,
      delivery: this.transcriptDelivery
    });
    this.capture = createCaptureIntentController({
      client: captureClient,
      purpose: 'push_to_talk',
      onIntent: (id) => this.partialTranscript.begin(id),
      onConfirmationFailed: (error) => void this.failConfirmation(error),
      clock: this.clock,
      isRecording: () => this.isNativeState('recording'),
      isStopping: () => this.isNativeState('stopping'),
      onOutcomeLost: (end) => {
        if (this.capture.getCapture()?.intentId === end.intentId) void this.settle(() => this.dictation.stop(end));
        else void this.finishOlder(end);
      }
    });
    this.dictation = createDictationController({
      capture: this.capture,
      delivery,
      clock: this.clock,
      onActions: options.hotkeyOwner ? actions => this.emit({ type: 'dictation_actions_changed', ...actions }) : undefined,
      onSettled: (id, phase, sessionId) => this.partialTranscript.settle(id, phase, sessionId),
      onRecover: (id, sessionId) => this.partialTranscript.reopen(id, sessionId),
      isReplaced: (proof) => this.partialTranscript.isReplaced(proof),
      onFallbackDelivered: (transcript, dictationId) => this.emit({ type: 'fallback_delivered', transcript, dictationId }),
      onCorrectionNotice: options.hotkeyOwner ? (notice, transcriptId, dictationId, activation) =>
        this.emit({ type: 'correction_notice', notice, transcriptId, dictationId, activation }) : undefined,
      onDeliveryReportError: (error) => {
        const code = runtimeErrorCode(error);
        this.emitError(code, runtimeErrorMessage(error, code));
      },
      onPersistenceError: () => this.emitError(
        'history_write_failed',
        'Transcript completed, but history could not be saved.'
      ),
      onTranscript: (transcript, dictationId, corrections, recovered, hostedFinal) => {
        const completed: EchoRuntimeEvent = {
          ...(recovered && { recovered }),
          type: 'transcript_completed', transcript, dictationId,
          ...(options.hotkeyOwner && corrections ? { corrections } : {})
        };
        // A result that native never named, or has named another one after, does not take the preview over.
        if (!hostedFinal) this.emit(completed);
        else if (this.state.getNewestResult()?.id === transcript.id) this.emit({ ...completed, hostedFinal });
        else this.emit({ ...completed, corrections: undefined });
      },
      claimPreview: (proof, jobSequence, activation) => {
        this.hostedId = proof.intentId;
        return options.hotkeyOwner && this.partialTranscript.claimPreview(proof, jobSequence, activation);
      },
      isolate: (announce) => this.isolate(announce),
      state: this.state,
      transcription
    });
    this.hotkeys = createHotkeyController<RepeatGesture>({
      boundary: options.hotkeyBoundary,
      bindRepeat: (_, isRecording) => this.bindRepeat(isRecording),
      onStage: ({ intentId, gestureId }) => {
        this.retireLevels(intentId);
        this.partialTranscript.freeze(intentId);
        if (gestureId) this.capture.stageGesture(gestureId);
      },
      onHold: ({ gestureId }) => {
        if (gestureId) this.capture.holdGesture(gestureId);
      },
      isEnding: () => this.capture.isEnding(),
      onDecided: (gesture) => {
        gesture.decided = true;
        this.capture.decide(gesture.intentId);
      },
      onRevoke: ({ intentId }) => {
        void captureClient.cancel(intentId, undefined, 'repeat_revoked').catch(() => undefined);
      },
      onError: (error) => this.emitShortcutError(error),
      clock: this.clock,
      onCancel: async (gesture) => gesture
        ? this.repeat(gesture)
        : (await this.cancelCapture()).ok,
      onHandsFreeChanged: (active) => {
        if (options.hotkeyOwner) this.emit({ type: 'hands_free_changed', active });
      },
      onPress: async (gesture) => {
        await this.ready;
        if (gesture?.claimed || this.isDisposed) return false;
        return (await this.settle(() => this.dictation.start(gesture?.intentId, gesture?.ordinal,
          gesture?.decided === false))).state === 'recording';
      },
      onRepeatSettled: ({ outcome }) => this.emit({ type: 'repeat_result', outcome }),
      onRelease: async () => { await this.stopRecording(); }
    });
    this.state.subscribe((snapshot, owner) => {
      this.emit({ type: 'state_changed', snapshot, owner });
    });
    this.settings.subscribe((settings) => {
      this.dictation.advanceEpoch(this.settings.destinationEpoch());
      void this.applySettings(settings);
      this.emit({ type: 'settings_changed' });
    });
    this.ready = this.initialize(captureClient);
  }

  async startRecording() {
    this.hotkeys.revokeRepeat();
    await this.ready;
    return this.settle(() => this.dictation.start());
  }

  async stopRecording() {
    this.hotkeys.revokeRepeat();
    this.retireLevels();
    if (this.hotkeys.hasIntent()) this.hotkeys.reset(true);
    this.partialTranscript.stop();
    await this.ready;
    return this.settle(() => this.dictation.stop());
  }

  async cancelRecording(pendingJob?: number) {
    if (pendingJob === undefined) return (await this.cancelCapture()).snapshot;
    // The job may be older than what is on screen, and settles its own capture.
    return (await this.settleOutcome(() => this.dictation.cancelJob(pendingJob), true)).snapshot;
  }

  async resolveInterruption(id: number, action: 'recover' | 'discard') {
    if (!this.options.hotkeyOwner || this.isDisposed) return;
    if (action === 'recover') this.hotkeys.revokeRepeat();
    await this.settleOutcome(() => this.dictation.resolveInterruption(id, action), true);
  }

  async retryLocal(id: number) {
    if (!this.options.hotkeyOwner || this.isDisposed) return;
    this.hotkeys.revokeRepeat();
    await this.settleOutcome(() => this.dictation.retryLocal(id), true);
  }

  async dismissLocal(id: number) {
    if (!this.options.hotkeyOwner || this.isDisposed) return;
    await this.dictation.dismissLocal(id);
  }

  async copyTranscript(id: string) {
    await this.ready;
    const transcript = await this.history.findRecord(id);
    if (!transcript) return;
    await this.transcriptDelivery.copy(transcript);
  }

  async copyOriginalText(entry: HistoryEntry) {
    await this.ready;
    if (entry.originalText === undefined) return;
    await this.transcriptDelivery.copy({ ...entry, text: entry.originalText });
  }

  async listHistory(limit: number) {
    await this.ready;
    return this.history.list(limit);
  }

  async getHistoryCount() {
    await this.ready;
    return this.history.getTotalCount();
  }

  async deleteTranscript(id: string) {
    await this.ready;
    return this.history.delete(id);
  }

  async clearHistory() {
    await this.ready;
    return this.history.clear();
  }

  async previewHistoryRetention(retentionDays: number | undefined) {
    await this.ready;
    const preview = await this.history.previewRetention(retentionDays);
    return { deleteCount: preview.deleteCount, retainCount: preview.retainCount };
  }

  getSettingsRevision() {
    return this.settings.getRevision();
  }

  async getSettings() {
    await this.ready;
    const current = this.settings.get() ?? await this.settings.reload();
    if (!current) throw new Error('Desktop settings are unavailable.');
    return current;
  }

  async updateSettings(patch: Partial<EchoSettings>, change?: DestinationChange) {
    await this.ready;
    return this.settings.update(patch, change);
  }

  async getPhrasebookFit() {
    await this.ready;
    return this.options.boundary.invoke<PhrasebookFit>('get_phrasebook_fit');
  }

  async getSnapshot() {
    await this.ready;
    return this.requireSnapshot();
  }

  subscribe(listener: (event: EchoRuntimeEvent) => void) {
    if (this.isDisposed) return () => undefined;
    this.listeners.add(listener);
    const result = this.state.getNewestResult(), owner = this.state.getOwner();
    if (result) listener({ type: 'result_named', result, owner });
    const snapshot = this.state.getSnapshot();
    if (snapshot) listener({ type: 'state_changed', snapshot, owner });
    if (this.options.hotkeyOwner) listener({ type: 'hands_free_changed', active: this.hotkeys.isHandsFree() });
    if (this.options.hotkeyOwner) listener({ type: 'dictation_actions_changed', ...this.dictation.actions() });
    const projection = this.partialTranscript.getProjection();
    if (this.options.hotkeyOwner && projection) listener({ type: 'partial_transcript_changed', projection });
    const company = this.partialTranscript.getSlowCompany();
    if (company) listener({ type: 'hosted_wait_changed', company });
    return () => this.listeners.delete(listener);
  }

  async listMicrophoneInputs() {
    await this.ready;
    return this.options.boundary.invoke<MicrophoneInput[]>('list_microphone_inputs');
  }

  async getDesktopPermissions() {
    await this.ready;
    return this.options.boundary.invoke<DesktopPermissions>('get_desktop_permissions');
  }

  async requestDesktopPermission(kind: PermissionKind) {
    await this.ready;
    return this.options.boundary.invoke<DesktopPermissions>('request_desktop_permission', { kind });
  }

  async openDesktopPermissionSettings(kind: PermissionKind) {
    await this.ready;
    await this.options.boundary.invoke<void>('open_desktop_permission_settings', { kind });
  }

  async probeProviderKey(params: { providerId: ProviderId }) {
    await this.ready;
    try {
      return await this.options.boundary.invoke<{
        ok: true;
        providerId: ProviderId;
        providerModel: string;
        timings: { backendMs: number; providerMs: number };
      }>('probe_provider', { request: { providerId: params.providerId } });
    } finally {
      // Rust recorded the answer either way. A failed reload never hides it; the
      // committed-settings event reloads again.
      await this.settings.reload().catch(() => undefined);
    }
  }

  async deleteProviderApiKey(providerId: RetiredAccount) {
    await this.ready;
    const outcome = await this.options.boundary.invoke<ProviderKeyDeletion>('delete_provider_api_key', { providerId });
    // A failed reload never discards the native outcome; the committed-settings event reloads again.
    await this.settings.reload().catch(() => undefined);
    return outcome;
  }

  async findProviderApiKey(providerId: ProviderId) {
    await this.ready;
    const { outcome } = await this.options.boundary.invoke<{ outcome: ProviderKeySearchOutcome }>(
      'find_provider_api_key', { providerId });
    // Only adoption commits a settings revision. A failed reload never discards the native outcome;
    // the committed-settings event reloads again.
    if (outcome === 'found') await this.settings.reload().catch(() => undefined);
    return outcome;
  }

  async getProviderApiKeyPresence() {
    await this.ready;
    return this.options.boundary.invoke<Record<ProviderId, boolean>>('provider_api_key_presence');
  }

  async dispose() {
    if (this.isDisposed) return;
    this.retireLevels();
    if (this.hotkeys.hasIntent()) this.hotkeys.reset();
    this.isDisposed = true;
    this.listeners.clear();
    if (this.unlistenLevels) void Promise.resolve().then(this.unlistenLevels).catch(() => undefined);
    this.unlistenLevels = undefined;
    this.unlistenEpoch?.();
    this.unlistenCredentials?.();
    this.unlistenCredentials = undefined;
    this.unlistenRecycle?.();
    this.unlistenRecycle = undefined;
    this.unlistenCorrection?.();
    this.unlistenCorrection = undefined;
    this.settings.dispose();
    this.history.dispose();
    this.state.dispose();
    this.partialTranscript.dispose();
    setNativeDebugLoggingEnabled(undefined);
    await Promise.all([this.hotkeys.dispose(), this.dictation.dispose()]);
  }

  private async initialize(captureClient: ReturnType<typeof createNativeCaptureClient>) {
    if (this.options.hotkeyOwner) {
      const stop = await this.options.boundary.listen<number>('echo-destination-epoch', event =>
        this.dictation.advanceEpoch(event.payload));
      if (this.isDisposed) return stop();
      this.unlistenEpoch = stop;
    }
    await Promise.all([this.settings.start(), this.state.start(), this.history.start()]);
    if (this.isDisposed) return;
    if (this.options.hotkeyOwner) await this.partialTranscript.start(this.options.boundary, (event) => this.onCapture(event));
    if (this.isDisposed) return;
    await this.listenForCredentialChanges();
    if (this.isDisposed) return;
    if (this.options.hotkeyOwner) {
      await this.listenForRecycleRequests();
      if (this.isDisposed) return;
      await this.listenForCorrectionEnds();
      if (this.isDisposed) return;
      // The optional meter must never hold up shortcut registration or teardown.
      void captureClient.listenLevels(event => {
        if (this.isDisposed || this.state.getSnapshot()?.state !== 'recording' || !this.capture.acceptLevel(event)) return;
        const { intentId, sessionId, measuredAtMs, level } = event;
        this.emit({ type: 'recording_level', intentId, sessionId, measuredAtMs, level });
      }).then(stop => {
        if (this.isDisposed) return stop();
        this.unlistenLevels = stop;
      }).catch(() => undefined);
      await this.hotkeys.start();
    }
  }

  private retireLevels(id?: string) {
    if (!this.options.hotkeyOwner) return;
    this.clearLevels(this.capture.retireLevels(id));
  }

  private clearLevels(session?: CaptureSession) {
    if (session) this.emit({ type: 'recording_level', intentId: session.intentId,
      sessionId: session.sessionId, measuredAtMs: Date.now(), level: null });
  }

  private async isNativeState(state: EchoSnapshot['state']) {
    await this.state.refresh();
    return this.state.getSnapshot()?.state === state;
  }

  private onCapture(event: CaptureEvent) {
    this.capture.noteSession(event);
    if (this.capture.noteEnd(event)) {
      if (!event.error) void this.finishOlder(event);
      else if (this.dictation.isIdle()) this.tellFault(event);
      return;
    }
    if (!this.dictation.matchesCapture(event)) return;
    if (event.phase === 'stopping' || event.phase === 'idle') this.retireLevels();
    // From here on the recording belongs to native, and its outcome follows. No key may take it away before that.
    if (event.phase === 'stopping' && this.capture.noteEnding()) this.hotkeys.reset(true);
    if (event.phase === 'recording') {
      this.emit({ type: 'recording_progress', intentId: event.intentId!, sessionId: event.sessionId!,
        ...(event.microphoneFallback === true && { microphoneFallback: true }),
        elapsedMs: event.elapsedMs, limitMs: event.limitMs });
    }
    if (event.phase !== 'idle') return;
    if (event.outcome === 'artifact_created' && event.artifactId) {
      this.hotkeys.reset(true);
      void this.settle(() => this.dictation.stop(event));
    } else if (event.error) {
      this.hotkeys.reset(true);
      this.partialTranscript.clear(event.intentId!, 'cleared', event.sessionId!);
      this.tellFault(event);
      void this.settle(() => this.dictation.cancel());
    }
  }

  /** A failure after start has no pending command to reject. */
  private tellFault({ error, interrupted }: CaptureEvent) {
    if (interrupted && error && error !== 'capture_cancelled') {
      const code = error === 'voice_isolation_unavailable' ? error
        : ['recording_too_short', 'low_signal'].includes(error) ? 'empty_audio' : 'capture_failed';
      this.emitError(code, interruptionMessage(error), true);
    } else if (error === 'voice_isolation_unavailable') {
      this.emitError(error, voiceIsolationError);
    }
  }

  /** Sends or offers a recording that native ended while a newer press had its place already. The shortcut, the preview and the
   * level belong to the newer one and stay. A failure is told only if nothing newer goes on. */
  private async finishOlder(end: CaptureEnd) {
    try {
      await this.dictation.stop(end);
    } catch (error) {
      await this.state.refresh().catch(() => undefined);
      if (!this.dictation.isIdle()) return;
      const code = runtimeErrorCode(error);
      this.emitError(code, runtimeErrorMessage(error, code), isNativeCaptureError(error) && error.stage === 'interruption');
    }
  }

  private async failConfirmation(error: unknown) {
    this.hotkeys.reset(true);
    this.retireLevels();
    await this.settle(async () => {
      await this.dictation.cancel('confirmation_failed').catch(() => undefined);
      throw error;
    });
  }

  private async applySettings(settings: EchoSettings) {
    this.recopyOnDoubleTap = settings.recopyOnDoubleTap;
    setNativeDebugLoggingEnabled(settings.debugLoggingEnabled);
    await this.options.syncDiagnostics(settings.debugLoggingEnabled).catch(() => undefined);
    if (!this.options.hotkeyOwner) return;
    await this.hotkeys
      .configure(settings.pushToTalkShortcut, settings.fallbackShortcut)
      .catch((error: unknown) => this.emitShortcutError(error));
  }

  private bindRepeat(isRecording: boolean): RepeatGesture | undefined {
    if (!this.recopyOnDoubleTap) return;
    const unclaimed = { claimed: false, outcome: 'cancelled' } as const;
    if (!isRecording) {
      return { ...unclaimed, intentId: crypto.randomUUID(), ordinal: this.dictation.repeatOrdinal(), decided: false };
    }
    const gestureId = crypto.randomUUID(), ordinal = this.dictation.heldOrdinal();
    const intentId = this.capture.armGesture(gestureId);
    return intentId ? { ...unclaimed, intentId, gestureId, ordinal, decided: true } : undefined;
  }

  private async repeat(gesture: RepeatGesture) {
    gesture.claimed = true;
    const claim = this.dictation.claimRepeat(gesture.intentId, this.recopyOnDoubleTap ? gesture.ordinal : undefined,
      gesture.gestureId);
    if (!claim) return;
    this.clearLevels(claim.session);
    this.partialTranscript.clear(gesture.intentId);
    if (!claim.cancellation) {
      gesture.outcome = 'busy';
      return;
    }
    gesture.outcome = await claim.cancellation.catch(() => 'cancelled' as const);
    await this.state.refresh().catch(() => undefined);
  }

  private async cancelCapture() {
    this.hotkeys.revokeRepeat();
    this.retireLevels();
    if (this.hotkeys.hasIntent()) this.hotkeys.reset();
    await this.ready;
    this.partialTranscript.clear();
    return this.settleOutcome(() => this.dictation.cancel());
  }

  private async listenForCredentialChanges() {
    const pending = await this.options.boundary.listen('echo-credentials-updated', () => {
      this.emit({ type: 'credentials_updated' });
    });
    if (this.isDisposed) pending();
    else this.unlistenCredentials = pending;
  }

  private async listenForRecycleRequests() {
    const pending = await this.options.boundary.listen('echo-overlay-recycle', () => {
      this.emit({ type: 'recycle_requested', carried: this.state.getCarried() });
    });
    if (this.isDisposed) pending();
    else this.unlistenRecycle = pending;
  }

  private async listenForCorrectionEnds() {
    const pending = await this.options.boundary.listen<number>('echo-correction-ended', ({ payload: activation }) => {
      this.isolate(() => {
        // The preview goes back to the speech before the overlay hears why.
        this.partialTranscript.correctionEnded(activation);
        this.emit({ type: 'correction_ended', activation });
      });
    });
    if (this.isDisposed) pending();
    else this.unlistenCorrection = pending;
  }

  private async settle(action: () => Promise<EchoSnapshot | undefined>) {
    return (await this.settleOutcome(action)).snapshot;
  }

  /** Reports a failed action as an error event; `ok` tells callers that must not continue after it. */
  private async settleOutcome(action: () => Promise<EchoSnapshot | undefined>, preserveCapture = false) {
    let dictationId = this.partialTranscript.getProjection()?.dictationId;
    // The capture that the action is about. Native may show another one of the same dictation by now.
    let own = this.capture.getCapture();
    try {
      const pending = action();
      dictationId = this.partialTranscript.getProjection()?.dictationId;
      own = this.capture.getCapture() ?? own;
      return { ok: true, snapshot: (await pending) ?? this.requireSnapshot() };
    } catch (error) {
      if (!preserveCapture && dictationId) {
        this.partialTranscript.settle(dictationId, 'cleared', own?.intentId === dictationId ? own.sessionId : undefined);
      }
      const code = runtimeErrorCode(error);
      await this.state.refresh().catch(() => undefined);
      // The error of a capture that another one of the same dictation replaced is still told. It only leaves the new one alone.
      if (!dictationId || dictationId === this.partialTranscript.getProjection()?.dictationId) {
        const report = () => this.emitError(code, runtimeErrorMessage(error, code),
          isNativeCaptureError(error) && error.stage === 'interruption', isSttJobError(error) ? error.fallback : undefined);
        if (dictationId && dictationId === this.hostedId) this.isolate(report);
        else report();
      }
      return { ok: false, snapshot: this.requireSnapshot() };
    }
  }

  private requireSnapshot() {
    const snapshot = this.state.getSnapshot();
    if (!snapshot) throw new Error('Desktop runtime snapshot is unavailable.');
    return snapshot;
  }

  private emit(event: EchoRuntimeEvent) {
    if (this.isDisposed) return;
    for (const listener of this.listeners) {
      try {
        listener(event);
      } catch (error) {
        if (!this.isIsolated) throw error;
      }
    }
  }

  private isolate(announce: () => void) {
    const wasIsolated = this.isIsolated;
    this.isIsolated = true;
    try { announce(); } finally { this.isIsolated = wasIsolated; }
  }

  private emitShortcutError(error: unknown) {
    this.emitError('shortcut_conflict', error instanceof HotkeyConfigurationError
      ? error.message : 'Shortcut is already in use.');
  }

  private emitError(code: EchoErrorCode, message: string, interrupted = false, fallback?: FallbackFailure) {
    this.emit({ type: 'error', code, message, ...(interrupted && { interrupted }), ...(fallback && { fallback }) });
  }

}
