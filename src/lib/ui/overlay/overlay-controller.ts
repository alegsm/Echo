import { hostedModelRequired, LEVEL_LIFETIME_MS } from '#lib/core/types.ts';
import { companyName, defaultSettings, type KeyProvider } from '#lib/core/settings.ts';
import type { CorrectionNotice, DictationActions, EchoErrorCode, EchoRuntimeEvent, EchoSnapshot, FallbackFailure, HostedFinalDisplay, NamedResult, RepeatOutcome } from '#lib/core/types.ts';
import { emptyShell, reduceShell } from './overlay-shell-phase';
import { emptyPreview, nextPreviewDeadline, reduceOverlayPreview, type PreviewWord } from './overlay-preview';

const FALLBACK_NOTICE = 'Using the system default microphone';
const LOCAL_FALLBACK_NOTICE = 'Using local fallback…';
const fallbackFailures: Record<FallbackFailure, string> = {
  unavailable: 'Local fallback unavailable. Check Transcription.',
  failed: 'Local transcription failed.'
};
const correctionNotices: Record<CorrectionNotice, string> = {
  timeout: 'AI Correction timed out',
  skipped: 'AI Correction skipped'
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

/**
 * The newest result, by transcript id, and only if a local fallback produced it. It outlives its History record and older
 * work that still runs, until another result replaces it. Without it a finished state shows as native reports it, unless
 * the result that owns it is a fallback.
 * A fallback counts as finished only while it is `shown`. Its own delivery takes it there, and its own cancellation or
 * failure, or a new recording, makes it `over`. Only a `result_named` event starts or replaces this record, and the
 * runtime orders those by the native sequence. A native snapshot changes neither the record nor its delivery.
 */
export type FallbackResult = { id: string; delivery: 'open' | 'delivered' | 'shown' | 'over' };

export function initialOverlayState() {
  return {
    snapshot: { mode: 'desktop', state: 'idle', activeProviderId: 'groq-whisper-turbo', activeShortcut: defaultSettings.pushToTalkShortcut } as EchoSnapshot,
    actions: {} as DictationActions,
    handsFree: false, actionError: null as string | null, terminalStateVisible: false,
    copyStatus: null as string | null, preview: emptyPreview, shell: emptyShell,
    /** The generation of the preview whose delivery waits until a frame has shown it. */
    awaitingPaint: undefined as number | undefined,
    light: { level: null as number | null },
    recordingProgress: null as Extract<EchoRuntimeEvent, { type: 'recording_progress' }> | null,
    warningAnnouncement: '',
    /** The runtime names the company that is slow to answer, for as long as it is. */
    slowCompany: undefined as KeyProvider | undefined,
    /** A company was slow for the dictation on screen, whose text or end is still to come. */
    awaitsSlowText: false,
    captureIntentId: undefined as string | undefined,
    transcriptionNotice: '',
    /** Shows from the switch to the local model until its text shows or that dictation ends. */
    fallbackNotice: '',
    /** The finished text of a local fallback, for as long as its success shows. */
    fallbackText: '',
    /** Keeps the generic status silent when a switched dictation is cancelled before the native state follows. */
    fallbackSwitched: false,
    fallbackResult: undefined as FallbackResult | undefined,
    /** A fallback hides a finished native state that no error has ended since. */
    doneHidden: false,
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
  /** Whether a frame has already shown exactly these words, and nothing has moved or hidden them since. */
  isPainted?: (words: PreviewWord[]) => boolean;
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
  // A slow company matters less than an error or the end of the recording, and shows again after them.
  const waitText = state.slowCompany && !warningText && statusTone !== 'error'
    ? `${companyName(state.slowCompany)} servers are taking too long to respond` : '';
  const activityText = snapshot.state === 'recording' ? 'Listening'
    : snapshot.state === 'transcribing' ? 'Transcribing'
    : snapshot.state === 'stopping' ? 'Finalizing'
    : snapshot.state === 'inserting' ? 'Pasting'
    : snapshot.state === 'requesting_microphone' ? 'Requesting microphone'
    : 'Working';
  return { isBusy, isLoading, recoveryNotice, hasVisibleError, hasVisibleSuccess, statusTone, activityText, warningText, waitText } as const;
}

/** The polite status that a fallback decides, silence included, or `undefined` when the ordinary status applies. */
export function fallbackStatus(state: OverlayState): string | undefined {
  // An interruption offer can cover the notice or the tag of a fallback, never the one status of either.
  if (state.fallbackText) return 'Transcribed on this Mac.';
  // One status from the switch to the result replaces the generic ones.
  if (state.fallbackNotice) return state.fallbackNotice;
  if (state.fallbackSwitched || (state.fallbackResult && state.snapshot.state === 'done')) return '';
}

export function overlayAtRest(state: OverlayState): boolean {
  return overlayPresentation(state).statusTone === 'idle'
    && !state.unsaved.length && !state.actions.recovery && state.actions.pendingJob === undefined
    && !state.transcriptionNotice && !state.slowCompany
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
      // The runtime ends the level the moment the user lets go.
      if (state.preview.activation !== undefined) updatePreview({ type: 'preview_released' });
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
    // This message replaces a correction notice on screen, which has its own time after it.
    if (correction?.shown && state.transcriptionNotice === correction.text) correction.shown = false;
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
    showCorrection();
  }
  // What to say about the correction of the newest delivered text. It waits until the preview and every message that
  // matters more are gone, and it ends with that dictation. `shown` follows it to its end on screen.
  let correction: { transcriptId: string; activation?: number; text: string; shown: boolean } | undefined;
  // The finished text of the current dictation. An older one can finish after it and is never the newest.
  let completedId: string | undefined;
  // The last activation of a hosted model that native ended. The end can overtake the notice it makes void.
  let endedActivation = 0;
  function showCorrection() {
    if (disposed || !correction || correction.shown || state.preview.phase !== 'hidden' || state.copyNotice
      || state.transcriptionNotice || state.fallbackNotice || state.fallbackText
      // Its tag is still to come, or `showDelivered` finds that it has none.
      || state.fallbackResult?.delivery === 'delivered') return;
    const { isBusy, hasVisibleError, recoveryNotice } = overlayPresentation(state);
    if (isBusy || hasVisibleError || recoveryNotice) return;
    correction.shown = true;
    showResult(correction.text);
  }
  function endCorrection() {
    const ended = correction;
    correction = undefined;
    if (ended?.shown && state.transcriptionNotice === ended.text) hideNotice();
  }
  function endsCorrection(event: EchoRuntimeEvent) {
    switch (event.type) {
      case 'error': return true;
      case 'state_changed': return event.snapshot.state === 'recording' || event.snapshot.state === 'requesting_microphone';
      case 'correction_ended': return (correction?.activation ?? Infinity) <= event.activation;
      case 'transcript_completed': return event.dictationId === state.captureIntentId && event.transcript.id !== correction?.transcriptId;
      case 'result_named': return Boolean(event.result) && event.result?.id !== correction?.transcriptId;
      case 'partial_transcript_changed': {
        const { dictationId, phase, ordinal } = event.projection;
        return dictationId === state.captureIntentId ? phase === 'cleared' : phase === 'active' && ordinal === -1;
      }
      default: return false;
    }
  }
  // The state native last reported. The overlay leaves a finished state earlier than native does.
  let nativeState: EchoSnapshot['state'] = state.snapshot.state;
  // The finished state of this result can be up already, when a History clear overtook the snapshot that names it. A name
  // can also come ahead of its state. Then the snapshot here still belongs to an earlier result, and a fallback stays hidden.
  function nameResult(newest?: NamedResult, owner?: NamedResult) {
    // A name that only tells the owner leaves the newest result, and so the delivery of its fallback, as it is.
    if (state.fallbackResult?.id !== newest?.id) state.fallbackResult = newest?.fallback ? { id: newest.id, delivery: 'open' } : undefined;
    const hidden = state.fallbackResult || owner?.fallback;
    if (hidden && state.snapshot.state === 'done') {
      state.snapshot = { ...state.snapshot, state: 'idle' };
      state.doneHidden = true;
    } else if (!hidden && state.doneHidden) {
      state.snapshot = { ...state.snapshot, state: 'done' };
      state.doneHidden = false;
    }
  }
  function endFallback() {
    state.fallbackNotice = '';
    state.fallbackText = '';
    if (!state.fallbackResult) return;
    state.fallbackResult.delivery = 'over';
    if (state.snapshot.state === 'done') state.snapshot = { ...state.snapshot, state: 'idle' };
  }
  // A delivered fallback waits here while an older job still holds the native state.
  function showDelivered() {
    const { fallbackResult: result, snapshot: { lastTranscript } } = state;
    if (result?.delivery !== 'delivered' || isRuntimeBusyState(nativeState)) return;
    endFallback();
    if (nativeState !== 'done' || lastTranscript?.id !== result.id || overlayPresentation(state).hasVisibleError) return;
    result.delivery = 'shown';
    state.snapshot = { ...state.snapshot, state: 'done' };
    state.actionError = null;
    state.fallbackText = lastTranscript.text;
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
    showCorrection();
  }
  let previewTimer: ReturnType<typeof setTimeout> | undefined;
  function covered() {
    return effects.previewSuppressed?.() || Boolean(state.copyNotice ||
      state.transcriptionNotice || overlayPresentation(state).recoveryNotice);
  }
  const suppressed = () => reducedMotion() || covered();
  // Whatever tells the user more than the finished text does keeps the pill.
  const finalCovered = () => covered() || Boolean(state.fallbackText) || overlayPresentation(state).hasVisibleError;

  let paint: { generation: number; end(): void } | undefined;
  // The finished text on screen. Another listener can still hold its delivery back, also after a frame has shown it.
  let display: { generation: number; abandon(): void } | undefined;
  function awaitPaint(hostedFinal: HostedFinalDisplay) {
    const { generation } = state.preview;
    const abandon = hostedFinal.awaitPaint(new Promise<void>(resolve => {
      paint = { generation, end() {
        paint = undefined;
        state.awaitingPaint = undefined;
        resolve();
      } };
    }), () => {
      if (paint?.generation === generation) updatePreview({ type: 'final_withdrawn' });
    });
    state.awaitingPaint = generation;
    return abandon;
  }
  /** Nobody needs to wait for a text that is gone. */
  function endDisplay() {
    const ended = display;
    display = undefined;
    paint?.end();
    ended?.abandon();
  }

  type Completed = Extract<EchoRuntimeEvent, { type: 'transcript_completed' }>;
  /** Without a place for the finished text the overlay takes the completion as one of plain speech. */
  function takeFinal(event: Completed): Completed {
    if (!event.hostedFinal) return event;
    const isOwn = event.dictationId === state.captureIntentId && event.hostedFinal.activation > endedActivation;
    // Nothing is left of the pieces that a gap or a retry was about.
    if (isOwn && notice) hideNotice();
    if (isOwn && !finalCovered()) return event;
    event.hostedFinal.awaitPaint()();
    return { ...event, corrections: undefined, hostedFinal: undefined };
  }
  function showFinal({ hostedFinal }: Completed) {
    const { final, generation, words } = state.preview;
    if (!hostedFinal) return;
    if (final !== 'held') return hostedFinal.awaitPaint()();
    const isPainted = effects.isPainted?.(words);
    display = { generation, abandon: isPainted ? hostedFinal.awaitPaint() : awaitPaint(hostedFinal) };
    // Words that were there before ask for no window, although an earlier failure can have taken it from them.
    if (!isPainted) effects.refreshPreviewWindow();
    void hostedFinal.settled.then(() => {
      if (disposed || state.preview.generation !== generation) return;
      updatePreview({ type: 'final_settled' });
      showCorrection();
    });
  }
  /** Takes the finished text away once something covers it. */
  function checkFinal() {
    if (state.preview.final && finalCovered()) updatePreview({ type: 'final_withdrawn' });
  }

  function updatePreview(event: Parameters<typeof reduceOverlayPreview>[1]) {
    if (disposed) return;
    const now = performance.now();
    const prior = state.preview;
    let next = reduceOverlayPreview(prior, event, now, visible);
    if (suppressed()) {
      visible?.clear();
      next = reduceOverlayPreview(next, { type: 'preview_suppressed', shown: !covered() }, now);
    }
    if (next === prior) return;
    if (next.dictationId !== prior.dictationId || next.phase === 'hidden') visible?.clear();
    state.preview = next;
    if (display && (next.final !== 'held' || next.generation !== display.generation)) endDisplay();
    const generation = ++timerGeneration;
    clearTimeout(previewTimer);
    const deadline = nextPreviewDeadline(next);
    if (Number.isFinite(deadline)) {
      const wake = () => {
        if (disposed || generation !== timerGeneration) return;
        const remaining = deadline - performance.now();
        if (remaining > 0) previewTimer = setTimeout(wake, Math.ceil(remaining));
        else {
          updatePreview({ type: 'preview_tick' });
          showCorrection();
        }
      };
      previewTimer = setTimeout(wake, Math.ceil(Math.max(0, deadline - now)));
    }
    if (prior.phase !== next.phase || prior.text !== next.text) effects.refreshPreviewWindow();
  }

  /** Whether no text can follow any more that a slow company held up, or that text has taken its place on screen. */
  function endsSlowText(event: EchoRuntimeEvent) {
    switch (event.type) {
      case 'transcript_completed': return event.dictationId === state.captureIntentId;
      case 'partial_transcript_changed': {
        const { dictationId, phase, ordinal, eligible, fallback } = event.projection;
        // An empty text that is not eligible yet starts another capture.
        return dictationId === state.captureIntentId
          && (phase === 'cleared' || (phase === 'active' && ordinal === -1 && !eligible && !fallback));
      }
      default: return false;
    }
  }

  function handleRuntimeEvent(event: EchoRuntimeEvent) {
    if (disposed) return;
    if (event.type === 'recording_level') return handleLevel(event);
    if (event.type === 'hosted_wait_changed') {
      state.slowCompany = event.company;
      if (event.company) state.awaitsSlowText = true;
      return effects.refreshPreviewWindow();
    }
    if (correction && endsCorrection(event)) endCorrection();
    if (event.type === 'transcript_completed') event = takeFinal(event);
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
        endFallback();
      }
      if (projection.dictationId === state.captureIntentId) {
        if (projection.fallback) {
          state.fallbackNotice = LOCAL_FALLBACK_NOTICE;
          state.fallbackSwitched = true;
          // The local model hears every piece again, so a gap or a retry no longer applies.
          if (notice) hideNotice();
        } else if (projection.phase === 'cleared') endFallback();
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
      nativeState = event.snapshot.state;
      if (nativeState !== 'done') state.fallbackText = '';
      if (event.snapshot.state !== 'stopping' && event.snapshot.state !== 'transcribing') state.fallbackSwitched = false;
      if (event.snapshot.state === 'idle' || event.snapshot.state === 'error') state.fallbackNotice = '';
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
    if (event.type === 'transcript_completed') showFinal(event);
    if (event.type === 'state_changed') {
      const { fallbackResult: result } = state;
      // A fallback that waits for its delivery, or is over, is no finished result, whatever native settles on. One that owns
      // the snapshot without a record is over, because a newer result was named ahead of its own state. A `shown` one always
      // owns the snapshot: it was shown from its own state, and it is still the newest result.
      const fallback = result || event.owner?.fallback;
      const hidden = fallback && event.snapshot.state === 'done' && !(result?.delivery === 'shown' && state.snapshot.state === 'done');
      state.snapshot = hidden ? { ...event.snapshot, state: 'idle' } : event.snapshot;
      state.doneHidden = Boolean(hidden);
      if (isRuntimeBusyState(event.snapshot.state)) {
        state.actionError = null;
        state.copyStatus = null;
        state.terminalStateVisible = false;
        effects.clearTerminalStateTimer();
      }
      showDelivered();
    }
    if (event.type === 'result_named') nameResult(event.result, event.owner);
    if (event.type === 'fallback_delivered' && event.dictationId === state.captureIntentId) {
      const { fallbackResult: result } = state;
      if (result?.id === event.transcript.id && result.delivery === 'open') {
        result.delivery = 'delivered';
        showDelivered();
      }
    }

    if (event.type === 'correction_ended') endedActivation = Math.max(endedActivation, event.activation);
    if (event.type === 'correction_notice' && event.dictationId === state.captureIntentId && event.transcriptId === completedId
      && (event.activation ?? Infinity) > endedActivation) {
      correction = { transcriptId: event.transcriptId, activation: event.activation, text: correctionNotices[event.notice], shown: false };
    }

    if (event.type === 'transcript_completed') {
      if (event.dictationId === state.captureIntentId) completedId = event.transcript.id;
      state.copyStatus = null;
      // A fallback result keeps its notice until it is delivered. A recovered one never is.
      const awaitsDelivery = Boolean(event.transcript.fallbackFrom) && !event.recovered;
      if (!awaitsDelivery && event.dictationId === state.captureIntentId) state.fallbackNotice = '';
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
    if (state.awaitsSlowText && endsSlowText(event)) {
      state.awaitsSlowText = false;
      effects.refreshPreviewWindow();
    }
    const after = overlayPresentation(state);
    if (Boolean(before.warningText) !== Boolean(after.warningText)
      || Boolean(before.recoveryNotice) !== Boolean(after.recoveryNotice)
      || hadFallback !== Boolean(state.fallbackNotice || state.fallbackText)) effects.refreshPreviewWindow();
    checkFinal();
    showCorrection();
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
      showCorrection();
    },
    /** The finished or failed state has left the screen. */
    terminalStateEnded: showCorrection,
    syncLevelVisibility,
    /** The overlay shows an error of its own, such as a failed manual Copy. It replaces these notices, as a runtime error does. */
    yieldToError() {
      endCorrection();
      hideCopyNotice();
    },
    /** The native window failed to take its place, and the overlay shows that error. */
    placementFailed: checkFinal,
    previewMeasured(ids: string[]) {
      if (disposed || !visible) return;
      visible.clear();
      for (const id of ids) visible.add(id);
      updatePreview({ type: 'preview_measured' });
      showCorrection();
    },
    motionChanged() {
      if (disposed || !suppressed()) return;
      updatePreview({ type: 'preview_suppressed', shown: !covered() });
      showCorrection();
    },
    /** A frame has shown the whole visible part of this generation of the preview. */
    finalPainted(generation: number) {
      if (paint?.generation === generation) paint.end();
    },
    dispose() {
      disposed = true;
      endDisplay();
      correction = undefined;
      clearLevel();
      visible?.clear();
      clearTimeout(previewTimer); clearTimeout(noticeTimer); clearTimeout(copyNoticeTimer);
    }
  };
}
