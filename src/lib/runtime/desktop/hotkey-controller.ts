const FN_SHORTCUT = 'Fn';
const WINDOWS_CONTROL_SHORTCUT = 'Control+Windows';
const LEGACY_UNREGISTERABLE_SHORTCUTS = new Set(['Ctrl+Opt', 'Control+Option']);
const TAP_MAX_MS = 300;
const RELEASE_DEBOUNCE_MS = 80;
/** With repeat bound, a press sooner than this after a release is contact bounce; from here on it is a second tap. */
const REPEAT_BOUNCE_MS = 30;
/** A second press within this time of an armed tap's press repeats the last transcript. A tap that stops waits this long. */
const DOUBLE_TAP_MAX_MS = 500;

export type HotkeyClock = {
  now(): number;
  schedule(callback: () => void, delayMs: number): () => void;
};

export const monotonicClock: HotkeyClock = {
  now: () => performance.now(),
  schedule(callback, delayMs) {
    const timer = setTimeout(callback, delayMs);
    return () => clearTimeout(timer);
  }
};

type HotkeyState<Binding> =
  | { phase: 'idle' }
  | HandsFree<Binding>
  | { phase: 'initial-held'; pressedAt: number; releasedAt?: number; repeat?: Binding }
  | FinishingHeld<Binding>;
type HandsFree<Binding> = { phase: 'hands-free'; tapPressedAt: number; repeat?: Binding };
/** `repeat` is bound to this press and not to the one that started the recording. `isStaged` once a tap has closed the microphone. */
type FinishingHeld<Binding> = {
  phase: 'finishing-held'; pressedAt: number; releasedAt?: number; repeat?: Binding; isStaged?: true;
};
type HotkeyPress<Binding> = { type: 'press'; at: number; repeat?: Binding };
type HotkeyInput<Binding> =
  | HotkeyPress<Binding>
  | { type: 'release' | 'debounce' | 'timer'; at: number };
type HotkeyEffect = 'start' | 'stage' | 'stop' | 'latch' | 'repeat';
type HotkeyTransition<Binding> = { state: HotkeyState<Binding>; effect?: HotkeyEffect; repeat?: Binding };

/** Pure edge transitions; timestamps always describe physical edges, not timer delivery. */
function transitionHotkey<Binding>(state: HotkeyState<Binding>, input: HotkeyInput<Binding>): HotkeyTransition<Binding> {
  if (input.type === 'press') {
    if (isDoubleTap(state, input.at)) return { state: { phase: 'idle' }, effect: 'repeat', repeat: state.repeat };
    if (state.phase === 'idle') {
      return {
        state: { phase: 'initial-held', pressedAt: input.at, repeat: input.repeat },
        effect: 'start'
      };
    }
    if (state.phase === 'hands-free') {
      return { state: { phase: 'finishing-held', pressedAt: input.at, repeat: input.repeat } };
    }
    if (state.releasedAt !== undefined) {
      const { releasedAt: _bounced, ...held } = state;
      return { state: held };
    }
    return { state };
  }
  if (state.phase === 'idle' || state.phase === 'hands-free') return { state };
  if (input.type === 'release') {
    return state.releasedAt === undefined
      ? { state: { ...state, releasedAt: input.at } }
      : { state };
  }
  if (isStoppingTap(state)) {
    if (input.at - state.pressedAt > DOUBLE_TAP_MAX_MS) return { state: { phase: 'idle' }, effect: 'stop' };
    // An edge at this time can be the second press, which needs no closed microphone.
    if (input.type !== 'timer' || state.isStaged || input.at < state.releasedAt + REPEAT_BOUNCE_MS) return { state };
    return { state: { ...state, isStaged: true }, effect: 'stage', repeat: state.repeat };
  }
  if (state.releasedAt === undefined || input.at < state.releasedAt + RELEASE_DEBOUNCE_MS) {
    return { state };
  }
  if (state.phase === 'initial-held' && isReleasedTap(state)) {
    return {
      state: { phase: 'hands-free', tapPressedAt: state.pressedAt, repeat: state.repeat },
      effect: 'latch'
    };
  }
  return { state: { phase: 'idle' }, effect: 'stop' };
}

type ReleasedTap<Binding> = Extract<HotkeyState<Binding>, { pressedAt: number }> & { releasedAt: number };

