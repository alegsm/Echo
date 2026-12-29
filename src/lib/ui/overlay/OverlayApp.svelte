<script lang="ts">
  import { onMount, tick } from 'svelte';
  import './overlay-shell.css';
  import './overlay-details.css';
  import OverlaySurface from './OverlaySurface.svelte';
  import { TONE_SPEED, TONE_COLOR, resolveTonePose } from './state-tone';
  import { createOverlayWindowController } from './overlay-window.svelte';
  import { reduceShell, retainsPreviewWindow } from './overlay-shell-phase';
  import { createOverlayController, initialOverlayState, overlayAtRest, overlayPresentation, errorLabels, fallbackStatus } from './overlay-controller';
  import { cancelStyleCacheFlush, flushStyleCache } from './style-cache-flush';
  import { chooseModel, liveModel, localLabel, selectedProvider } from '#lib/core/settings.ts';
  import { createEchoRuntime } from '#lib/runtime/runtime.ts';
  import type { CarriedState, EchoRuntime } from '#lib/core/types.ts';

  let { createRuntime = createEchoRuntime }: { createRuntime?: typeof createEchoRuntime } = $props();

  let reducedMotion = $state(false);
  let documentVisible = $state(true);
  const motion = { speed: 1, colors: Array<string>(6).fill('#f7f4ef') };
  const colorFrom = new Float64Array(3);
  const colorTarget = new Float64Array(3);
  function readColor(hex: string, out: Float64Array) {
    const value = parseInt(hex.slice(1), 16);
    out[0] = (value >> 16) & 255; out[1] = (value >> 8) & 255; out[2] = value & 255;
  }
  function colorSample(t: number) {
    let color = '#';
    for (let i = 0; i < 3; i++) color += Math.round(colorFrom[i] + (colorTarget[i] - colorFrom[i]) * t).toString(16).padStart(2, '0');
    for (let i = 0; i < 6; i++) motion.colors[i] = color;
  }

  const TERMINAL_STATE_MS = 4000;
  const STYLE_CACHE_FLUSH_DELAY_MS = 500;

  let runtime: EchoRuntime | undefined = $state();
  const viewState = $state(initialOverlayState());
  let terminalGeneration = 0;
  let terminalStateTimer: ReturnType<typeof setTimeout> | undefined;
  const overlayWindow = createOverlayWindowController({
    onError: (message) => {
      viewState.actionError = message;
      showTerminalStateTemporarily();
      controller.placementFailed();
    }
  });
  const expanded = $derived(overlayWindow.expanded);

  const presentation = $derived(overlayPresentation(viewState));
  const retainedPreview = $derived(Boolean(presentation.recoveryNotice) || Boolean(presentation.warningText || viewState.slowCompany || viewState.awaitsSlowText) || Boolean(viewState.transcriptionNotice) || Boolean(viewState.copyNotice) || Boolean(viewState.fallbackNotice || viewState.fallbackText) || retainsPreviewWindow(viewState.shell, Boolean(viewState.preview.text)));
  const isBusy = $derived(presentation.isBusy);
  const isLoading = $derived(presentation.isLoading);
  const hasVisibleError = $derived(presentation.hasVisibleError);
  const hasVisibleSuccess = $derived(presentation.hasVisibleSuccess);
  const statusTone = $derived(presentation.statusTone);
  const activeProvider = $derived((viewState.snapshot.live && liveModel(viewState.snapshot.activeProviderId))
    || selectedProvider({ providerId: viewState.snapshot.activeProviderId }));
  const currentModelText = $derived(
    viewState.snapshot.transcriptionSource === 'local' ? localLabel(viewState.snapshot.localModel, viewState.snapshot.appleSpeechLocale) :
    activeProvider ? `${activeProvider.label} / ${activeProvider.model}` : chooseModel
  );
  const activityText = $derived(presentation.activityText);
  const windowRadius = $derived(expanded ? '28px' : retainedPreview ? '0px' : '999px');
  const orbMotionSpeed = $derived(TONE_SPEED[statusTone]);
  const orbRingColor = $derived(TONE_COLOR[statusTone]);
  const orbRingColors = $derived(Array<string>(6).fill(orbRingColor));

  const haloProps = $derived(resolveTonePose(statusTone));

  const ariaStatusText = $derived.by(() => {
    const fallback = fallbackStatus(viewState);
    if (fallback !== undefined) return fallback;
    if (viewState.actions.recovery?.interrupted && !isBusy) return '';
    if (viewState.snapshot.state === 'recording') return 'Recording';
    if (viewState.snapshot.state === 'transcribing') return 'Transcribing';
    if (viewState.snapshot.state === 'done' && viewState.terminalStateVisible) return 'Transcript ready';
    return '';
  });
  const ariaAlertText = $derived(hasVisibleError ? (viewState.actionError ?? '') : '');

  let motionFrame: number | undefined;
  let motionGeneration = 0;
  let mounted = false;
  let flushAfterDictation = false;
  let unsubscribeRuntime: (() => void) | undefined;
  const styleCacheAtRest = $derived(overlayAtRest(viewState) && !expanded);

  let navigating = $state(false);
  let surface = $state<ReturnType<typeof OverlaySurface>>();
  // The live preview and its morphs keep the voice pulse; notices, warnings and errors do not.
  const levelVisible = $derived(documentVisible && !navigating && !expanded
    && viewState.snapshot.state === 'recording' && !hasVisibleError && !presentation.recoveryNotice
    && !presentation.warningText && !viewState.transcriptionNotice && !viewState.copyNotice
    && !viewState.actionError && !viewState.snapshot.lastError);

  const controller = createOverlayController(viewState, {
    levelVisible: () => levelVisible,
    previewSuppressed: () => expanded || !documentVisible || navigating,
    isPainted: (words) => surface?.isPainted(words) ?? false,
    reducedMotion: () => reducedMotion, refreshPreviewWindow, clearTerminalStateTimer, showTerminalStateTemporarily
  });
  const { handleRuntimeEvent } = controller;

  // Own the expiry timer only while this document can display the voice pulse.
  $effect.pre(() => controller.syncLevelVisibility());

  async function recycleOverlay(carried?: CarriedState) {
    if (!mounted || !overlayAtRest(viewState) || !overlayWindow.atRest) return;
    unsubscribeRuntime?.();
    unsubscribeRuntime = undefined;
    flushAfterDictation = false;
    if (typeof document !== 'undefined') cancelStyleCacheFlush(document);
    overlayWindow.markResumed(carried);
    clearTerminalStateTimer();
    controller.dispose();
    const currentRuntime = runtime;
    runtime = undefined;
    try {
      await currentRuntime?.dispose();
    } catch {
      // Reload even if teardown rejects so the overlay does not stay detached from its runtime.
    }
    if (!mounted) return;
    window.location.reload();
  }

  onMount(() => {
    mounted = true;
    const preference = window.matchMedia('(prefers-reduced-motion: reduce)');
    const syncMotion = () => { reducedMotion = preference.matches; controller.motionChanged(); syncShell(); };
    const syncVisibility = () => {
      documentVisible = !document.hidden;
      controller.syncLevelVisibility();
      controller.motionChanged();
    };
    const hidePage = () => { navigating = true; controller.syncLevelVisibility(); controller.motionChanged(); };
    const showPage = () => { navigating = false; syncVisibility(); };
    window.addEventListener('pagehide', hidePage);
    window.addEventListener('pageshow', showPage);
    syncMotion(); syncVisibility();
    preference.addEventListener('change', syncMotion);
    document.addEventListener('visibilitychange', syncVisibility);
    runtime = createRuntime({ hotkeyOwner: true, carried: overlayWindow.takeCarried() });
    let receivedState = false;
    unsubscribeRuntime = runtime.subscribe((event) => {
      if (event.type === 'state_changed') receivedState = true;
      if (event.type === 'recycle_requested') {
        void recycleOverlay(event.carried);
        return;
      }
      const focused = event.type === 'dictation_actions_changed' && expanded ? document.activeElement : null;
      handleRuntimeEvent(event);
      if (focused?.matches('.detail-actions button')) void restoreActionFocus(focused);
    });

    void overlayWindow.initialize().then(placementFinished);

    runtime
      .getSnapshot()
      .then((nextSnapshot) => {
        if (mounted && !receivedState) viewState.snapshot = nextSnapshot;
      })
      .catch((error: unknown) => {
        if (mounted) viewState.actionError = error instanceof Error ? error.message : 'Runtime failed';
      });

    return () => {
      mounted = false;
      preference.removeEventListener('change', syncMotion);
      document.removeEventListener('visibilitychange', syncVisibility);
      window.removeEventListener('pagehide', hidePage);
      window.removeEventListener('pageshow', showPage);
      motionGeneration++;
      if (motionFrame !== undefined) cancelAnimationFrame(motionFrame);
      unsubscribeRuntime?.();
      unsubscribeRuntime = undefined;
      void runtime?.dispose();
      runtime = undefined;
      clearTerminalStateTimer();
      controller.dispose();
      cancelStyleCacheFlush(document);
    };
  });

  $effect(() => {
    const dictationActive = isBusy || isLoading || viewState.preview.phase !== 'hidden';
    if (dictationActive) flushAfterDictation = true;
    if (!styleCacheAtRest || !flushAfterDictation) return;
    const timer = setTimeout(() => {
      if (!mounted || !flushAfterDictation || !styleCacheAtRest) return;
      flushAfterDictation = false;
      // After a dictation, WebKit keeps computed-style copies for the removed preview words in its
      // matched-declarations cache, and changing the document's font set makes WebKit drop that
      // cache; measured on macOS 27 (WKWebView) in one process, the cache went from 13,070 entries
      // to 51. This is observed behaviour, not a documented contract, so if WebKit changes it the
      // call simply stops freeing memory; it is untested on WebView2 and WebKitGTK, where it is an
      // ordinary font-set change.
      if (typeof document !== 'undefined') flushStyleCache(document);
    }, STYLE_CACHE_FLUSH_DELAY_MS);
    return () => clearTimeout(timer);
  });

  $effect(() => {
    if (typeof document === 'undefined') return;
    document.documentElement.style.setProperty('--echo-window-radius', windowRadius);
  });

  $effect(() => {
    const speed = orbMotionSpeed;
    const color = orbRingColor;
    const suppressed = reducedMotion || !documentVisible || expanded;
    const generation = ++motionGeneration;
    if (motionFrame !== undefined) cancelAnimationFrame(motionFrame);
    motionFrame = undefined;
    if (suppressed) {
      motion.speed = speed;
      motion.colors.fill(color);
      return;
    }
    if (motion.speed === speed && motion.colors[0] === color) return;
    const fromSpeed = motion.speed;
    readColor(motion.colors[0], colorFrom);
    readColor(color, colorTarget);
    const start = performance.now();
    const tick = (now: number) => {
      if (!mounted || generation !== motionGeneration) return;
      const t = Math.min((now - start) / 160, 1);
      motion.speed = fromSpeed + (speed - fromSpeed) * (1 - Math.pow(1 - t, 3));
      colorSample(t);
      motionFrame = t < 1 ? requestAnimationFrame(tick) : undefined;
    };
    motionFrame = requestAnimationFrame(tick);
    return () => {
      motionGeneration++;
      if (motionFrame !== undefined) cancelAnimationFrame(motionFrame);
      motionFrame = undefined;
    };
  });

  function syncShell() {
    viewState.shell = reduceShell(viewState.shell, {
      type: 'sync', hasText: Boolean(presentation.recoveryNotice || viewState.preview.text || viewState.transcriptionNotice || viewState.copyNotice
        || viewState.fallbackNotice || viewState.fallbackText), ready: overlayWindow.previewReady, reducedMotion
    });
  }

  function placementFinished() {
    if (mounted) syncShell();
  }

  // The answer that ends a wait often brings the finished text. The window keeps its size until that text or the end of the
  // dictation, and under a preview, because a resize would hold up the frame that has to show the text before its delivery.
  let keepsRoom = false;
  function refreshPreviewWindow() {
    syncShell();
    keepsRoom = Boolean(viewState.slowCompany) || (keepsRoom && retainedPreview);
    void Promise.all([
      overlayWindow.setPreview(retainedPreview),
      overlayWindow.setWarning(Boolean(presentation.warningText) || keepsRoom)
    ]).then(placementFinished);
  }

  function finishShell(generation: number) {
    const next = reduceShell(viewState.shell, { type: 'finished', generation });
    if (next === viewState.shell) return;
    viewState.shell = next;
    refreshPreviewWindow();
  }

  function showTerminalStateTemporarily() {
    clearTerminalStateTimer();
    const generation = terminalGeneration;
    viewState.terminalStateVisible = true;
    terminalStateTimer = setTimeout(() => {
      if (!mounted || generation !== terminalGeneration) return;
      terminalStateTimer = undefined;
      viewState.terminalStateVisible = false;
      viewState.doneHidden = false;
      if (viewState.compactError || viewState.fallbackText) {
        viewState.compactError = false;
        viewState.fallbackText = '';
        refreshPreviewWindow();
      }
      viewState.copyStatus = null;
      viewState.actionError = null;
      if (viewState.snapshot.state === 'done' || viewState.snapshot.state === 'error') {
        viewState.snapshot = { ...viewState.snapshot, state: 'idle', lastError: undefined };
      }
      controller.terminalStateEnded();
    }, TERMINAL_STATE_MS);
  }

  function clearTerminalStateTimer() {
    terminalGeneration++;
    clearTimeout(terminalStateTimer);
    terminalStateTimer = undefined;
  }

  async function copyLastTranscript(event?: MouseEvent) {
    event?.stopPropagation();
    const transcript = viewState.snapshot.lastTranscript;
    if (!runtime || !transcript?.id) return;

    try {
      await runtime.copyTranscript(transcript.id);
      viewState.copyStatus = 'Copied';
    } catch (error: unknown) {
      controller.yieldToError();
      viewState.actionError = error instanceof Error ? error.message : errorLabels.clipboard_failed;
      viewState.terminalStateVisible = true;
      viewState.copyStatus = null;
    }
  }

  async function stop() {
    if (!runtime) return;
    viewState.actionError = null;
    await runtime.stopRecording();
  }

  const detailFocusTarget = '.detail-actions button:not(:disabled), .collapse-button';

  async function restoreActionFocus(previous: Element) {
    await tick();
    if (!mounted || !expanded || previous.isConnected || document.activeElement !== document.body) return;
    document.querySelector<HTMLButtonElement>(detailFocusTarget)?.focus({ preventScroll: true });
  }

  async function toggleDetails(event: MouseEvent, collapse = false) {
    const keyboard = event.detail === 0;
    const resize = collapse ? overlayWindow.collapseFrom(event) : overlayWindow.toggle(event);
    controller.motionChanged();
    await resize;
    placementFinished();
    if (!keyboard || !mounted) return;
    await tick();
    if (!mounted) return;
    const selector = expanded ? detailFocusTarget : '.matrix-shell';
    document.querySelector<HTMLButtonElement>(selector)?.focus({ preventScroll: true });
  }

