<script lang="ts">
  import { untrack } from 'svelte';
  import OutlineParticles from './OutlineParticles.svelte';
  import { MORPH_OUTWARD_MS, MORPH_RETURN_MS, type ShellPhase } from './overlay-shell-phase';
  import OrbLight from './OrbLight.svelte';
  import type { DictationActions, EchoSnapshot } from '#lib/core/types.ts';
  import type { OverlayState } from './overlay-controller';
  import type { StatusTone, TonePose } from './state-tone';
  import { EMPHASIS_MS, isShownAtOnce, PREVIEW_CARET_FADE_MS, previewCaretState, previewContentOffset, previewWordAnimation, revealEnd, revealStart, type PreviewWord } from './overlay-preview';

  type SurfaceModel = {
    actions?: DictationActions;
    recoveryNotice?: string;
    unsaved?: OverlayState['unsaved'];
    actionError: string | null;
    activityText: string;
    animationSpeed: number;
    documentVisible?: boolean;
    motion?: { colors: string[]; speed: number };
    ariaAlertText: string;
    ariaStatusText: string;
    copyStatus: string | null;
    currentModelText: string;
    errorLabel: string;
    expanded: boolean;
    haloPose: TonePose;
    hasVisibleError: boolean;
    hasVisibleSuccess: boolean;
    isBusy: boolean;
    isLoading: boolean;
    shell: ShellPhase;
    previewText?: string;
    previewWords: PreviewWord[];
    previewFading?: boolean;
    previewFrozen?: boolean;
    awaitingPaint?: number;
    placement?: number;
    reducedMotion?: boolean;
    ringColors: string[];
    snapshot: EchoSnapshot;
    statusTone: StatusTone;
    warningText?: string;
    waitText?: string;
    transcriptionNotice?: string;
    fallbackNotice?: string;
    fallbackText?: string;
    copyNotice?: string;
    copyAnnouncement?: string;
    warningAnnouncement?: string;
  };

  type Props = {
    model: SurfaceModel;
    light?: { level: number | null };
    onCollapse(event: MouseEvent): void;
    onCopy(event?: MouseEvent): void;
    onDragEnd(): void;
    onDragMove(event: PointerEvent): void;
    onDragStart(event: PointerEvent): void;
    onMorphFinished(generation: number): void;
    onPreviewMeasured?(ids: string[]): void;
    onFinalPainted?(generation: number): void;
    onInterruption?(id: number, action: 'recover' | 'discard'): void;
    onCloseUnsaved?(id: string): void;
    onRetry?(id: number): void;
    onDismiss?(id: number): void;
    onCancel?(id: number): void;
    onStop(): void;
    onToggle(event: MouseEvent): void;
  };

  let { model, light, onPreviewMeasured, onFinalPainted, onCollapse, onCopy, onDragEnd, onDragMove, onDragStart, onMorphFinished, onStop, onToggle, onRetry, onDismiss, onCancel, onInterruption, onCloseUnsaved }: Props = $props();

  let glowCanvas = $state<HTMLCanvasElement>();
  const shell = $derived(model.shell);
  const expanded = $derived(model.expanded);
  const documentVisible = $derived(model.documentVisible !== false);
  const reducedMotion = $derived(Boolean(model.reducedMotion));
  // A repeat notice is newer than any transcription notice of the cancelled first tap.
  const recovery = $derived(model.actions?.recovery);
  const retryMessage = 'Local transcription failed. Expand Echo to retry locally or dismiss.';
  const pendingJob = $derived(model.actions?.pendingJob);
  const unsaved = $derived(model.unsaved?.[0]);
  const unsavedCount = $derived(model.unsaved?.length ?? 0);
  const notice = $derived(model.copyNotice || model.recoveryNotice || model.transcriptionNotice || model.fallbackNotice);
  const compactText = $derived(notice || model.fallbackText || model.previewText);
  const lightEligible = $derived(!expanded && documentVisible && !reducedMotion);

  function trackShell(node: HTMLElement) {
    const { phase, generation } = shell;
    const hidden = expanded || !documentVisible || reducedMotion;
    if (phase !== 'outward' && phase !== 'returning') return;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let finished = false;
    const finish = () => {
      if (finished || model.shell.generation !== generation) return;
      finished = true;
      onMorphFinished(generation);
    };
    const landed = (event: TransitionEvent) => {
      if (event.target === node && event.propertyName === 'top') finish();
    };
    node.addEventListener('transitionend', landed);
    const duration = phase === 'outward' ? MORPH_OUTWARD_MS : MORPH_RETURN_MS;
    // Hidden details have no CSS transition. Also cover a reversal before its first paint.
    if (hidden) queueMicrotask(finish);
    else timer = setTimeout(finish, duration + 32);
    return () => {
      finished = true;
      node.removeEventListener('transitionend', landed);
      clearTimeout(timer);
    };
  }

  const wordAnimations = new WeakMap<HTMLElement, ReturnType<typeof previewWordAnimation>>();

  const emphasized = new Set<string>();
  const settled = new Set<string>();

  // The preview can be unmounted while the overlay is expanded.
  function suppressMotion() {
    const current = new Set(model.previewWords.map(word => word.id));
    for (const id of emphasized) if (!current.has(id)) emphasized.delete(id);
    for (const id of settled) if (!current.has(id)) settled.delete(id);
    if (expanded || !documentVisible || reducedMotion || notice) {
      for (const word of model.previewWords) {
        emphasized.add(word.id);
        if (reducedMotion) settled.add(word.id);
      }
    }
  }

  function revealWord(node: HTMLElement, word: PreviewWord) {
    const now = performance.now();
    if (!word.emphasisUntil) node.classList.remove('preview-replaced');
    if (!documentVisible || reducedMotion || notice) {
      node.classList.remove('preview-replaced');
      emphasized.add(word.id);
      if (reducedMotion) settled.add(word.id);
    } else if (word.emphasisUntil && !emphasized.has(word.id)) {
      emphasized.add(word.id);
      if (now < word.emphasisUntil) {
        node.style.setProperty('--emphasis-delay', `${word.emphasisUntil - EMPHASIS_MS - now}ms`);
        node.style.setProperty('--emphasis-duration', `${EMPHASIS_MS}ms`);
        node.classList.add('preview-replaced');
      }
    }
    if (!documentVisible) {
      wordAnimations.delete(node);
      node.classList.add('preview-word-suspended');
      return;
    }
    node.classList.remove('preview-word-suspended');
    const previous = wordAnimations.get(node);
    const animation = previewWordAnimation(word, now, reducedMotion || settled.has(word.id) || isShownAtOnce(word), previous);
    if (animation === previous) return;
    wordAnimations.set(node, animation);
    const delay = animation.delayMs;
    node.style.setProperty('--reveal-duration', `${word.revealDurationMs}ms`);
    node.style.setProperty('--reveal-delay', `${delay ?? 0}ms`);
    node.classList.toggle('preview-word-settled', delay === null);
  }

  const awaitingPaint = $derived(model.awaitingPaint);
  const placement = $derived(model.placement);

  const isIdentity = (transform: string) => transform === 'none' || transform === 'matrix(1, 0, 0, 1, 0, 0)';

  const placeOf = (box: DOMRect) => [box.left, box.top, box.width, box.height].map(size => Math.round(size * 2)).join();

  /** Where the clip and the words in it are, if all of them can be read right now and the last one to its end. Each word paints
   * its glyphs in `::after`, so those count and not the text of the node. */
  function legibleLayout(clip: HTMLElement): string | undefined {
    const words = model.previewWords;
    const content = clip.firstElementChild as HTMLElement;
    const nodes = clip.querySelectorAll<HTMLElement>('[data-preview-word]');
    if (!clip.isConnected || !words.length || nodes.length !== words.length) return;
    const bounds = { left: 0, top: 0, right: window.innerWidth, bottom: window.innerHeight };
    let opacity = 1;
    for (let node: HTMLElement | null = content; node; node = node.parentElement) {
      const style = getComputedStyle(node);
      opacity *= Number(style.opacity);
      if (style.display === 'none' || style.visibility !== 'visible') return;
      if (style.overflow !== 'hidden') continue;
      const box = node.getBoundingClientRect();
      bounds.left = Math.max(bounds.left, box.left);
      bounds.top = Math.max(bounds.top, box.top);
      bounds.right = Math.min(bounds.right, box.right);
      bounds.bottom = Math.min(bounds.bottom, box.bottom);
    }
    const area = clip.getBoundingClientRect();
    const contentTop = content.getBoundingClientRect().top;
    const rowHeight = parseFloat(getComputedStyle(clip).lineHeight);
    const boxes = [area];
    for (let i = nodes.length - 1; i >= 0; i--) {
      const box = nodes[i].getBoundingClientRect();
      const glyphs = nodes[i].querySelector<HTMLElement>('.preview-reveal');
      // A word without a box, or away from its own row, is missing from the text and has not scrolled out. `offsetTop` is that
      // row, rounded and without transforms.
      if (!box.width || !box.height || Math.abs(box.top - contentTop - nodes[i].offsetTop) > 1) return;
      // Everything before this word has scrolled out of the clip.
      if (i < nodes.length - 1 && box.bottom <= area.top + 1) break;
      if (nodes[i].dataset.wordId !== words[i].id || glyphs?.dataset.text !== words[i].text
        || nodes[i].matches('.preview-outgoing')) return;
      // The first rows of a long word can have scrolled out as well, but never its last one.
      if (box.left < bounds.left - 1 || box.right > bounds.right + 1 || box.bottom > bounds.bottom + 1
        || Math.max(box.top, area.top) < bounds.top - 1 || !(box.bottom - Math.min(box.height, rowHeight) >= area.top - 1)) return;
      const word = getComputedStyle(nodes[i]), reveal = getComputedStyle(glyphs), face = getComputedStyle(glyphs, '::after');
      for (const style of [reveal, face]) {
        if (style.display === 'none' || style.visibility !== 'visible' || !isIdentity(style.transform)) return;
      }
      // The word itself is hidden, but its opacity still counts for what it holds.
      if (opacity * Number(word.opacity) * Number(reveal.opacity) * Number(face.opacity) < 0.95) return;
      if (face.content !== JSON.stringify(words[i].text)) return;
      boxes.push(box);
    }
    return boxes.map(placeOf).join();
  }

  /** Reports the finished text once a frame has painted it. What one frame finds in place is on screen when the next one
   * starts, provided that it is still there. */
  function confirmPaint(clip: HTMLElement) {
    const generation = awaitingPaint, report = onFinalPainted;
    if (generation === undefined || placement === undefined) return;
    let last: string | undefined;
    let frame = requestAnimationFrame(function check() {
      const layout = legibleLayout(clip);
      if (layout && layout === last) return report?.(generation);
      last = layout;
      frame = requestAnimationFrame(check);
    });
    return () => cancelAnimationFrame(frame);
  }

  // What the last frame of a landed preview showed, once all of its words were there to read.
  let painted: { words: PreviewWord[]; placement: number; clip: HTMLElement; layout: string } | undefined;

  /** Whether an earlier frame has shown all of `words` where they are now. */
  export function isPainted(words: PreviewWord[]): boolean {
    if (!painted || painted.placement !== placement || painted.words.length !== words.length) return false;
    const { words: shown } = painted;
    return words.every((word, i) => word.id === shown[i].id && word.text === shown[i].text && word.separator === shown[i].separator
      && word.trailing === shown[i].trailing) && legibleLayout(painted.clip) === painted.layout;
  }

  function measurePreview(clip: HTMLElement) {
    const content = clip.firstElementChild as HTMLElement;
    const pill = clip.parentElement!;
    const frozen = model.previewFrozen;
    const report = onPreviewMeasured;
    const reduce = reducedMotion;
    const suppressed = expanded || !documentVisible || Boolean(notice);
    let frame: number | undefined;
    let active = true;
    let dirty = true;
    let fullMeasure = true;
    let clipHeight = 0;
    let clipWidth = 0;
    let lineHeight = 0;
    let words = untrack(() => model.previewWords);
    let caret: HTMLElement | null = null;
    let caretEnd = 0;
    let lastOffset = NaN;
    let nextReveal = 0;
    // Whether the words can stand elsewhere than in `painted`.
    let hasMoved = true;
    const caretOutput = { wordIndex: 0, progress: 0, opacity: 0 };
    if (suppressed) painted = undefined;
    const rows: { left: number; top: number; width: number; bottom: number; revealAt: number }[] = [];

    function measure() {
      const previous = words;
      words = untrack(() => model.previewWords);
      clipHeight = clip.clientHeight;
      clipWidth = clip.clientWidth;
      lineHeight = parseFloat(getComputedStyle(content).lineHeight);
      const contentRect = content.getBoundingClientRect();
      const nodes = content.querySelectorAll<HTMLElement>('[data-preview-word]');
      // An edit can pull a word back onto the preceding row, even at equal length.
      let first = 0;
      if (!fullMeasure && rows.length) {
        while (first < previous.length && previous[first].id === words[first]?.id &&
          previous[first].concealed === words[first].concealed &&
          previous[first].separator === words[first].separator && previous[first].trailing === words[first].trailing) first++;
        first = Math.max(0, first - 1);
        while (first > 0 && rows[first - 1].top === rows[first].top) first--;
      }
      rows.length = Math.min(rows.length, nodes.length);
      for (let i = first; i < nodes.length; i++) {
        const node = nodes[i];
        const rect = node.getBoundingClientRect();
        const row = rows[i] ?? (rows[i] = { left: 0, top: 0, width: 0, bottom: 0, revealAt: 0 });
        row.left = rect.left - contentRect.left;
        row.top = rect.top - contentRect.top;
        row.width = rect.width;
        row.bottom = node.offsetTop + node.offsetHeight;
        row.revealAt = !words[i].concealed && settled.has(words[i].id) ? 0 : Number(node.dataset.revealAtMs);
      }
      caret = content.querySelector<HTMLElement>('[data-preview-caret]');
      const last = words.at(-1);
      caretEnd = last && !settled.has(last.id) ? revealEnd(last) + PREVIEW_CARET_FADE_MS : 0;
      dirty = false;
      fullMeasure = false;
      hasMoved = true;
    }

    function advance(now: number) {
      frame = undefined;
      if (!active || suppressed) return;
      const measured = dirty;
      if (dirty) measure();
      const offset = previewContentOffset(rows, clipHeight, now, reduce);
      const entering = report && model.shell.phase === 'outward';
      // During entry the pill is initially transparent, then clipped by the
      // travelling shell. Once landed only cached word geometry is needed.
      if (report && !reduce && (measured || entering || now >= nextReveal || offset !== lastOffset) &&
          (!entering || Number(getComputedStyle(pill).opacity) > 0)) {
        nextReveal = Infinity;
        const width = entering ? Math.min(clipWidth, pill.parentElement!.clientWidth) : clipWidth;
        const left = (clipWidth - width) / 2;
        const visible: string[] = [];
        for (let i = 0; i < rows.length; i++) {
          const row = rows[i];
          if (row.revealAt > now) {
            nextReveal = Math.min(nextReveal, row.revealAt);
            continue;
          }
          if (!words[i].concealed && row.width > 0 && row.bottom + offset > 0 && row.top + offset < clipHeight &&
            row.left + row.width > left && row.left < left + width) visible.push(words[i].id);
        }
        report(visible);
      }
      // All layout reads above precede every DOM write in this pass.
      if (offset !== lastOffset) {
        lastOffset = offset;
        hasMoved = true;
        content.style.transform = `translateY(${offset}px)`;
      }
      clip.classList.toggle('overflowing', offset < -lineHeight / 2);
      if (caret) {
        const state = caretEnd ? previewCaretState(words, now, reduce, caretOutput) : null;
        caret.style.opacity = `${state?.opacity ?? 0}`;
        if (state) {
          const row = rows[state.wordIndex];
          caret.style.transform = `translate(${row.left + row.width * state.progress}px, ${row.top}px)`;
        }
      }
      if (!reduce && (entering || (!frozen && now < caretEnd))) frame = requestAnimationFrame(draw);
    }

    function draw(now: number) {
      if (!active) return;
      advance(now);
      if (placement === undefined || model.shell.phase !== 'landed' || (!reduce && now < caretEnd - PREVIEW_CARET_FADE_MS)) {
        painted = undefined;
      } else if (hasMoved || painted?.placement !== placement) {
        // Every word is due, so one look at them all holds until something moves.
        const layout = legibleLayout(clip);
        painted = layout ? { words, placement, clip, layout } : undefined;
        hasMoved = false;
      }
    }

    function invalidate(all = false) {
      if (!active || suppressed) return;
      dirty = true;
      fullMeasure ||= all;
      if (frame === undefined) frame = requestAnimationFrame(draw);
    }
    const observer = new ResizeObserver(() => {
      // This frame shows the new size without a `draw` of its own.
      if (painted && !painted.layout.startsWith(placeOf(clip.getBoundingClientRect()) + ',')) painted = undefined;
      invalidate(true);
    });
    observer.observe(clip);
    // Literal whitespace edits can update a text node without changing any keys.
    const wordsObserver = new MutationObserver(() => invalidate());
    wordsObserver.observe(content, { childList: true, subtree: true, characterData: true, attributeFilter: ['data-reveal-at-ms'] });
    const fonts = document.fonts;
    const fontChanged = () => { painted = undefined; invalidate(true); };
    fonts?.addEventListener('loadingdone', fontChanged);
    if (!suppressed) {
      if (reduce) advance(performance.now());
      else invalidate(true);
    }
    return () => {
      active = false;
      observer.disconnect();
      wordsObserver.disconnect();
      fonts?.removeEventListener('loadingdone', fontChanged);
      if (frame !== undefined) cancelAnimationFrame(frame);
    };
  }
