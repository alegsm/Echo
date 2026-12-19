import type { DashboardContext } from '../context';
import { keySaved } from './provider-controller';
import { recording } from './provider-selection';
import type { ModelId } from './polish-catalog';

// Mount-time test doubles only. Neither model has a production adapter.
export type PolishTestCapabilities = {
  onivo?: {
    engineAvailable: boolean;
    install(progress: (percent: number) => void, signal: AbortSignal): Promise<void>;
    verify(signal: AbortSignal): Promise<boolean>;
    use(signal: AbortSignal): Promise<'resident' | 'stopped'>;
    stop(signal: AbortSignal): Promise<void>;
    remove(signal: AbortSignal): Promise<void>;
  };
  qwen?: {
    check(generation: number, signal: AbortSignal): Promise<boolean>;
    use(generation: number, signal: AbortSignal): Promise<void>;
  };
};

type Active = 'off' | 'onivo' | 'qwen';
type Operation = 'install' | 'verify' | 'useLocal' | 'stop' | 'remove' | 'check' | 'useQwen';
type PolishState = {
  open: boolean;
  inspected: ModelId;
  active: Active;
  sample: { count: string; input: string; output: string };
  pending: Operation | null;
  failure: Operation | null;
  progress: number;
  file: 'missing' | 'unverified' | 'verified';
  resident: boolean;
  confirming: boolean;
  presence: 'unknown' | 'known' | 'failed';
  generation: number;
  ready: number | null;
  qwenConsent: number | null;
};

export function initialPolishState(): PolishState {
  return {
    open: false, inspected: 'off', active: 'off',
    sample: { count: '1000', input: '300', output: '100' },
    pending: null, failure: null, progress: 0, file: 'missing', resident: false, confirming: false,
    presence: 'unknown', generation: 0, ready: null, qwenConsent: null
  };
}

const groq = 'groq-whisper-turbo';
export function createPolishController(ctx: DashboardContext, state: PolishState, simulation?: PolishTestCapabilities) {
  const local = simulation?.onivo;
  const qwen = simulation?.qwen;
  let operation: AbortController | undefined;
  let disposed = false;
  const locked = () => disposed || !state.open || recording(ctx);
  const busy = () => locked() || !!operation || state.confirming;
  const activating = () => state.pending === 'useQwen' || state.pending === 'useLocal';

  function invalidate() {
    const previous = operation;
    operation = undefined;
    state.pending = null;
    state.confirming = false;
    previous?.abort();
  }

  function keyStatus() {
    if (state.presence !== 'known') return state.presence;
    if (!keySaved(ctx, groq) || ctx.settings().providerKeySaved?.[groq] === false) return 'missing';
    return ctx.settings().providerKeyStatuses?.[groq] === 'invalid' ? 'invalid' : 'saved';
  }

  function forgetQwen() {
    if (state.pending === 'check' || state.pending === 'useQwen') invalidate();
    if (state.active === 'qwen') state.active = 'off';
    state.generation++;
    state.ready = state.qwenConsent = null;
    if (state.failure === 'check' || state.failure === 'useQwen') state.failure = null;
  }

  function credentialsChanged() {
    state.presence = 'unknown';
    forgetQwen();
  }

  function reconcileKey(presence?: 'known' | 'failed') {
    if (presence) state.presence = presence;
    if (keyStatus() !== 'saved') forgetQwen();
  }

  function close() {
    state.open = false;
    invalidate();
    if (state.active !== 'qwen') forgetQwen();
  }

  function inspect(id: ModelId) {
    if (!state.open || id === state.inspected) return;
    if (activating() || state.confirming) invalidate();
    state.inspected = id;
  }

  function eligible(action: Operation) {
    switch (action) {
      case 'install': return local?.engineAvailable && state.file === 'missing';
      case 'verify': return local?.engineAvailable && state.file === 'unverified';
      case 'useLocal': return local?.engineAvailable && state.file === 'verified' && state.active !== 'onivo';
      case 'stop': return local && state.resident;
      case 'remove': return local && state.file !== 'missing' && state.active !== 'onivo' && !state.resident;
      case 'check': return qwen && keyStatus() === 'saved' && state.ready === null;
      case 'useQwen': return qwen && keyStatus() === 'saved' && state.ready === state.generation
        && state.qwenConsent === state.generation && state.active !== 'qwen';
    }
  }

  async function run(action: Operation) {
    if (busy() || !eligible(action)) return;
    const owner = operation = new AbortController();
    const generation = state.generation;
    const current = () => operation === owner && !locked() && eligible(action)
      && ((action !== 'check' && action !== 'useQwen') || generation === state.generation);
    state.pending = action;
    state.failure = null;
    try {
      switch (action) {
        case 'install':
          state.progress = 0;
          await local!.install(percent => {
            if (current() && percent >= state.progress && percent <= 100) state.progress = Math.floor(percent);
          }, owner.signal);
          if (current()) state.file = 'unverified';
          break;
        case 'verify': {
          const valid = await local!.verify(owner.signal);
          if (current()) {
            if (valid) state.file = 'verified';
            else state.failure = action;
          }
          break;
        }
        case 'useLocal': {
          const engine = await local!.use(owner.signal);
          if (current()) {
            state.active = 'onivo';
            state.resident = engine === 'resident';
          }
          break;
        }
        case 'stop':
          await local!.stop(owner.signal);
          if (current()) state.resident = false;
          break;
        case 'remove':
          await local!.remove(owner.signal);
          if (current()) state.file = 'missing';
          break;
        case 'check': {
          const ready = await qwen!.check(generation, owner.signal);
          if (current()) {
            if (ready) state.ready = generation;
            else state.failure = action;
          }
          break;
        }
        case 'useQwen':
          await qwen!.use(generation, owner.signal);
          if (current()) state.active = 'qwen';
      }
    } catch {
      if (current()) state.failure = action;
    } finally {
      if (operation === owner) {
        operation = undefined;
        state.pending = null;
      }
    }
  }

  return {
    state, simulated: !!simulation, localAvailable: !!local?.engineAvailable, hostedAvailable: !!qwen,
    locked, keyStatus, close, inspect, credentialsChanged, reconcileKey,
    snapshotChanged() { if (recording(ctx)) invalidate(); },
    dispose() { disposed = true; close(); },
    localAction(action: 'install' | 'verify' | 'stop' | 'useLocal') {
      if (state.inspected === 'onivo') return run(action);
    },
    cancel() {
      if (!locked() && (state.pending === 'install' || state.pending === 'verify' || state.confirming)) invalidate();
    },
    remove() {
      if (locked() || operation || state.inspected !== 'onivo' || !eligible('remove')) return;
      if (!state.confirming) { state.confirming = true; return; }
      state.confirming = false;
      return run('remove');
    },
    hostedAction(action: 'check' | 'useQwen') {
      if (state.inspected === 'qwen') return run(action);
    },
    consent() {
      if (!busy() && state.inspected === 'qwen' && keyStatus() === 'saved' && state.ready === state.generation) {
        state.qwenConsent = state.generation;
      }
    },
    revoke() {
      if (!locked() && state.inspected === 'qwen' && state.qwenConsent !== null) forgetQwen();
    },
    turnOff() {
      if (locked()) return;
      if (activating()) invalidate();
      state.active = 'off';
    }
  };
}

export type PolishController = ReturnType<typeof createPolishController>;