function isReleasedTap<Binding>(state: HotkeyState<Binding>): state is ReleasedTap<Binding> {
  return 'pressedAt' in state && state.releasedAt !== undefined
    && state.releasedAt - state.pressedAt <= TAP_MAX_MS;
}

/** A tap that ends hands-free recording, unless a second press repeats. */
function isStoppingTap<Binding>(
  state: HotkeyState<Binding>
): state is FinishingHeld<Binding> & { releasedAt: number; repeat: Binding } {
  return state.phase === 'finishing-held' && state.repeat !== undefined && isReleasedTap(state);
}

function isDoubleTap<Binding>(
  state: HotkeyState<Binding>,
  pressedAt: number
): state is (HandsFree<Binding> | ReleasedTap<Binding>) & { repeat: Binding } {
  if (state.phase === 'hands-free') {
    return state.repeat !== undefined && pressedAt - state.tapPressedAt <= DOUBLE_TAP_MAX_MS;
  }
  return isReleasedTap(state) && state.repeat !== undefined
    && pressedAt - state.releasedAt >= REPEAT_BOUNCE_MS && pressedAt - state.pressedAt <= DOUBLE_TAP_MAX_MS;
}

type ShortcutEvent = { state: 'Pressed' | 'Released' };
export type FnEvent = { state?: 'pressed' | 'released' | 'available' | 'unavailable' };

export type HotkeyBoundary = {
  listenFn(listener: (event: FnEvent) => void): Promise<() => void>;
  register(shortcut: string, listener: (event: ShortcutEvent) => void): Promise<void>;
  setFnCaptureEnabled(enabled: boolean): Promise<void | boolean>;
  unregister(shortcut: string): Promise<void>;
};

export class HotkeyConfigurationError extends Error {
  constructor(reason: 'missing_fallback' | 'unregister_failed') {
    super(reason === 'missing_fallback'
      ? 'Native shortcut unavailable. Choose a fallback shortcut in Settings.'
      : 'The previous shortcut could not be removed. Try changing the shortcut again.');
  }
}

type HotkeyControllerOptions<Binding extends object> = {
  boundary: HotkeyBoundary;
  /** The press that starts a recording, or one that ends hands-free recording and can become a gesture of its own. */
  bindRepeat?(pressedAt: number, isRecording: boolean): Binding | undefined;
  clock?: HotkeyClock;
  onCancel(binding?: Binding): void | boolean | Promise<void | boolean>;
  /** The press that got this binding can no longer be repeated, so it dictates. Never said after a stop, a cancel or a repeat. */
  onDecided?(binding: Binding): void;
  onRevoke?(binding: Binding): void;
  onHandsFreeChanged?(active: boolean): void;
  onError?(error: unknown): void;
  /** The tap with this binding stops the recording unless a second press repeats, so nothing more is recorded. */
  onStage?(binding: Binding): void;
  /** The press with this binding ends the recording too, but is too long for a tap. Until its release the recording goes on. */
  onHold?(binding: Binding): void;
  /** Whether something else is ending the recording already. Until that is over, no key starts or stops anything. */
  isEnding?(): boolean;
  onPress(binding?: Binding): void | boolean | Promise<void | boolean>;
  onRepeatSettled?(binding: Binding): void | Promise<void>;
  onRelease(): void | Promise<void>;
};

/** Owns tap/hold intent, debounce and registration for every desktop shortcut source. */
export function createHotkeyController<Binding extends object>(options: HotkeyControllerOptions<Binding>) {
  return new HotkeyController(options);
}

class HotkeyController<Binding extends object> {
  private activeShortcut: string | undefined;
  private registrationGeneration = 0;
  private configuredFallback: string | undefined;
  private configuredPrimary: string | undefined;
  private requestedPrimary: string | undefined;
  private requestedFallback: string | undefined;
  private configurationTail = Promise.resolve<string | undefined>(undefined);
  private configurationRevision = 0;
  private nativeAvailable = true;
  private configuredNativeAvailable = true;
  private isDisposed = false;
  private state: HotkeyState<Binding> = { phase: 'idle' };
  private generation = 0;
  private suppressUntilRelease = false;
  private repeating?: Binding;
  /** The latest press that belongs to a repeat gesture. It has no release time while it is held. */
  private consumed?: { releasedAt?: number };
  /** The press that was ending a recording when something else ended it. A second press still belongs to it. */
  private leftover?: HotkeyState<Binding>;
  private cancelTimer: (() => void) | undefined;
  /** The first press that a second one can still repeat. */
  private undecided?: { binding: Binding; pressedAt: number };
  private cancelDecision?: () => void;
  private readonly clock: HotkeyClock;
  private unlistenFn: (() => void) | undefined;