</script>

<svelte:head>
  <title>Echo Overlay</title>
</svelte:head>

<OverlaySurface
  bind:this={surface}
  light={levelVisible ? viewState.light : undefined}
  model={{
    actions: viewState.actions,
    unsaved: viewState.unsaved,
    recoveryNotice: overlayWindow.previewReady ? presentation.recoveryNotice : '',
    actionError: viewState.actionError,
    activityText,
    animationSpeed: orbMotionSpeed,
    motion,
    documentVisible,
    ariaAlertText,
    ariaStatusText,
    copyStatus: viewState.copyStatus,
    currentModelText,
    errorLabel: viewState.snapshot.lastError ? errorLabels[viewState.snapshot.lastError] : 'Something went wrong',
    expanded,
    haloPose: haloProps.pose,
    hasVisibleError,
    hasVisibleSuccess,
    isBusy,
    isLoading,
    previewText: overlayWindow.previewReady ? viewState.preview.text : '',
    previewWords: viewState.preview.words,
    previewFrozen: viewState.preview.releaseUntil !== undefined || Boolean(viewState.preview.final),
    awaitingPaint: viewState.awaitingPaint,
    placement: overlayWindow.placement,
    shell: viewState.shell,
    previewFading: viewState.preview.phase === 'fading',
    reducedMotion,
    ringColors: orbRingColors,
    snapshot: viewState.snapshot,
    statusTone,
    warningText: expanded || overlayWindow.warningReady ? presentation.warningText : '',
    waitText: expanded || overlayWindow.warningReady ? presentation.waitText : '',
    transcriptionNotice: expanded || overlayWindow.previewReady ? viewState.transcriptionNotice : '',
    // The finished text takes the place of the progress, whose tone and status stay until the delivery.
    fallbackNotice: expanded || (overlayWindow.previewReady && !viewState.preview.final) ? viewState.fallbackNotice : '',
    fallbackText: expanded || overlayWindow.previewReady ? viewState.fallbackText : '',
    copyNotice: expanded || overlayWindow.previewReady ? viewState.copyNotice : '',
    copyAnnouncement: expanded || overlayWindow.previewReady ? viewState.copyAnnouncement : '',
    warningAnnouncement: viewState.warningAnnouncement || presentation.waitText
  }}
  onCollapse={(event) => void toggleDetails(event, true)}
  onInterruption={(id, action) => void runtime?.resolveInterruption(id, action)}
  onCloseUnsaved={(id) => {
    const focused = document.activeElement;
    controller.dismissUnsaved(id);
    if (focused) void restoreActionFocus(focused);
  }}
  onRetry={(id) => void runtime?.retryLocal(id)}
  onDismiss={(id) => void runtime?.dismissLocal(id)}
  onCancel={(id) => void runtime?.cancelRecording(id)}
  onCopy={copyLastTranscript}
  onPreviewMeasured={controller.previewMeasured}
  onFinalPainted={controller.finalPainted}
  onMorphFinished={finishShell}
  onDragEnd={() => overlayWindow.handleDragEnd()}
  onDragMove={(event) => void overlayWindow.handleDragMove(event)}
  onDragStart={(event) => overlayWindow.handleDragStart(event)}
  onStop={stop}
  onToggle={(event) => void toggleDetails(event)}
/>
