import { hasPreviewSpeech, voiceIsolationError, type DestinationChange } from '#lib/core/types.ts';
import type { EchoSettings, ProviderId } from '#lib/core/settings.ts';
import type {
  DesktopPermissions,
  MicrophoneInput,
  EchoErrorCode,
  EchoRuntime,
  EchoRuntimeEvent,
  EchoSnapshot,
  PermissionKind,
  ProviderKeySearchOutcome
} from '#lib/core/types.ts';
import { createCaptureIntentController } from '#lib/runtime/desktop/capture-intent-controller.ts';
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
import { createNativeTranscriptionClient } from '#lib/runtime/desktop/native-transcription-client.ts';
import { createPartialTranscriptState } from '#lib/runtime/desktop/partial-transcript-state.ts';
import { createDesktopTranscriptDelivery } from '#lib/runtime/desktop/transcript-delivery.ts';
import { createReportedTranscriptDelivery } from '#lib/runtime/desktop/reported-transcript-delivery.ts';
import { setNativeDebugLoggingEnabled } from '#lib/runtime/debug-logging.ts';

/** How long after a delivery settles a double tap of the shortcut copies that transcript again. */
const RECOPY_WINDOW_MS = 10_000;

/** One settled delivery's re-copy window. Each delivery creates a new object, so identity tells slots apart. */
type RecopySlot = { readonly transcriptId: string; readonly armedAt: number };

type RecopyGesture = { slot: RecopySlot; intentId: string; claimed: boolean };