  constructor(private readonly options: HotkeyControllerOptions<Binding>) {
    this.clock = options.clock ?? monotonicClock;
  }

  async start() {
    if (this.isDisposed || this.unlistenFn) return;
    const pendingUnlisten = await this.options.boundary.listenFn((event) => {
      if (event.state === 'available' || event.state === 'unavailable') {
        this.nativeAvailable = event.state === 'available';
        if (isNativeModifierShortcut(this.requestedPrimary)) {
          void this.configure(this.requestedPrimary, this.requestedFallback).catch((error: unknown) => {
            this.options.onError?.(error);
          });
        }
        return;
      }
      if (!this.nativeAvailable || !isNativeModifierShortcut(this.activeShortcut)) return;
      if (event.state === 'pressed') this.edge('press');
      if (event.state === 'released') this.edge('release');
    });
    if (this.isDisposed) pendingUnlisten();
    else this.unlistenFn = pendingUnlisten;
  }

  async configure(primaryValue: string | undefined, fallbackValue?: string) {
    if (this.isDisposed) return undefined;
    this.requestedPrimary = normalizeShortcut(primaryValue);
    this.requestedFallback = normalizeShortcut(fallbackValue);
    const revision = ++this.configurationRevision;
    const configured = this.configurationTail.then(() =>
      this.applyConfiguration(primaryValue, fallbackValue, revision)
    );
    this.configurationTail = configured.catch(() => undefined);
    return configured;
  }

  private async applyConfiguration(
    primaryValue: string | undefined,
    fallbackValue: string | undefined,
    revision: number
  ) {
    const primary = normalizeShortcut(primaryValue);
    const fallback = normalizeShortcut(fallbackValue);
    if (primary === this.configuredPrimary && fallback === this.configuredFallback && this.nativeAvailable === this.configuredNativeAvailable) {
      return this.activeShortcut;
    }
    this.configuredPrimary = undefined;
    this.configuredFallback = undefined;
    if (this.repeating) this.reset();
    await this.cancelIntent();
    await this.clearActiveShortcut();
    this.suppressUntilRelease = false;
    this.consumed = this.leftover = undefined;
    if (this.configurationChanged(revision)) return undefined;
    if (!primary) {
      await this.options.boundary.setFnCaptureEnabled(false);
      if (!this.configurationChanged(revision)) this.rememberConfiguration(primary, fallback);
      return undefined;
    }
    if (isNativeModifierShortcut(primary)) {
      const active = await this.configureNative(primary, fallback, revision);
      if (!this.configurationChanged(revision)) this.rememberConfiguration(primary, fallback);
      return active;
    }
    await this.options.boundary.setFnCaptureEnabled(false);
    try {
      if (await this.registerGlobal(primary, revision)) {
        this.rememberConfiguration(primary, fallback);
        return primary;
      }
    } catch (primaryError) {
      if (!fallback || fallback === primary) throw primaryError;
      if (await this.registerGlobal(fallback, revision)) {
        this.rememberConfiguration(primary, fallback);
        return fallback;
      }
    }
    return undefined;
  }

  getActiveShortcut() {
    return this.activeShortcut;
  }

  isHandsFree() {
    return this.state.phase === 'hands-free' || this.state.phase === 'finishing-held';
  }

  hasIntent() {
    return this.state.phase !== 'idle';
  }

  /** Invalidates callbacks before a terminal capture action can notify subscribers. */
  revokeRepeat() {
    if (!this.repeating) return;
    this.generation++;
    this.options.onRevoke?.(this.repeating);
  }

