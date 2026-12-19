import type { PolishClient, PolishEnvelope, PolishError } from '#lib/runtime/desktop/polish-client.ts';
import type { DashboardContext } from '../context';
import { models, type ModelId } from './polish-catalog';
import { keySaved } from './provider-controller';
import { recording } from './provider-selection';

export type PolishTestCapabilities = {
  onivo: PolishClient;
  qwen?: {
    check(generation: number, signal: AbortSignal): Promise<boolean>;
    use(generation: number, signal: AbortSignal): Promise<void>;
  };
};

type HostedAction = 'check' | 'useQwen';
export type LocalAction = Exclude<keyof PolishClient, 'read' | 'listen'>;
type PolishState = {
  inspected: ModelId;
  sample: { count: string; input: string; output: string };
  status: PolishEnvelope | null;
  reading: boolean;
  localPending: LocalAction | null;
  localError: PolishError | 'unreachable' | null;
  confirming: Pick<PolishEnvelope, 'generation' | 'sequence'> | null;
  pending: HostedAction | null;
  failure: HostedAction | null;
  presence: 'unknown' | 'known' | 'failed';
  generation: number;
  ready: number | null;
  qwenConsent: number | null;
  qwenSelected: boolean;
};

export function initialPolishState(): PolishState {
  return {
    inspected: 'off', sample: { count: '1000', input: '300', output: '100' },
    status: null, reading: false, localPending: null, localError: null, confirming: null,
    pending: null, failure: null, presence: 'unknown', generation: 0, ready: null,
    qwenConsent: null, qwenSelected: false
  };
}

const messages = {
  unsupported_platform: 'The ONIVO engine is unavailable here. It requires a Mac with Apple silicon.',
  import_missing: 'Import files are missing. Add both items, then choose Set up.',
  invalid_files: 'Verification failed. Check your imports and recheck the installation. If it still fails, see Import files and storage.',
  installation_changed: 'The installation changed. Recheck it. If it still fails, see Import files and storage.',
  io_failed: 'Echo couldn’t access the files. Check free space and permissions, then recheck.',
  start_failed: 'ONIVO couldn’t start. Choose Use ONIVO to retry.',
  engine_lost: 'ONIVO stopped unexpectedly. Choose Use ONIVO to restart.',
  busy: 'Echo is busy. Wait for dictation or other work to finish, then try again.',
  stale_generation: 'ONIVO status changed. Recheck before trying again.',
  invalid_request: 'Echo couldn’t complete the request. Recheck and try again.',
  unreachable: 'ONIVO status is unavailable. Retry the connection.'
} satisfies Record<PolishError | 'unreachable', string>;