type DesktopRuntimeOptions = {
  boundary: NativeCaptureBoundary;
  hotkeyBoundary: HotkeyBoundary;
  hotkeyClock?: HotkeyClock;
  hotkeyOwner: boolean;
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
  private readonly ready: Promise<void>;
  private readonly partialTranscript = createPartialTranscriptState((projection) => {
    if (!this.options.hotkeyOwner) return;
    if (projection.phase !== 'active' || hasPreviewSpeech(projection)) this.retireLevels(projection.dictationId);
    this.emit({ type: 'partial_transcript_changed', projection });
  });
  private readonly settings;
  private readonly state;
  private readonly transcriptDelivery;
  private unlistenEpoch?: () => void;
  private unlistenCredentials: (() => void) | undefined;
  private unlistenRecycle: (() => void) | undefined;
  private readonly clock: HotkeyClock;
  private recopyOnDoubleTap = false;
  /** The delivered transcript a double tap may copy again; the text stays in native state. */
  private recopySlot: RecopySlot | undefined;

  constructor(private readonly options: DesktopRuntimeOptions) {
    this.clock = options.hotkeyClock ?? monotonicClock;
    const captureClient = createNativeCaptureClient(options.boundary);
    const storageClient = createNativeStorageClient(options.boundary);
    this.settings = createNativeSettingsStore(storageClient);
    this.state = createNativeRuntimeState(options.boundary);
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
      delivery: this.transcriptDelivery,
      onDelivered: options.hotkeyOwner
        ? (transcript) => {
          if (this.isDisposed) return;
          this.recopySlot = { transcriptId: transcript.id, armedAt: this.clock.now() };
        }
        : undefined
    });
    this.capture = createCaptureIntentController({
      client: captureClient,
      purpose: 'push_to_talk',
      onIntent: (id) => this.partialTranscript.begin(id)
    });
    this.dictation = createDictationController({
      capture: this.capture,
      delivery,
      clock: this.clock,
      onActions: options.hotkeyOwner ? actions => this.emit({ type: 'dictation_actions_changed', ...actions }) : undefined,
      onSettled: (id, phase) => this.partialTranscript.clear(id, phase),
      onOrdinaryStop: () => { this.recopySlot = undefined; },
      onPersistenceError: () => this.emitError(
        'history_write_failed',
        'Transcript completed, but history could not be saved.'
      ),
      onTranscript: (transcript, dictationId, corrections, recovered) => this.emit({
        ...(recovered && { recovered }),
        type: 'transcript_completed', transcript, dictationId,
        ...(options.hotkeyOwner && corrections ? { corrections } : {})
      }),
      state: this.state,
      transcription
    });
    this.hotkeys = createHotkeyController({
      boundary: options.hotkeyBoundary,
      bindRecopy: (pressedAt) => this.bindRecopy(pressedAt),
      onError: (error) => this.emitShortcutError(error),
      clock: this.clock,
      onCancel: async (cause, gesture) => cause === 'recopy'
        ? !!gesture && this.cancelRecopy(gesture)
        : (await this.cancelCapture()).ok,
      onHandsFreeChanged: (active) => {
        if (options.hotkeyOwner) this.emit({ type: 'hands_free_changed', active });
      },
      onPress: async (gesture) => {
        await this.ready;
        if (gesture?.claimed || this.isDisposed) return false;
        return (await this.settle(() => this.dictation.start(gesture?.intentId))).state === 'recording';
      },
      onRecopy: (gesture) => this.recopyLatestTranscript(gesture.slot),
      onRelease: async () => { await this.stopRecording(); }
    });
    this.state.subscribe((snapshot) => {
      this.emit({ type: 'state_changed', snapshot });
    });
    this.settings.subscribe((settings) => {
      this.dictation.advanceEpoch(this.settings.destinationEpoch());
      void this.applySettings(settings);
      this.emit({ type: 'settings_changed' });
    });
    this.ready = this.initialize(captureClient);
  }

  async startRecording() {
    await this.ready;
    return this.settle(() => this.dictation.start());
  }

  async stopRecording() {
    this.retireLevels();
    if (this.hotkeys.hasIntent()) this.hotkeys.reset(true);
    await this.ready;
    return this.settle(() => this.dictation.stop());
  }

  async cancelRecording(pendingJob?: number) {
    if (pendingJob === undefined) return (await this.cancelCapture()).snapshot;
    return this.settle(() => this.dictation.cancelJob(pendingJob));
  }

  async resolveInterruption(id: number, action: 'recover' | 'discard') {
    if (!this.options.hotkeyOwner || this.isDisposed) return;
    await this.settleOutcome(() => this.dictation.resolveInterruption(id, action), true);
  }

  async retryLocal(id: number) {
    if (!this.options.hotkeyOwner || this.isDisposed) return;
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
    const expectedRevision = this.settings.getRevision();
    try {
      return await this.settings.update(patch, change);
    } catch (error) {
      if (change || Object.keys(patch).length !== 1 || !patch.providerKeyStatuses
        || this.settings.getRevision() <= expectedRevision) throw error;
      // The store reloads before rejecting. Retry status metadata once if settings advanced.
      return this.settings.update(patch);
    }
  }

  async getSnapshot() {
    await this.ready;
    return this.requireSnapshot();
  }

  subscribe(listener: (event: EchoRuntimeEvent) => void) {
    if (this.isDisposed) return () => undefined;
    this.listeners.add(listener);
    const snapshot = this.state.getSnapshot();
    if (snapshot) listener({ type: 'state_changed', snapshot });
    if (this.options.hotkeyOwner) listener({ type: 'hands_free_changed', active: this.hotkeys.isHandsFree() });
    if (this.options.hotkeyOwner) listener({ type: 'dictation_actions_changed', ...this.dictation.actions() });
    const projection = this.partialTranscript.getProjection();
    if (this.options.hotkeyOwner && projection) listener({ type: 'partial_transcript_changed', projection });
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
    return this.options.boundary.invoke<{
      ok: true;
      providerId: ProviderId;
      providerModel: string;
      timings: { backendMs: number; providerMs: number };
    }>('probe_provider', { request: { providerId: params.providerId } });
  }

  async setProviderApiKey(providerId: ProviderId, apiKey: string) {
    await this.ready;
    await this.options.boundary.invoke('set_provider_api_key', { providerId, apiKey });
    await this.settings.reload();
  }

  async deleteProviderApiKey(providerId: ProviderId) {
    await this.ready;
    await this.options.boundary.invoke('delete_provider_api_key', { providerId });
    await this.settings.reload();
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
    this.recopySlot = undefined;
    this.listeners.clear();
    if (this.unlistenLevels) void Promise.resolve().then(this.unlistenLevels).catch(() => undefined);
    this.unlistenLevels = undefined;
    this.unlistenEpoch?.();
    this.unlistenCredentials?.();
    this.unlistenCredentials = undefined;
    this.unlistenRecycle?.();
    this.unlistenRecycle = undefined;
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

  private onCapture(event: CaptureEvent) {
    if (!this.dictation.matchesCapture(event)) return;
    if (event.phase === 'stopping' || event.phase === 'idle') this.retireLevels();
    if (event.phase === 'recording') {
      this.emit({ type: 'recording_progress', intentId: event.intentId!, sessionId: event.sessionId!,
        ...(event.microphoneFallback === true && { microphoneFallback: true }),
        elapsedMs: event.elapsedMs, limitMs: event.limitMs });
    }
    if (event.phase !== 'idle') return;
    if (event.outcome === 'artifact_created' && event.artifactId) {
      if (event.interrupted) this.partialTranscript.clear(event.intentId!);
      this.hotkeys.reset(true);
      void this.settle(() => this.dictation.stop(event));
    } else if (event.error) {
      this.hotkeys.reset(true);
      this.partialTranscript.clear(event.intentId!);
      // A failure after start has no pending command to reject.
      if (event.interrupted && event.error !== 'capture_cancelled') {
        const code = event.error === 'voice_isolation_unavailable' ? event.error
          : ['recording_too_short', 'low_signal'].includes(event.error) ? 'empty_audio' : 'capture_failed';
        this.emitError(code, interruptionMessage(event.error), true);
      } else if (event.error === 'voice_isolation_unavailable') {
        this.emitError(event.error, voiceIsolationError);
      }
      void this.settle(() => this.dictation.cancel());
    }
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

  private async cancelRecopy(gesture: RecopyGesture) {
    gesture.claimed = true;
    const { intentId } = gesture;
    const claim = this.dictation.claimRecopy(intentId);
    this.clearLevels(claim?.session);
    this.partialTranscript.clear(intentId);
    if (!claim?.cancellation) {
      this.emitError('capture_failed', 'Could not confirm recording cancellation.');
      return false;
    }
    try {
      await claim.cancellation;
      await this.state.refresh();
      return true;
    } catch (error) {
      await this.state.refresh().catch(() => undefined);
      if (this.partialTranscript.getProjection()?.dictationId === intentId) {
        this.emitError('capture_failed', error instanceof Error ? error.message : 'Could not confirm recording cancellation.');
      }
      return false;
    }
  }

  private async cancelCapture() {
    this.retireLevels();
    if (this.hotkeys.hasIntent()) this.hotkeys.reset();
    await this.ready;
    this.partialTranscript.clear();
    return this.settleOutcome(() => this.dictation.cancel());
  }

  /**
   * The first press of a possible double tap reads the setting, the slot and its press time once here.
   * The gesture binds its new capture intent and the slot together.
   */
  private bindRecopy(pressedAt: number): RecopyGesture | undefined {
    const slot = this.recopySlot;
    if (!this.recopyOnDoubleTap || !slot || pressedAt - slot.armedAt > RECOPY_WINDOW_MS) return undefined;
    return { slot, intentId: crypto.randomUUID(), claimed: false };
  }

  /**
   * Runs after the first tap's capture is cancelled, bound to the slot its first press read. After every
   * await the gesture ends silently once the runtime is disposed or that slot was cleared or replaced.
   * Native state decides whether the bound transcript still exists: it must be the snapshot's latest
   * transcript before the copy and still be there once the copy settles. Native drops a deleted record
   * from the snapshot without clearing the slot, so the slot check alone cannot see a deletion.
   * A check that fails before the copy is sent stops the copy; one that fails after it only withholds
   * the notice or the error, because a clipboard write the native side already has cannot be withdrawn.
   * The window running out or the setting turning off after the first press does not end it.
   */
  private async recopyLatestTranscript(slot: RecopySlot) {
    const isBound = () => !this.isDisposed && this.recopySlot === slot;
    const holdsBoundTranscript = () => this.state.getSnapshot()?.lastTranscript?.id === slot.transcriptId;
    if (!isBound()) return;
    try {
      await this.state.refresh();
    } catch (error) {
      if (isBound()) this.emitError('clipboard_failed', runtimeErrorMessage(error, 'clipboard_failed'));
      return;
    }
    const transcript = this.state.getSnapshot()?.lastTranscript;
    if (!isBound() || transcript?.id !== slot.transcriptId || !transcript.text) return;
    const copy = await this.transcriptDelivery.copy(transcript)
      .then(() => ({ ok: true as const }), (error: unknown) => ({ ok: false as const, error }));
    if (!isBound() || !holdsBoundTranscript()) return;
    if (copy.ok) this.emit({ type: 'transcript_recopied' });
    else this.emitError('clipboard_failed', runtimeErrorMessage(copy.error, 'clipboard_failed'));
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
      this.emit({ type: 'recycle_requested' });
    });
    if (this.isDisposed) pending();
    else this.unlistenRecycle = pending;
  }

  private async settle(action: () => Promise<EchoSnapshot | undefined>) {
    return (await this.settleOutcome(action)).snapshot;
  }

  /** Reports a failed action as an error event; `ok` tells callers that must not continue after it. */
  private async settleOutcome(action: () => Promise<EchoSnapshot | undefined>, preserveCapture = false) {
    let dictationId = this.partialTranscript.getProjection()?.dictationId;
    try {
      const pending = action();
      dictationId = this.partialTranscript.getProjection()?.dictationId;
      return { ok: true, snapshot: (await pending) ?? this.requireSnapshot() };
    } catch (error) {
      if (!preserveCapture && dictationId) this.partialTranscript.clear(dictationId);
      const code = runtimeErrorCode(error);
      await this.state.refresh().catch(() => undefined);
      if (!dictationId || dictationId === this.partialTranscript.getProjection()?.dictationId) {
        this.emitError(code, runtimeErrorMessage(error, code), isNativeCaptureError(error) && error.stage === 'interruption');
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
    for (const listener of this.listeners) listener(event);
  }

  private emitShortcutError(error: unknown) {
    this.emitError('shortcut_conflict', error instanceof HotkeyConfigurationError
      ? error.message : 'Shortcut is already in use.');
  }

  private emitError(code: EchoErrorCode, message: string, interrupted = false) {
    this.emit({ type: 'error', code, message, ...(interrupted && { interrupted }) });
  }

}