  reset(suppressHeld = false) {
    this.revokeRepeat();
    if (suppressHeld && this.state.phase === 'finishing-held' && this.state.repeat) this.leftover = this.state;
    else this.suppressUntilRelease ||= suppressHeld && (this.state.phase === 'initial-held' || this.state.phase === 'finishing-held')
      && this.state.releasedAt === undefined;
    this.generation += 1;
    this.cancelTimer?.();
    this.cancelTimer = undefined;
    this.cancelDecision?.();
    this.undecided = undefined;
    this.state = { phase: 'idle' };
    this.options.onHandsFreeChanged?.(false);
  }

  async dispose() {
    if (this.isDisposed) return;
    this.isDisposed = true;
    this.revokeRepeat();
    const cancelling = this.cancelIntent();
    this.configurationRevision += 1;
    this.unlistenFn?.();
    this.unlistenFn = undefined;
    await this.configurationTail;
    await this.clearActiveShortcut().catch(() => undefined);
    await this.options.boundary.setFnCaptureEnabled(false).catch(() => undefined);
    await cancelling;
  }

  /** Each physical edge reads the clock once; every decision about that edge uses this reading. */
  private edge(type: 'press' | 'release') {
    if (this.isDisposed) return;
    const at = this.clock.now();
    if (this.consume(type, at) || this.finishLeftover(type, at)) return;
    if (this.suppressUntilRelease) {
      this.suppressUntilRelease = type === 'press';
      return;
    }
    if (this.ignoreWhileEnding(type)) return;
    this.decide(at);
    this.dispatch({ type: 'debounce', at });
    this.dispatch(type === 'press' ? this.pressInput(at) : { type, at });
  }

  /**
   * Keeps every edge of a repeat gesture from starting or stopping anything: the held second press with its
   * auto-repeats and bounce, and any press made before the gesture settles.
   */
  private consume(type: 'press' | 'release', at: number) {
    if (this.repeating) this.consumed ??= {};
    if (!this.consumed) return false;
    const { releasedAt } = this.consumed;
    if (type === 'release') {
      this.consumed.releasedAt ??= at;
      return true;
    }
    if (this.repeating || releasedAt === undefined || at - releasedAt < REPEAT_BOUNCE_MS) {
      this.consumed = {};
      return true;
    }
    this.consumed = undefined;
    return false;
  }

  /** Follows a gesture whose recording is over, so that neither its release nor its second press does anything. */
  private finishLeftover(type: 'press' | 'release', at: number) {
    if (!this.leftover) return false;
    const { state } = transitionHotkey(this.leftover, { type: 'debounce', at });
    if (state.phase === 'idle') {
      this.leftover = undefined;
      return false;
    }
    const next = transitionHotkey(state, { type, at });
    this.leftover = next.effect ? undefined : next.state;
    if (next.effect) this.consumed = {};
    return true;
  }

  /** A press that begins while the recording ends stays without effect until its own release, however long that takes. */
  private ignoreWhileEnding(type: 'press' | 'release') {
    if (!this.options.isEnding?.()) return false;
    if (type === 'press') this.consumed = {};
    return true;
  }

  /** Resolves the first press once `at` is too late for a second one to repeat. */
  private decide(at: number) {
    if (!this.undecided || at - this.undecided.pressedAt <= DOUBLE_TAP_MAX_MS) return;
    const { binding } = this.undecided;
    this.cancelDecision?.();
    this.undecided = undefined;
    this.options.onDecided?.(binding);
  }

  private scheduleDecision(decision: { binding: Binding; pressedAt: number }, elapsed = 0) {
    this.undecided = decision;
    this.cancelDecision = this.clock.schedule(() => {
      if (this.undecided !== decision) return;
      // Timer delivery can precede the deadline on the coarsened monotonic clock.
      const at = this.clock.now();
      this.decide(at);
      if (this.undecided === decision) this.scheduleDecision(decision, at - decision.pressedAt);
    }, DOUBLE_TAP_MAX_MS - elapsed + 1);
  }

  private pressInput(at: number): HotkeyPress<Binding> {
    const isRecording = this.state.phase === 'hands-free';
    const binds = this.state.phase === 'idle' || (isRecording && !isDoubleTap(this.state, at));
    return { type: 'press', at, repeat: binds ? this.options.bindRepeat?.(at, isRecording) : undefined };
  }

