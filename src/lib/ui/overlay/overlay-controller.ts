import { hostedModelRequired, LEVEL_LIFETIME_MS } from '#lib/core/types.ts';
import { defaultSettings } from '#lib/core/settings.ts';
import type { DictationActions, EchoErrorCode, EchoRuntimeEvent, EchoSnapshot, FallbackFailure, RepeatOutcome } from '#lib/core/types.ts';
import { emptyShell, reduceShell } from './overlay-shell-phase';
import { emptyPreview, nextPreviewDeadline, reduceOverlayPreview } from './overlay-preview';

const FALLBACK_NOTICE = 'Using the system default microphone';
const LOCAL_FALLBACK_NOTICE = 'Using local fallback…';
const fallbackFailures: Record<FallbackFailure, string> = {
  unavailable: 'Local fallback unavailable. Check Transcription.',
  failed: 'Local transcription failed.'
};
const COPY_NOTICE_MS = 2_000;
const repeatNotices: Record<RepeatOutcome, string> = {
  pasted: 'Paste shortcut sent',
  copied: 'Copied',
  empty: 'No transcript to repeat',
  history_unavailable: 'History unavailable or changed',
  busy: 'Repeat unavailable',
  target_unavailable: 'Can’t verify this text field',
  cancelled: 'Couldn’t confirm cancellation',
  clipboard_failed: 'Clipboard unavailable or changed',
  insertion_failed: 'Paste failed'
};

export const errorLabels: Record<EchoErrorCode, string> = {
  shortcut_conflict: 'Shortcut unavailable',
  microphone_permission_denied: 'Microphone denied',
  microphone_unavailable: 'Microphone unavailable',
  voice_isolation_unavailable: 'Voice isolation unavailable',
  capture_failed: 'Capture failed',
  empty_audio: 'No speech detected',
  hosted_model_required: hostedModelRequired,
  missing_provider_key: 'Provider key missing',
  provider_timeout: 'Provider timed out',
  provider_failed: 'Provider failed',
  local_failed: 'Local transcription failed',
  clipboard_failed: 'Clipboard failed',
  insertion_failed: 'Paste failed',
  history_write_failed: 'History write failed',
  not_implemented: 'Unavailable'
};

export function initialOverlayState() {
  return {
    snapshot: { mode: 'desktop', state: 'idle', activeProviderId: 'groq-whisper-turbo', activeShortcut: defaultSettings.pushToTalkShortcut } as EchoSnapshot,
    actions: {} as DictationActions,
    handsFree: false, actionError: null as string | null, terminalStateVisible: false,
    copyStatus: null as string | null, preview: emptyPreview, shell: emptyShell,
    light: { level: null as number | null },
    recordingProgress: null as Extract<EchoRuntimeEvent, { type: 'recording_progress' }> | null,
    warningAnnouncement: '',
    captureIntentId: undefined as string | undefined,
    transcriptionNotice: '',
    /** Shows from the switch to the local model until its text shows or that dictation ends. */
    fallbackNotice: '',
    /** The finished text of a local fallback, for as long as its success shows. */
    fallbackText: '',
    /** Keeps the generic status silent when a switched dictation is cancelled before the native state follows. */
    fallbackSwitched: false,
    /** A local fallback runs or still waits for its delivery, with or without its notice. */
    fallbackOpen: false,
    /** The finished native result came from an ordinary dictation. Clearing its History record does not change that. */
    ordinaryResult: false,
    compactError: false,
    unsaved: [] as { id: string; text: string }[],
    copyNotice: '', repeatFailed: false,
    copyAnnouncement: ''
  };
}
export type OverlayState = ReturnType<typeof initialOverlayState>;
type OverlayEffects = {
  reducedMotion: boolean | (() => boolean);
  levelVisible?: () => boolean;
  previewSuppressed?: () => boolean;
  refreshPreviewWindow: () => void;
  clearTerminalStateTimer: () => void;
  showTerminalStateTemporarily: () => void;
};