</script>

{#snippet fallbackTag()}
  <span class="system-message">On this Mac</span>
{/snippet}

<main
  {@attach suppressMotion}
  data-state={model.snapshot.state}
  data-visual-paused={model.expanded || model.documentVisible === false}
  data-reduced-motion={Boolean(model.reducedMotion)}
  data-tone={model.statusTone}
  data-mode="orb"
  data-morph-phase={model.shell.phase}
  class:expanded={model.expanded}
  class:has-preview={(Boolean(model.warningText || model.waitText) || Boolean(compactText) || model.shell.phase !== 'resting') && !model.expanded}
>
  <h1 class="sr-only">Echo overlay</h1>
  <section class="overlay" aria-label="Echo overlay">
    <div role="status" aria-live="polite" aria-atomic="true" class="sr-only">{model.ariaStatusText}</div>
    <div role="alert" aria-live="assertive" aria-atomic="true" class="sr-only">{model.ariaAlertText}</div>
    <div data-warning-announcement role="status" aria-live="polite" aria-atomic="true" class="sr-only">{model.warningAnnouncement ?? ''}</div>
    {#if model.warningText}
      <p data-recording-limit class="recording-limit system-message">{model.warningText}</p>
    {:else if model.waitText}
      <p data-hosted-wait class="recording-limit hosted-wait system-message">{model.waitText}</p>
    {/if}
    <div role="status" aria-live="polite" aria-atomic="true" class="sr-only">{model.transcriptionNotice ?? ''}</div>
    <div class="sr-only" role="status">{recovery?.interrupted
      ? 'Recording interrupted. Expand Echo to recover to History or discard.'
      : recovery && !recovery.fallback ? retryMessage : ''}</div>
    <div class="sr-only" role="alert">{recovery?.fallback ? retryMessage : ''}</div>
    <div class="sr-only" role="status">{unsavedCount > 1
      ? `${unsavedCount} unsaved transcripts. Dismiss the current transcript to read the next.`
      : unsaved ? 'History could not be saved. Expand Echo to read the transcript.' : ''}</div>
    <div data-copy-announcement role="status" aria-live="polite" aria-atomic="true" class="sr-only">{model.copyAnnouncement ?? ''}</div>
    <div class="morph-anchor" aria-hidden="true">
      <div data-morph-shell data-morph-phase={model.shell.phase} class="orb-shell" aria-hidden="true" {@attach trackShell}>
        <canvas class="voice-glow" aria-hidden="true" bind:this={glowCanvas}></canvas>
        <div class="shell-clip">
          <OutlineParticles warning={model.statusTone === 'warning'} />
          {#if compactText && !model.expanded && (model.shell.phase === 'outward' || model.shell.phase === 'landed')}
            <div data-preview-pill class="preview-pill" class:fading={model.previewFading} aria-hidden="true">
              {#if notice}
                <p data-transcription-notice class="transcription-notice system-message">{notice}</p>
              {:else if model.fallbackText}
                <div data-fallback-result class="fallback-result">
                  {@render fallbackTag()}
                  <p class="preview-clip"><span>{model.fallbackText}</span></p>
                </div>
              {/if}
              {#if !model.fallbackText}
                <div data-preview-clip hidden={Boolean(notice)} class="preview-clip" {@attach measurePreview} {@attach confirmPaint}>
                  <div data-preview-content class="preview-content" class:literal={model.previewWords[0]?.separator !== undefined}>
                    {#each model.previewWords as word, index (word.id)}
                      {word.separator ?? (index ? ' ' : '')}<span
                        data-preview-word
                        data-word-id={word.id}
                        data-chunk-ordinal={word.chunkOrdinal}
                        data-reveal-delay-ms={word.revealDelayMs}
                        data-reveal-at-ms={word.concealed ? Infinity : revealStart(word)}
                        data-reveal-duration-ms={word.revealDurationMs}
                        class="preview-word"
                        class:preview-outgoing={word.outgoing}
                        class:preview-concealed={word.concealed}
                        {@attach (node) => revealWord(node, word)}
                      >{word.text}<span class="preview-reveal" data-text={word.text} aria-hidden="true"></span><span class="preview-trail" data-text={word.text} aria-hidden="true"></span></span>{word.trailing ?? ''}
                    {/each}{#if !model.reducedMotion && !model.previewFading && !model.previewFrozen}
                      <span data-preview-caret class="preview-caret"></span>
                    {/if}
                  </div>
                </div>
              {/if}
            </div>
          {/if}
        </div>
      </div>
    </div>
    <button
      class="matrix-shell"
      type="button"
      class:recovery-target={Boolean(model.recoveryNotice)}
      aria-label={recovery?.interrupted ? 'Expand Echo overlay to recover or discard' : unsaved
        ? 'Expand Echo overlay to read unsaved text' : recovery ? 'Expand Echo overlay to retry locally or dismiss' : 'Expand Echo overlay'}
      aria-hidden={model.expanded}
      onpointerdown={onDragStart}
      onpointermove={(event) => void onDragMove(event)}
      onpointerup={onDragEnd}
      onpointercancel={onDragEnd}
      onclick={onToggle}
      ondblclick={(event) => event.stopPropagation()}
    >
      <span data-halo-ring class="orb-halo" aria-hidden="true">
        <OrbLight
          warning={model.statusTone === 'warning'}
          class="echo-threaded-ring"
          eligible={lightEligible}
          reducedMotion={Boolean(model.reducedMotion)}
          shell={shell}
          motion={model.motion}
          {light}
          {glowCanvas}
          colors={model.ringColors}
          tone={model.statusTone}
          pose={model.haloPose}
          animationSpeed={model.animationSpeed}
          transitionMs={model.reducedMotion ? 0 : 300}
        />
      </span>
    </button>

    <div class="detail" aria-hidden={!model.expanded}>
      <div class="detail-content">
        {#if model.copyNotice}
          <p class="transcription-notice system-message">{model.copyNotice}</p>
        {:else if recovery?.interrupted && !model.isBusy}
          <p class="system-message">Recording interrupted</p>
          <span class="system-message">Recover the captured speech without copying or pasting.</span>
        {:else if unsaved && !model.isBusy}
          <p class="system-message">{unsavedCount > 1 ? `${unsavedCount} unsaved` : 'History not saved'}</p>
          {#key unsaved.id}
            <textarea readonly aria-label="Unsaved transcript" value={unsaved.text}></textarea>
          {/key}
        {:else if recovery && !model.isBusy && !model.isLoading && pendingJob === undefined}
          <p class="system-message">Local transcription failed</p>
          <span class="system-message">{#if model.snapshot.transcriptionSource === 'local'}{model.currentModelText}<br />{/if}{recovery.historyOnly ? 'Retry saves to History only.' : 'Audio stays on this device.'}</span>
        {:else if model.transcriptionNotice}
          <p class="transcription-notice system-message">{model.transcriptionNotice}</p>
        {:else if model.hasVisibleError}
          <p class="system-message">Error</p>
          <span class="system-message">{model.actionError || model.errorLabel}</span>
        {:else if model.hasVisibleSuccess}
          <p class="system-message">Transcript ready</p>
          {#if model.fallbackText}{@render fallbackTag()}{/if}
          {#if model.snapshot.lastTranscript?.text}
            <span class="transcript-text">{model.snapshot.lastTranscript.text}</span>
          {:else}
            <span class="system-message">Last transcript copied.</span>
          {/if}
        {:else if model.isBusy || model.isLoading || model.fallbackNotice}
          <p class="system-message">{model.fallbackNotice || model.activityText}</p>
          <span class="system-message">Next recording · {model.currentModelText}</span>
        {:else if pendingJob !== undefined}
          <p class="system-message">Finishing dictation</p>
        {:else}
          <p class="system-message">Ready</p>
          <dl class="idle-grid" aria-label="Current overlay configuration">
            <div><dt>Model</dt><dd>{model.currentModelText}</dd></div>
            <div><dt>Shortcut</dt><dd>{model.snapshot.activeShortcut}</dd></div>
          </dl>
        {/if}
      </div>
      <div class="detail-actions">
        {#if model.snapshot.state === 'recording'}
          <button type="button" onclick={onStop}>Stop</button>
        {/if}
        {#if pendingJob !== undefined}
          {#key pendingJob}
            {@const id = pendingJob}
            <button class="cancel-job" type="button" onclick={() => onCancel?.(id)}>{model.isBusy ? 'Cancel pending' : 'Cancel'}</button>
          {/key}
        {:else if unsaved && !model.isBusy && !recovery?.interrupted}
          {#key unsaved.id}
            <!-- A second click before Svelte replaces this button still belongs to the first transcript. -->
            {@const id = untrack(() => unsaved!.id)}
            <button type="button" aria-label="Dismiss unsaved transcript" onclick={() => onCloseUnsaved?.(id)}>Dismiss</button>
          {/key}
        {:else if !recovery?.interrupted && model.hasVisibleSuccess && model.snapshot.lastTranscript?.id}
          <button type="button" onclick={onCopy}>{model.copyStatus || 'Copy'}</button>
        {/if}
      </div>
      {#if recovery}
        {#key recovery.id}
          {@const id = recovery.id}
          <div class="detail-actions local-recovery">
            {#if recovery.interrupted}
              <span class="system-message">{recovery.count > 1 ? `${recovery.count} left · ` : ''}{recovery.secondsRemaining}s</span>
              <button type="button" class="recover-history" onclick={() => onInterruption?.(id, 'recover')}>Recover to History</button>
              <button type="button" class="discard-recording" onclick={() => onInterruption?.(id, 'discard')}>Discard</button>
            {:else}
              <span class="system-message">{recovery.count > 1 ? `${recovery.count} failed · ` : 'Local · '}{recovery.secondsRemaining}s</span>
              <button class="retry-local" type="button" onclick={() => onRetry?.(id)}>Retry locally</button>
              <button class="dismiss-local" type="button" onclick={() => onDismiss?.(id)}>Dismiss</button>
            {/if}
          </div>
        {/key}
      {/if}
    </div>
    <button
      class="collapse-button"
      type="button"
      aria-label="Collapse Echo overlay"
      aria-hidden={!model.expanded}
      onclick={onCollapse}
    ></button>
  </section>
</main>
