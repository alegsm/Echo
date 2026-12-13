const FN_SHORTCUT = 'Fn';
const WINDOWS_CONTROL_SHORTCUT = 'Control+Windows';
const LEGACY_UNREGISTERABLE_SHORTCUTS = new Set(['Ctrl+Opt', 'Control+Option']);
const TAP_MAX_MS = 300;
const RELEASE_DEBOUNCE_MS = 80;
/** A second press within this time of an armed tap's press re-copies instead of finishing. */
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

// `recopy` is the binding the tap's own press received, so a window that closes or a setting that
// turns off between the two presses still completes the gesture, bound to what that press read.
type HotkeyState<Binding> =
  | { phase: 'idle' }
  | HandsFree<Binding>
  | { phase: 'initial-held'; pressedAt: number; releasedAt?: number; recopy?: Binding }
  | { phase: 'finishing-held'; pressedAt: number; releasedAt?: number };
type HandsFree<Binding> = { phase: 'hands-free'; tapPressedAt: number; recopy?: Binding };
type HotkeyInput<Binding> =
  | { type: 'press'; at: number; recopy?: Binding }
  | { type: 'release' | 'debounce'; at: number };
type HotkeyEffect = 'start' | 'stop' | 'latch' | 'recopy';
type HotkeyTransition<Binding> = { state: HotkeyState<Binding>; effect?: HotkeyEffect; recopy?: Binding };