export function overlayPresentation(state: OverlayState) {
  const { snapshot, handsFree, actionError, terminalStateVisible } = state;
  let warningText = '';
  let finalMinute = false;
  if (state.recordingProgress) {
    const remainingSeconds = (state.recordingProgress.limitMs - state.recordingProgress.elapsedMs) / 1000;
    finalMinute = remainingSeconds <= 60;
    if (finalMinute) {
      const countdown = Math.max(0, Math.ceil(remainingSeconds) - 1);
      warningText = `Recording stops in ${Math.floor(countdown / 60)}:${String(countdown % 60).padStart(2, '0')}`;
    } else if (state.recordingProgress.microphoneFallback && state.recordingProgress.elapsedMs < 5_000) {
      warningText = FALLBACK_NOTICE;
    }
  }
  const isBusy = snapshot.state === 'requesting_microphone' || snapshot.state === 'recording';
  const isLoading = snapshot.state === 'stopping' || snapshot.state === 'transcribing' || snapshot.state === 'inserting';
  const recovery = state.actions.recovery;
  const unsavedCount = state.unsaved.length;
  const recoveryNotice = recovery?.interrupted && !isBusy
    ? `Interrupted · Open to recover · ${recovery.secondsRemaining}s`
    : state.compactError && terminalStateVisible && !isBusy && actionError ? actionError
    : unsavedCount > 1 && !isBusy ? `${unsavedCount} unsaved · Open to read`
    : unsavedCount && !isBusy ? 'Not saved · Open to read'
    : recovery && !isBusy && !isLoading && !state.copyNotice
    ? `Local failed · Open to retry · ${recovery.secondsRemaining}s` : '';
  const hasVisibleError = terminalStateVisible && Boolean(actionError || snapshot.lastError || snapshot.state === 'error');
  const hasVisibleSuccess = terminalStateVisible && snapshot.state === 'done';
  const recordingTone = snapshot.state === 'recording' && handsFree ? 'handsFree' : 'active';
  const statusTone = hasVisibleError || recoveryNotice || state.repeatFailed ? 'error'
    : state.copyNotice ? 'copied'
    : hasVisibleSuccess ? 'success'
    : isLoading || (state.fallbackNotice && !isBusy) ? 'loading'
    : finalMinute ? 'warning'
    : isBusy ? recordingTone
    : 'idle';
  const activityText = snapshot.state === 'recording' ? 'Listening'
    : snapshot.state === 'transcribing' ? 'Transcribing'
    : snapshot.state === 'stopping' ? 'Finalizing'
    : snapshot.state === 'inserting' ? 'Pasting'
    : snapshot.state === 'requesting_microphone' ? 'Requesting microphone'
    : 'Working';
  return { isBusy, isLoading, recoveryNotice, hasVisibleError, hasVisibleSuccess, statusTone, activityText, warningText } as const;
}

export function overlayAtRest(state: OverlayState): boolean {
  return overlayPresentation(state).statusTone === 'idle'
    && !state.unsaved.length && !state.actions.recovery && state.actions.pendingJob === undefined
    && !state.transcriptionNotice
    && state.preview.phase === 'hidden'
    && state.shell.phase === 'resting'
    && !state.handsFree
    && state.recordingProgress === null;
}