  private dispatch(input: HotkeyInput<Binding>) {
    const previous = this.state;
    const { state, effect, repeat } = transitionHotkey(previous, input);
    if (state === previous) return;
    this.cancelTimer?.();
    this.cancelTimer = undefined;
    this.state = state;
    if ('releasedAt' in state && state.releasedAt !== undefined) {
      if (isStoppingTap(state)) this.scheduleTap(state, input.at);
      else this.scheduleRelease(state, state.releasedAt + RELEASE_DEBOUNCE_MS, input.at);
    } else if (state.phase === 'finishing-held' && state.repeat) this.scheduleHold(state, state.repeat, input.at);
    if (effect === 'start') {
      const generation = ++this.generation;
      if (input.type === 'press' && input.repeat) {
        this.scheduleDecision({ binding: input.repeat, pressedAt: input.at });
      }
      let starting: void | boolean | Promise<void | boolean>;
      try {
        starting = this.options.onPress(input.type === 'press' ? input.repeat : undefined);
      } catch {
        void this.cancelIntent();
        return;
      }
      void Promise.resolve(starting).then((started) => {
        if (started === false && generation === this.generation) return this.cancelIntent();
      }).catch(() => {
        if (generation === this.generation) return this.cancelIntent();
      });
    }
    if (effect === 'stage' && repeat) this.options.onStage?.(repeat);
    if (effect === 'latch') this.options.onHandsFreeChanged?.(true);
    if (effect === 'stop') {
      this.reset();
      void this.options.onRelease();
    }
    if (effect === 'repeat' && repeat) void this.repeat(repeat);
  }

  private scheduleRelease(state: HotkeyState<Binding>, deadline: number, at: number) {
    const { generation } = this;
    this.cancelTimer = this.clock.schedule(() => {
      if (this.isDisposed || generation !== this.generation || this.state !== state) return;
      // Timer delivery can precede the deadline on the coarsened monotonic clock.
      this.dispatch({ type: 'timer', at: Math.max(this.clock.now(), deadline) });
    }, deadline - at);
  }

  /** Closes the microphone once the tap can no longer bounce, and stops once it can no longer be repeated. */
  private scheduleTap(state: FinishingHeld<Binding> & { releasedAt: number }, at: number) {
    this.scheduleReading(state, state.isStaged ? state.pressedAt + DOUBLE_TAP_MAX_MS + 1 : state.releasedAt + REPEAT_BOUNCE_MS, at,
      now => {
        this.dispatch({ type: 'timer', at: now });
        if (this.state === state) this.scheduleTap(state, now);
      });
  }

  private scheduleHold(state: FinishingHeld<Binding>, binding: Binding, at: number) {
    const deadline = state.pressedAt + TAP_MAX_MS + 1;
    this.scheduleReading(state, deadline, at, now => {
      if (now < deadline) this.scheduleHold(state, binding, now);
      else this.options.onHold?.(binding);
    });
  }

  /** Runs `act` at `deadline` with what the clock reads then, which can still be less. */
  private scheduleReading(state: HotkeyState<Binding>, deadline: number, at: number, act: (now: number) => void) {
    const { generation } = this;
    this.cancelTimer = this.clock.schedule(() => {
      if (!this.isDisposed && generation === this.generation && this.state === state) act(this.clock.now());
    }, Math.max(deadline - at, 1));
  }

  private async repeat(binding: Binding) {
    this.reset();
    this.repeating = binding;
    const generation = this.generation;
    // The gesture fires on the second press edge, so that press is still held.
    this.consumed = {};
    try {
      if (await this.options.onCancel(binding) === false) return;
      if (this.isDisposed || generation !== this.generation) return;
      await this.options.onRepeatSettled?.(binding);
    } catch (error) {
      if (!this.isDisposed && generation === this.generation) this.options.onError?.(error);
    } finally {
      this.repeating = undefined;
    }
  }