const groq = 'groq-whisper-turbo';
export function createPolishController(ctx: DashboardContext, state: PolishState,
  visible: () => boolean, local: PolishClient, qwen?: PolishTestCapabilities['qwen']) {
  let disposed = false;
  let unlisten: (() => void) | undefined;
  let operation: AbortController | undefined;
  let mutation = 0;
  const locked = () => disposed || !visible() || recording(ctx);
  const error = () => state.localError ?? state.status?.errorCode;

  function selection() {
    if (state.qwenSelected) return 'qwen';
    if (state.localError === 'unreachable' || !state.status) return null;
    return state.status.selected ? 'onivo' : 'off';
  }

  function summary() {
    const selected = selection();
    if (!selected) return state.localError === 'unreachable' && !state.reading ? 'Unavailable' : 'Checking…';
    const status = state.status;
    const session = selected === 'qwen' ? `On · ${models.qwen.name}` : 'Off';
    const progress = (message: string) => selected === 'onivo' ? message : `${session} · ${message}`;
    switch (status?.state) {
      case 'starting': return progress('Starting ONIVO…');
      case 'stopping': return progress('Stopping ONIVO…');
      case 'removing': return progress('Removing ONIVO…');
      case 'setting_up': return progress(status.progress === 100
        ? 'Verifying ONIVO · 100%' : `Setting up ONIVO · ${status.progress ?? 0}%`);
      case 'active': return `On · ${models.onivo.name}`;
      case 'unavailable': return `${session} · ONIVO unavailable`;
      default: return selected === 'onivo' ? 'ONIVO stopped · Selected' : session;
    }
  }

  function accept(next: PolishEnvelope) {
    if (disposed || (state.status && next.sequence <= state.status.sequence)) return;
    // A start event unlocks Cancel before the command reply. Progress must not unlock a second Cancel.
    if (state.localPending !== 'cancel' || next.operationId !== state.status?.operationId
      || next.state === 'stopping') state.localPending = null;
    state.status = next;
    state.confirming = null;
    state.localError = null;
    if (next.selected) state.qwenSelected = false;
  }

  async function refresh() {
    if (disposed || state.reading) return;
    state.reading = true;
    state.confirming = null;
    const sequence = state.status?.sequence;
    const request = mutation;
    const current = () => !disposed && request === mutation && sequence === state.status?.sequence;
    try {
      if (!unlisten) {
        const release = await local.listen(accept);
        if (disposed) return release();
        unlisten = release;
      }
      const next = await local.read();
      if (current() && sequence === next.sequence) state.localError = null;
      accept(next);
    } catch {
      if (current()) state.localError = 'unreachable';
    } finally {
      if (!disposed) state.reading = false;
    }
  }

  function eligible(action: LocalAction) {
    const status = state.status;
    if (!status || status.state === 'unavailable' || state.localError === 'unreachable'
      || error() === 'stale_generation' || error() === 'unsupported_platform') return false;
    if (action === 'cancel') return !!status.operationId && (status.state === 'setting_up' || status.state === 'starting');
    if (status.operationId || status.state === 'stopping' || status.state === 'removing'
      || status.state === 'starting' || status.state === 'setting_up') return false;
    if (action === 'off') return status.selected;
    if (action === 'stop') return status.state === 'active';
    if (status.state === 'active' || error() === 'installation_changed' || error() === 'invalid_files') return false;
    if (action === 'setup') return !status.installed;
    return status.installed && (action === 'use' || !status.selected);
  }

  function localBusy() {
    return locked() || !!state.localPending || (state.reading && !eligible('cancel'));
  }

  async function localAction(action: LocalAction, proof: string | undefined) {
    const status = state.status;
    if (!status || proof !== (action === 'cancel' ? status.operationId : status.generation)
      || localBusy() || !eligible(action)) return;
    if (state.inspected !== 'onivo' && !(action === 'off' && state.inspected === 'off')) return;
    if (action === 'remove') {
      if (state.confirming?.generation !== status.generation || state.confirming.sequence !== status.sequence) return;
    } else if (state.confirming) return;
    state.confirming = null;
    const request = ++mutation;
    state.localPending = action;
    state.localError = null;
    try {
      accept(await local[action](proof));
    } catch (reason) {
      if (!disposed && state.status?.sequence === status.sequence) {
        state.localError = typeof reason === 'string' && Object.hasOwn(messages, reason)
          ? reason as PolishError : 'unreachable';
      }
    } finally {
      if (!disposed && request === mutation) state.localPending = null;
    }
  }

  function keyStatus() {
    if (state.presence !== 'known') return state.presence;
    if (!keySaved(ctx, groq) || ctx.settings().providerKeySaved?.[groq] === false) return 'missing';
    return ctx.settings().providerKeyStatuses?.[groq] === 'invalid' ? 'invalid' : 'saved';
  }

  function invalidateHosted() {
    if (state.pending === 'useQwen') state.ready = null;
    const previous = operation;
    operation = undefined;
    state.pending = null;
    previous?.abort();
  }

  function forgetQwen() {
    invalidateHosted();
    state.qwenSelected = false;
    state.generation++;
    state.ready = state.qwenConsent = null;
    state.failure = null;
  }

  function leave() {
    state.confirming = null;
    invalidateHosted();
    if (state.qwenConsent === null) state.ready = null;
    state.failure = null;
  }

  async function hostedAction(action: HostedAction) {
    if (!qwen || locked() || operation || state.inspected !== 'qwen' || keyStatus() !== 'saved') return;
    const generation = state.generation;
    if (action === 'check' && state.ready !== null) return;
    if (action === 'useQwen' && (state.ready !== generation || state.qwenConsent !== generation
      || state.qwenSelected || state.status?.selected)) return;
    const owner = operation = new AbortController();
    const current = () => operation === owner && !locked() && generation === state.generation && keyStatus() === 'saved';
    state.pending = action;
    state.failure = null;
    try {
      if (action === 'check') {
        const ready = await qwen.check(generation, owner.signal);
        if (current()) {
          if (ready) state.ready = generation;
          else state.failure = action;
        }
      } else {
        await qwen.use(generation, owner.signal);
        if (current() && !state.status?.selected) state.qwenSelected = true;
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
    state, hostedAvailable: !!qwen, locked, keyStatus, leave, selection, summary, refresh,
    eligible, localBusy, localAction, hostedAction,
    message() {
      const code = error();
      return code ? messages[code] : null;
    },
    inspect(id: ModelId) {
      if (!visible() || id === state.inspected) return;
      if (state.pending === 'useQwen') invalidateHosted();
      state.confirming = null;
      state.inspected = id;
    },
    credentialsChanged() {
      state.presence = 'unknown';
      forgetQwen();
    },
    reconcileKey(presence?: 'known' | 'failed') {
      if (presence) state.presence = presence;
      if (keyStatus() !== 'saved') forgetQwen();
    },
    snapshotChanged() {
      if (recording(ctx)) {
        state.confirming = null;
        invalidateHosted();
      }
    },
    dispose() {
      disposed = true;
      leave();
      unlisten?.();
    },
    requestRemoval(generation: string | undefined) {
      if (state.inspected !== 'onivo' || localBusy() || !eligible('remove')
        || !state.status || generation !== state.status.generation) return;
      state.confirming = { generation, sequence: state.status.sequence };
    },
    consent() {
      if (!locked() && !operation && state.inspected === 'qwen' && keyStatus() === 'saved' && state.ready === state.generation) {
        state.qwenConsent = state.generation;
      }
    },
    revoke() {
      if (!locked() && state.inspected === 'qwen' && state.qwenConsent !== null) forgetQwen();
    },
    turnOffQwen() {
      if (!locked() && (state.inspected === 'off' || state.inspected === 'qwen')) state.qwenSelected = false;
    }
  };
}

export type PolishController = ReturnType<typeof createPolishController>;