/** Pure edge transitions; timestamps always describe physical edges, not timer delivery. */
function transitionHotkey<Binding>(state: HotkeyState<Binding>, input: HotkeyInput<Binding>): HotkeyTransition<Binding> {
  if (input.type === 'press') {
    if (state.phase === 'idle') {
      return {
        state: { phase: 'initial-held', pressedAt: input.at, recopy: input.recopy },
        effect: 'start'
      };
    }
    if (state.phase === 'hands-free') {
      if (isDoubleTap(state, input.at)) return { state: { phase: 'idle' }, effect: 'recopy', recopy: state.recopy };
      return { state: { phase: 'finishing-held', pressedAt: input.at } };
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
  if (state.releasedAt === undefined || input.at < state.releasedAt + RELEASE_DEBOUNCE_MS) {
    return { state };
  }
  if (state.phase === 'initial-held' && state.releasedAt - state.pressedAt <= TAP_MAX_MS) {
    return {
      state: { phase: 'hands-free', tapPressedAt: state.pressedAt, recopy: state.recopy },
      effect: 'latch'
    };
  }
  return { state: { phase: 'idle' }, effect: 'stop' };
}

function isDoubleTap<Binding>(
  state: HotkeyState<Binding>,
  pressedAt: number
): state is HandsFree<Binding> & { recopy: Binding } {
  return state.phase === 'hands-free' && state.recopy !== undefined
    && pressedAt - state.tapPressedAt <= DOUBLE_TAP_MAX_MS;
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

/** `settings` when the primary/fallback pair differs from the previous `configure()` call. */
export type FallbackRegistrationCause = 'automatic' | 'settings';

type HotkeyControllerOptions<Binding extends object> = {
  boundary: HotkeyBoundary;
  /**
   * Read once at each press from idle, with that press's timestamp. A returned binding arms a double tap
   * starting at this press and is handed back unchanged to `onRecopy`; `undefined` leaves the press unarmed.
   */
  bindRecopy?(pressedAt: number): Binding | undefined;
  clock?: HotkeyClock;
  /**
   * `cause` is `recopy` when a double tap cancels the recording its first tap started.
   * Returning `false` reports a failed cancel, and the re-copy does not run.
   */
  onCancel(cause?: 'recopy'): void | boolean | Promise<void | boolean>;
  onHandsFreeChanged?(active: boolean): void;
  onError?(error: unknown): void;
  /** Reports the fallback registration that runs only after native capture failed. */
  onFallbackRegistration?(registered: boolean, cause: FallbackRegistrationCause): void;
  onPress(): void | boolean | Promise<void | boolean>;
  /** Runs after the first tap's capture is cancelled, with the binding its first press received. */
  onRecopy?(binding: Binding): void | Promise<void>;
  onRelease(): void | Promise<void>;
  /** An `automatic` fallback rejection resolves with no shortcut instead of rejecting `configure()`. */
  quietAutomaticFallbackFailure?: boolean;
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
  private cancelTimer: (() => void) | undefined;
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
      if (event.state === 'pressed') this.press();
      if (event.state === 'released') this.release();
    });
    if (this.isDisposed) pendingUnlisten();
    else this.unlistenFn = pendingUnlisten;
  }

  async configure(primaryValue: string | undefined, fallbackValue?: string) {
    if (this.isDisposed) return undefined;
    const primary = normalizeShortcut(primaryValue);
    const fallback = normalizeShortcut(fallbackValue);
    // Startup, availability events and unrelated settings changes keep the pair.
    const cause: FallbackRegistrationCause = this.configurationRevision > 0
      && (primary !== this.requestedPrimary || fallback !== this.requestedFallback) ? 'settings' : 'automatic';
    this.requestedPrimary = primary;
    this.requestedFallback = fallback;
    const revision = ++this.configurationRevision;
    const configured = this.configurationTail.then(() =>
      this.applyConfiguration(primaryValue, fallbackValue, revision, cause)
    );
    this.configurationTail = configured.catch(() => undefined);
    return configured;
  }

  private async applyConfiguration(
    primaryValue: string | undefined,
    fallbackValue: string | undefined,
    revision: number,
    cause: FallbackRegistrationCause
  ) {
    const primary = normalizeShortcut(primaryValue);
    const fallback = normalizeShortcut(fallbackValue);
    if (primary === this.configuredPrimary && fallback === this.configuredFallback && this.nativeAvailable === this.configuredNativeAvailable) {
      return this.activeShortcut;
    }
    this.configuredPrimary = undefined;
    this.configuredFallback = undefined;
    await this.cancelIntent();
    await this.clearActiveShortcut();
    this.suppressUntilRelease = false;
    if (this.configurationChanged(revision)) return undefined;
    if (!primary) {
      await this.options.boundary.setFnCaptureEnabled(false);
      if (!this.configurationChanged(revision)) this.rememberConfiguration(primary, fallback);
      return undefined;
    }
    if (isNativeModifierShortcut(primary)) {
      const active = await this.configureNative(primary, fallback, revision, cause);
      // A quiet fallback failure stays unremembered, so the next configure() registers again.
      if (active !== undefined && !this.configurationChanged(revision)) this.rememberConfiguration(primary, fallback);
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
  reset(suppressHeld = false) {
    this.suppressUntilRelease ||= suppressHeld && (this.state.phase === 'initial-held' || this.state.phase === 'finishing-held')
      && this.state.releasedAt === undefined;
    this.generation += 1;
    this.cancelTimer?.();
    this.cancelTimer = undefined;
    this.state = { phase: 'idle' };
    this.options.onHandsFreeChanged?.(false);
  }

  async dispose() {
    if (this.isDisposed) return;
    this.isDisposed = true;
    const cancelling = this.cancelIntent();
    this.configurationRevision += 1;
    this.unlistenFn?.();
    this.unlistenFn = undefined;
    await this.configurationTail;
    await this.clearActiveShortcut().catch(() => undefined);
    await this.options.boundary.setFnCaptureEnabled(false).catch(() => undefined);
    await cancelling;
  }

  private press(at?: number) {
    this.edge('press', at);
  }

  private release(at?: number) {
    this.edge('release', at);
  }

  /** Each physical edge reads the clock once; every decision about that edge uses this reading. */
  private edge(type: 'press' | 'release', at = this.clock.now()) {
    if (this.isDisposed) return;
    if (this.suppressUntilRelease) {
      if (type === 'release') this.suppressUntilRelease = false;
      return;
    }
    this.dispatch({ type: 'debounce', at });
    this.dispatch(type === 'press' ? this.pressInput(at) : { type, at });
  }

  private pressInput(at: number): HotkeyInput<Binding> {
    const recopy = this.state.phase === 'idle' ? this.options.bindRecopy?.(at) : undefined;
    return { type: 'press', at, recopy };
  }

  private dispatch(input: HotkeyInput<Binding>) {
    const previous = this.state;
    const { state, effect, recopy } = transitionHotkey(previous, input);
    if (state === previous) return;
    this.cancelTimer?.();
    this.cancelTimer = undefined;
    this.state = state;
    if ('releasedAt' in state && state.releasedAt !== undefined) {
      const generation = this.generation;
      const deadline = state.releasedAt + RELEASE_DEBOUNCE_MS;
      this.cancelTimer = this.clock.schedule(() => {
        if (this.isDisposed || generation !== this.generation || this.state !== state) return;
        // Timer delivery can precede the deadline on the coarsened monotonic clock.
        this.dispatch({ type: 'debounce', at: Math.max(this.clock.now(), deadline) });
      }, RELEASE_DEBOUNCE_MS);
    }
    if (effect === 'start') {
      const generation = ++this.generation;
      let starting: void | boolean | Promise<void | boolean>;
      try {
        starting = this.options.onPress();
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
    if (effect === 'latch') this.options.onHandsFreeChanged?.(true);
    if (effect === 'stop') {
      this.reset();
      void this.options.onRelease();
    }
    if (effect === 'recopy' && recopy) void this.recopy(recopy);
  }

  private async recopy(binding: Binding) {
    this.reset();
    // The gesture fires on the second press edge, so that press is still held. Its repeats
    // and its release must not start or stop anything.
    this.suppressUntilRelease = true;
    try {
      if (await this.options.onCancel('recopy') === false || this.isDisposed) return;
      await this.options.onRecopy?.(binding);
    } catch (error) {
      this.options.onError?.(error);
    }
  }

  private async configureNative(
    shortcut: string,
    fallback: string | undefined,
    revision: number,
    cause: FallbackRegistrationCause
  ): Promise<string | undefined> {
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
    // Native capture failed above, so a fallback failure leaves no working shortcut.
    let registered: boolean;
    try {
      registered = await this.registerGlobal(fallback, revision, true);
    } catch (error) {
      if (!this.configurationChanged(revision)) this.options.onFallbackRegistration?.(false, cause);
      if (cause === 'automatic' && this.options.quietAutomaticFallbackFailure) return undefined;
      throw error;
    }
    if (registered) this.options.onFallbackRegistration?.(true, cause);
    return this.activeShortcut;
  }

  private async registerGlobal(shortcut: string, revision: number, toggle = false) {
    let held = false;
    const registration = ++this.registrationGeneration;
    await this.options.boundary.register(shortcut, (event) => {
      if (this.isDisposed || this.activeShortcut !== shortcut || registration !== this.registrationGeneration) return;
      if (!toggle) {
        if (event.state === 'Pressed') this.press();
        if (event.state === 'Released') this.release();
        return;
      }
      // Toggle mode never passes releases to `release()`, so the release ends suppression here.
      if (event.state === 'Released') { held = false; this.suppressUntilRelease = false; return; }
      if (held) return;
      held = true;
      const at = this.clock.now();
      if (isDoubleTap(this.state, at)) {
        this.press(at);
      } else if (this.hasIntent()) {
        this.reset();
        void this.options.onRelease();
      } else {
        this.press(at);
        this.release(at);
        this.dispatch({ type: 'debounce', at: at + RELEASE_DEBOUNCE_MS });
      }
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