  private async configureNative(shortcut: string, fallback: string | undefined, revision: number): Promise<string | undefined> {
    // Query health while capture is disabled. Recovery removes the old fallback first.
    const available = await this.options.boundary.setFnCaptureEnabled(false);
    if (this.configurationChanged(revision)) return undefined;
    this.nativeAvailable = available ?? this.nativeAvailable;
    if (this.nativeAvailable) {
      const enabled = await this.options.boundary.setFnCaptureEnabled(true);
      if (this.configurationChanged(revision)) {
        await this.options.boundary.setFnCaptureEnabled(false).catch(() => undefined);
        return undefined;
      }
      this.nativeAvailable = enabled ?? this.nativeAvailable;
      if (this.nativeAvailable) {
        this.activeShortcut = shortcut;
        return shortcut;
      }
    }
    if (!fallback || isNativeModifierShortcut(fallback)) {
      throw new HotkeyConfigurationError('missing_fallback');
    }
    await this.registerGlobal(fallback, revision, true);
    return this.activeShortcut;
  }

  private async registerGlobal(shortcut: string, revision: number, toggle = false) {
    let held = false;
    let releasedAt = -Infinity;
    // Whether the last press that counted could be repeated. Its contact can still bounce when its recording is over.
    let wasBound = false;
    const registration = ++this.registrationGeneration;
    await this.options.boundary.register(shortcut, (event) => {
      if (this.isDisposed || this.activeShortcut !== shortcut || registration !== this.registrationGeneration) return;
      if (!toggle) {
        if (event.state === 'Pressed') this.edge('press');
        if (event.state === 'Released') this.edge('release');
        return;
      }
      const at = this.clock.now();
      // Toggle mode never passes releases to `edge()`, so the release ends suppression here.
      if (event.state === 'Released') {
        if (held) releasedAt = at;
        held = false;
        this.suppressUntilRelease = false;
        this.consume('release', at);
        this.decide(at);
        this.dispatch({ type: 'debounce', at });
        return;
      }
      if (held) return;
      held = true;
      if (this.consume('press', at)) return;
      this.decide(at);
      this.dispatch({ type: 'debounce', at });
      if (wasBound && at - releasedAt < REPEAT_BOUNCE_MS) return;
      if (this.finishLeftover('press', at) || this.ignoreWhileEnding('press')) return;
      const isRepeat = isDoubleTap(this.state, at);
      const input = this.pressInput(at);
      wasBound = isRepeat || input.repeat !== undefined;
      if (this.hasIntent() && !isRepeat && !input.repeat) {
        this.reset();
        void this.options.onRelease();
        return;
      }
      const isStart = !this.hasIntent();
      this.dispatch(input);
      if (isRepeat) return;
      // The toggle ignores how long a press is held, so each one counts as a tap.
      this.dispatch({ type: 'release', at });
      if (isStart) this.dispatch({ type: 'debounce', at: at + RELEASE_DEBOUNCE_MS });
    });
    this.activeShortcut = shortcut;
    if (this.configurationChanged(revision)) {
      await this.clearActiveShortcut();
      return false;
    }
    return true;
  }

  private async clearActiveShortcut() {
    this.registrationGeneration += 1;
    const previous = this.activeShortcut;
    if (previous && !isNativeModifierShortcut(previous)) {
      try {
        await this.options.boundary.unregister(previous);
      } catch {
        throw new HotkeyConfigurationError('unregister_failed');
      }
    }
    this.activeShortcut = undefined;
  }

  private async cancelIntent() {
    if (!this.hasIntent()) return;
    this.reset();
    await this.options.onCancel();
  }

  private rememberConfiguration(primary: string | undefined, fallback: string | undefined) {
    this.configuredNativeAvailable = this.nativeAvailable;
    this.configuredPrimary = primary;
    this.configuredFallback = fallback;
  }

  private configurationChanged(revision: number) {
    return this.isDisposed || revision !== this.configurationRevision;
  }
}

function normalizeShortcut(value: string | undefined) {
  const shortcut = value?.trim();
  if (!shortcut) return undefined;
  if (LEGACY_UNREGISTERABLE_SHORTCUTS.has(shortcut)) return FN_SHORTCUT;
  const lowerShortcut = shortcut.toLowerCase();
  if (lowerShortcut === 'fn' || lowerShortcut === 'function') return FN_SHORTCUT;
  if (['control+windows', 'ctrl+windows', 'control+super', 'ctrl+super'].includes(lowerShortcut)) {
    return WINDOWS_CONTROL_SHORTCUT;
  }
  return shortcut;
}

function isNativeModifierShortcut(shortcut: string | undefined) {
  return shortcut === FN_SHORTCUT || shortcut === WINDOWS_CONTROL_SHORTCUT;
}