export function createOverlayController(state: OverlayState, effects: OverlayEffects) {
  const reducedMotion = () => typeof effects.reducedMotion === 'function' ? effects.reducedMotion() : effects.reducedMotion;
  let disposed = false;
  const visible = effects.previewSuppressed ? new Set<string>() : undefined;
  let timerGeneration = 0;
  let levelTimer: ReturnType<typeof setTimeout> | undefined;
  let levelGeneration = 0;
  let visibleSince: number | undefined;
  let levelSession: string | undefined;
  let levelRetired = false;

  function clearLevel() {
    clearTimeout(levelTimer);
    levelGeneration++;
    // A replacement lets the painter see a clear even if a new sample arrives before its next frame.
    state.light = { level: null };
    visibleSince = undefined;
  }

  function syncLevelVisibility() {
    if (!effects.levelVisible?.() || disposed || levelRetired) {
      clearLevel();
    } else {
      visibleSince ??= Date.now();
    }
  }

  function handleLevel(event: Extract<EchoRuntimeEvent, { type: 'recording_level' }>) {
    if (event.intentId !== state.captureIntentId || levelRetired ||
      (state.recordingProgress && state.recordingProgress.sessionId !== event.sessionId) ||
      (levelSession && levelSession !== event.sessionId)) return;
    if (event.level === null) {
      levelRetired = true;
      clearLevel();
      return;
    }
    const age = Date.now() - event.measuredAtMs;
    if (visibleSince === undefined || event.measuredAtMs < visibleSince || !effects.levelVisible?.()
      || !Number.isSafeInteger(event.measuredAtMs) || age < 0 || age > LEVEL_LIFETIME_MS
      || !Number.isFinite(event.level) || event.level < 0 || event.level > 1) return;
    levelSession = event.sessionId;
    clearTimeout(levelTimer);
    const generation = ++levelGeneration;
    state.light.level = event.level;
    levelTimer = setTimeout(() => {
      if (disposed || generation !== levelGeneration) return;
      state.light.level = 0;
    }, LEVEL_LIFETIME_MS - age);
  }

  let noticeTimer: ReturnType<typeof setTimeout> | undefined;
  let notice: { kind: 'gap' | 'retrying'; ordinal?: number } | undefined;
  function showNotice(kind: 'gap' | 'retrying', ordinal: number | undefined) {
    notice = { kind, ordinal };
    state.transcriptionNotice = kind === 'gap' ? 'Transcription gap. Other speech is kept.' : 'Retrying a transcription piece…';
    clearTimeout(noticeTimer);
    noticeTimer = setTimeout(hideNotice, 4_000);
  }
  function showResult(message: string) {
    clearTimeout(noticeTimer);
    notice = undefined;
    state.transcriptionNotice = message;
    noticeTimer = setTimeout(hideNotice, 4_000);
    effects.refreshPreviewWindow();
  }
  function hideNotice() {
    clearTimeout(noticeTimer);
    noticeTimer = undefined;
    notice = undefined;
    state.transcriptionNotice = '';
    effects.refreshPreviewWindow();
  }
  // A delivered fallback result. It waits here while an older job still holds the native state.
  let delivered: { id: string; text: string } | undefined;
  function clearFallback() {
    delivered = undefined;
    state.fallbackOpen = false;
    state.fallbackNotice = '';
    state.fallbackText = '';
  }
  function showDelivered() {
    if (!delivered || isRuntimeBusyState(state.snapshot.state)) return;
    const { id, text } = delivered;
    clearFallback();
    if (state.snapshot.state !== 'done' || state.snapshot.lastTranscript?.id !== id
      || overlayPresentation(state).hasVisibleError) return;
    state.actionError = null;
    state.fallbackText = text;
    effects.showTerminalStateTemporarily();
  }
  // Idle can arrive on either side of the result. Give each notice its own
  // two seconds and alternate a silent suffix for repeated announcements.
  let copyNoticeTimer: ReturnType<typeof setTimeout> | undefined;
  function showCopyNotice(outcome: RepeatOutcome) {
    const text = repeatNotices[outcome] ?? repeatNotices.busy;
    state.repeatFailed = outcome !== 'pasted' && outcome !== 'copied';
    state.copyNotice = text;
    state.copyAnnouncement = state.copyAnnouncement === text ? `${text}\u00a0` : text;
    clearTimeout(copyNoticeTimer);
    copyNoticeTimer = setTimeout(hideCopyNotice, COPY_NOTICE_MS);
    effects.refreshPreviewWindow();
  }
  function hideCopyNotice() {
    clearTimeout(copyNoticeTimer);
    copyNoticeTimer = undefined;
    if (!state.copyNotice) return;
    state.copyNotice = '';
    state.repeatFailed = false;
    state.copyAnnouncement = '';
    state.copyStatus = null;
    effects.refreshPreviewWindow();
  }
  let previewTimer: ReturnType<typeof setTimeout> | undefined;
  function suppressed() {
    return reducedMotion() || effects.previewSuppressed?.() || Boolean(state.copyNotice ||
      state.transcriptionNotice || overlayPresentation(state).recoveryNotice);
  }

  function updatePreview(event: Parameters<typeof reduceOverlayPreview>[1]) {
    if (disposed) return;
    const now = performance.now();
    const prior = state.preview;
    let next = reduceOverlayPreview(prior, event, now, visible);
    if (suppressed()) {
      visible?.clear();
      next = reduceOverlayPreview(next, { type: 'preview_suppressed' }, now);
    }
    if (next === prior) return;
    if (next.dictationId !== prior.dictationId || next.phase === 'hidden') visible?.clear();
    state.preview = next;
    const generation = ++timerGeneration;
    clearTimeout(previewTimer);
    const deadline = nextPreviewDeadline(next);
    if (Number.isFinite(deadline)) {
      const wake = () => {
        if (disposed || generation !== timerGeneration) return;
        const remaining = deadline - performance.now();
        if (remaining > 0) previewTimer = setTimeout(wake, Math.ceil(remaining));
        else updatePreview({ type: 'preview_tick' });
      };
      previewTimer = setTimeout(wake, Math.ceil(Math.max(0, deadline - now)));
    }
    if (prior.phase !== next.phase || prior.text !== next.text) effects.refreshPreviewWindow();
  }

  function handleRuntimeEvent(event: EchoRuntimeEvent) {
    if (disposed) return;
    if (event.type === 'recording_level') return handleLevel(event);
    const before = overlayPresentation(state);
    const hadFallback = Boolean(state.fallbackNotice || state.fallbackText);
    if (event.type === 'dictation_actions_changed') {
      state.actions = { pendingJob: event.pendingJob, recovery: event.recovery };
      if (event.recovery?.interrupted && notice) hideNotice();
    }
    if (event.type === 'repeat_result') showCopyNotice(event.outcome);
    if (event.type === 'error' || (event.type === 'state_changed' &&
        (event.snapshot.state === 'recording' || event.snapshot.state === 'requesting_microphone'))) {
      hideCopyNotice();
    }
    if (event.type === 'partial_transcript_changed') {
      const projection = event.projection;
      if (projection.phase === 'active' && projection.ordinal === -1 &&
          projection.dictationId !== state.captureIntentId) {
        clearLevel();
        levelSession = undefined;
        levelRetired = false;
        state.captureIntentId = projection.dictationId;
        syncLevelVisibility();
        state.recordingProgress = null;
        state.warningAnnouncement = '';
        clearTimeout(noticeTimer);
        notice = undefined;
        state.transcriptionNotice = '';
        clearFallback();
      }
      if (projection.dictationId === state.captureIntentId) {
        if (projection.fallback) {
          state.fallbackNotice = LOCAL_FALLBACK_NOTICE;
          state.fallbackSwitched = true;
          state.fallbackOpen = true;
          // The local model hears every piece again, so a gap or a retry no longer applies.
          if (notice) hideNotice();
        } else if (projection.phase === 'cleared') clearFallback();
      }
      // The live preview keeps the voice pulse; a finished or cleared dictation retires it.
      if (projection.dictationId === state.captureIntentId && projection.phase !== 'active') {
        levelRetired = true;
        clearLevel();
      }
      if (projection.dictationId === state.captureIntentId && projection.phase === 'active' && projection.status) {
        // A gap notice always runs its full time; a recovery clears only its own piece's retry notice.
        const ordinal = projection.statusOrdinal;
        if (projection.status === 'gap') showNotice('gap', ordinal);
        else if (projection.status === 'retrying' && notice?.kind !== 'gap') showNotice('retrying', ordinal);
        else if (projection.status === 'recovered' && notice?.kind === 'retrying' && notice.ordinal === ordinal) hideNotice();
        effects.refreshPreviewWindow();
      }
    }
    if (event.type === 'recording_progress' && event.intentId === state.captureIntentId &&
        (state.snapshot.state === 'recording' || state.snapshot.state === 'requesting_microphone')) {
      // Capture-begin projections own intent identity; native progress owns the clock.
      const previous = state.recordingProgress;
      if (!previous || (event.sessionId === previous.sessionId && event.elapsedMs >= previous.elapsedMs)) {
        state.recordingProgress = event;
        const warning = overlayPresentation(state).warningText;
        state.warningAnnouncement = warning && warning !== FALLBACK_NOTICE
          ? 'Recording stops in one minute.' : warning;
      }
    }
    // Intent resets before the native stop completes. Keep amber until capture exits.
    if (event.type === 'hands_free_changed' && (event.active || state.snapshot.state !== 'recording')) {
      state.handsFree = event.active;
    }
    if (event.type === 'state_changed') {
      const { lastTranscript } = event.snapshot;
      if (event.snapshot.state !== 'done') {
        state.fallbackText = '';
        state.ordinaryResult = false;
      } else if (lastTranscript) {
        state.ordinaryResult = !lastTranscript.fallbackFrom;
        // The native result arrives before the runtime starts to deliver it.
        if (lastTranscript.fallbackFrom && isRuntimeBusyState(state.snapshot.state)) state.fallbackOpen = true;
      }
      if (event.snapshot.state !== 'stopping' && event.snapshot.state !== 'transcribing') state.fallbackSwitched = false;
      if (event.snapshot.state === 'idle' || event.snapshot.state === 'error') {
        state.fallbackNotice = '';
        state.fallbackOpen = false;
      }
    }
    if (event.type === 'state_changed' && event.snapshot.state !== 'recording' &&
        event.snapshot.state !== 'requesting_microphone') {
      state.handsFree = false;
      if (notice && !['stopping', 'transcribing'].includes(event.snapshot.state)) {
        clearTimeout(noticeTimer);
        notice = undefined;
        state.transcriptionNotice = '';
      }
      state.recordingProgress = null;
      state.warningAnnouncement = '';
      if (state.preview.phase === 'hidden' && !state.copyNotice && !before.recoveryNotice && !state.transcriptionNotice &&
          !state.fallbackNotice && !state.fallbackText) {
        state.shell = reduceShell(state.shell, { type: 'released', reducedMotion: reducedMotion() });
      }
    }
    updatePreview(event);
    if (event.type === 'state_changed') {
      state.snapshot = event.snapshot;
      if (isRuntimeBusyState(event.snapshot.state)) {
        state.actionError = null;
        state.copyStatus = null;
        state.terminalStateVisible = false;
        effects.clearTerminalStateTimer();
      }
      showDelivered();
    }
    if (event.type === 'fallback_delivered' && event.dictationId === state.captureIntentId) {
      delivered = { id: event.transcript.id, text: event.transcript.text };
      showDelivered();
    }

    if (event.type === 'transcript_completed') {
      state.copyStatus = null;
      // A fallback result keeps its notice until it is delivered. A recovered one never is.
      const awaitsDelivery = Boolean(event.transcript.fallbackFrom) && !event.recovered;
      if (!awaitsDelivery && event.dictationId === state.captureIntentId) {
        state.fallbackNotice = '';
        state.fallbackOpen = false;
      }
      if (event.recovered) {
        if (!event.recovered.saved) {
          const { id, text } = event.transcript;
          if (!state.unsaved.some(item => item.id === id)) state.unsaved.push({ id, text });
        } else if (!before.isBusy) showResult('Recovered to History');
      } else if (!awaitsDelivery && state.snapshot.state === 'done' &&
          state.snapshot.lastTranscript?.id === event.transcript.id) {
        state.actionError = null;
        effects.showTerminalStateTemporarily();
      }
    }

    if (event.type === 'error') {
      state.actionError = event.fallback ? fallbackFailures[event.fallback] : event.message || errorLabels[event.code];
      state.fallbackText = '';
      // The compact overlay shows these itself, because the user must act or has lost speech.
      state.compactError = event.interrupted === true || event.fallback !== undefined || event.code === 'hosted_model_required';
      state.copyStatus = null;
      effects.showTerminalStateTemporarily();
    }
    const after = overlayPresentation(state);
    if (Boolean(before.warningText) !== Boolean(after.warningText)
      || Boolean(before.recoveryNotice) !== Boolean(after.recoveryNotice)
      || hadFallback !== Boolean(state.fallbackNotice || state.fallbackText)) effects.refreshPreviewWindow();
  }

  function isRuntimeBusyState(state: EchoSnapshot['state']) {
    return (
      state === 'requesting_microphone' ||
      state === 'recording' ||
      state === 'stopping' ||
      state === 'transcribing' ||
      state === 'inserting'
    );
  }

  return {
    handleRuntimeEvent,
    dismissUnsaved(id: string) {
      if (state.unsaved[0]?.id !== id) return;
      state.unsaved.shift();
      effects.refreshPreviewWindow();
    },
    syncLevelVisibility,
    hideCopyNotice,
    previewMeasured(ids: string[]) {
      if (disposed || !visible) return;
      visible.clear();
      for (const id of ids) visible.add(id);
      updatePreview({ type: 'preview_measured' });
    },
    motionChanged() {
      if (!disposed && suppressed()) updatePreview({ type: 'preview_suppressed' });
    },
    dispose() {
      disposed = true;
      clearLevel();
      visible?.clear();
      clearTimeout(previewTimer); clearTimeout(noticeTimer); clearTimeout(copyNoticeTimer);
    }
  };
}
