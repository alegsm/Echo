import type { LocalModelId, PolishClient, PolishEnvelope, PolishError, PolishRow } from '#lib/runtime/desktop/polish-client.ts';
import type { DashboardContext } from '../context';
import { models, type ModelId } from './polish-catalog';
import { keySaved } from './provider-controller';
import { recording } from './provider-selection';

export type PolishTestCapabilities = {
  local: PolishClient;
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
  localError: { target: ModelId; code: PolishError } | 'unreachable' | null;
  confirming: { id: LocalModelId; generation: string; sequence: number } | null;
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
  unsupported_platform: 'The local engine is unavailable here. It requires a Mac with Apple silicon.',
  import_missing: 'Model files are missing. Download the model again.',
  invalid_files: 'Verification failed. Recheck the installation before using this model.',
  installation_changed: 'The installation changed. Recheck the files before using this model.',
  io_failed: 'Echo couldn’t access the files. Check free space and permissions, then recheck.',
  network_failed: 'Download interrupted. Check your connection and try again.',
  insufficient_space: 'There isn’t enough free space. Check the storage requirements and try again.',
  download_invalid: 'Download verification failed. Try the download again.',
  start_failed: 'The model couldn’t start. Choose Use to retry.',
  engine_lost: 'The engine stopped unexpectedly. Choose Use to restart.',
  busy: 'Echo is busy. Wait for dictation or other work to finish, then try again.',
  stale_generation: 'Model status changed. Recheck before trying again.',
  invalid_request: 'Echo couldn’t complete the request. Recheck and try again.',
  unreachable: 'Local Polish status is unavailable. Retry the connection.'
} satisfies Record<PolishError | 'unreachable', string>;

const phases: Partial<Record<PolishRow['state'], string>> = {
  downloading: 'Downloading', verifying: 'Verifying', setting_up: 'Installing',
  starting: 'Starting', stopping: 'Stopping', removing: 'Removing'
};
const shortName = (id: LocalModelId) => id === 'onivo' ? 'ONIVO' : 'S1-mini';
const installedBytes = (row: PolishRow) => row.modelBytes + row.runtimeBytes;
export const megabytes = (bytes: number) => (bytes / 1_000_000).toFixed(1) + ' MB';

function storage(status: PolishEnvelope, id: LocalModelId) {
  const row = status.models[id];
  const other = status.models[id === 'onivo' ? 's1' : 'onivo'];
  const resume = row.totalBytes > 0 && !row.installed;
  const total = row.totalBytes || row.modelBytes + (other.installed ? 0 : status.archiveBytes);
  const remaining = Math.max(0, total - row.downloadedBytes);
  const size = installedBytes(row);
  return {
    resume, remaining,
    installed: Math.round(size / 1_000_000) + ' MB',
    combined: ((size + installedBytes(other)) / 1_000_000_000).toFixed(2) + ' GB',
    label: !resume ? `Download · ~${megabytes(total)}`
      : remaining ? `Resume · ${megabytes(remaining)} left` : 'Resume verification'
  };
}

type Rendered = { inspected?: string; proof?: string; sequence?: string };

const groq = 'groq-whisper-turbo';
export function createPolishController(ctx: DashboardContext, state: PolishState,
  visible: () => boolean, local: PolishClient, qwen?: PolishTestCapabilities['qwen']) {
  let disposed = false;
  let unlisten: (() => void) | undefined;
  let operation: AbortController | undefined;
  let mutation = 0;
  const locked = () => disposed || !visible() || recording(ctx);
  const inspectedLocal = () => state.inspected === 'onivo' || state.inspected === 's1' ? state.inspected : null;

  function error() {
    if (state.localError === 'unreachable') return state.localError;
    if (state.localError?.target === state.inspected) return state.localError.code;
    const id = inspectedLocal();
    return id ? state.status?.models[id].errorCode : null;
  }

  function selection() {
    if (state.qwenSelected) return 'qwen';
    if (state.localError === 'unreachable' || !state.status) return null;
    return state.status.selectedModelId ?? 'off';
  }

  function summary() {
    const selected = selection();
    if (!selected) return state.localError === 'unreachable' && !state.reading ? 'Unavailable' : 'Checking…';
    const status = state.status;
    const session = selected === 'off' ? 'Off'
      : selected === 'qwen' || selected === status?.activeModelId ? `On · ${models[selected].name}`
      : `${shortName(selected)} stopped · Selected`;
    const id = status?.operationModelId;
    if (!id || state.localError === 'unreachable') return session;
    const phase = phases[status.models[id].state];
    const work = `${phase} ${shortName(id)}…`;
    return selected === id ? work : `${session} · ${work}`;
  }

  function accept(next: PolishEnvelope) {
    if (disposed || (state.status && next.sequence <= state.status.sequence)) return;
    // A start event unlocks Cancel before the command reply. Progress must not unlock a second Cancel.
    if (state.localPending !== 'cancel' || next.operationId !== state.status?.operationId
      || next.operationModelId !== state.status?.operationModelId
      || !next.operationModelId || next.models[next.operationModelId].state === 'stopping') state.localPending = null;
    state.status = next;
    state.confirming = null;
    state.localError = null;
    if (next.selectedModelId) state.qwenSelected = false;
  }

  async function refresh() {
    if (disposed || !visible() || state.reading) return;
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
    const code = error();
    if (!status || code === 'unreachable' || code === 'stale_generation' || code === 'unsupported_platform') return false;
    const id = inspectedLocal();
    if (action === 'off') return !status.operationId && !!status.selectedModelId
      && (state.inspected === 'off' || id === status.selectedModelId);
    if (!id) return false;
    const row = status.models[id];
    if (action === 'cancel') return !!status.operationId && status.operationModelId === id
      && ['downloading', 'verifying', 'setting_up', 'starting'].includes(row.state);
    if (status.operationId || phases[row.state] || row.state === 'unavailable') return false;
    if (action === 'stop') return status.activeModelId === id;
    if (code === 'installation_changed' || code === 'invalid_files' || status.activeModelId === id) return false;
    if (action === 'download') return !row.installed;
    if (action === 'remove') return status.selectedModelId !== id && (row.installed || row.totalBytes > 0);
    return row.installed && !status.activeModelId;
  }

  function localBusy() {
    return locked() || !!state.localPending || (state.reading && !eligible('cancel'));
  }

  function proof(action: LocalAction) {
    const status = state.status;
    const id = inspectedLocal();
    return action === 'cancel' ? status?.operationId : action === 'off' ? status?.generation
      : id ? status?.models[id].generation : undefined;
  }

  function currentControl(action: LocalAction, rendered: Rendered) {
    return !!rendered.proof && rendered.inspected === state.inspected && rendered.proof === proof(action)
      && (action !== 'remove' || rendered.sequence === String(state.status?.sequence))
      && eligible(action) && !localBusy();
  }

  async function localAction(action: LocalAction, rendered: Rendered) {
    const status = state.status;
    const id = inspectedLocal();
    const token = rendered.proof;
    if (!status || !token || !currentControl(action, rendered) || (!id && action !== 'off')) return;
    if (action === 'remove') {
      const confirm = state.confirming;
      if (!confirm || confirm.id !== id || confirm.generation !== token || confirm.sequence !== status.sequence) return;
    } else if (state.confirming) return;
    state.confirming = null;
    const target = state.inspected;
    const request = ++mutation;
    state.localPending = action;
    state.localError = null;
    try {
      accept(await (action === 'off' || action === 'cancel' ? local[action](token) : local[action](id!, token)));
    } catch (reason) {
      if (!disposed && request === mutation && state.status?.sequence === status.sequence) {
        state.localError = typeof reason === 'string' && Object.hasOwn(messages, reason)
          ? { target, code: reason as PolishError } : 'unreachable';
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
      || state.qwenSelected || state.status?.selectedModelId)) return;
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
        if (current() && !state.status?.selectedModelId) state.qwenSelected = true;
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
    eligible, localBusy, localAction, hostedAction, proof, inspectedLocal, error,
    storage() {
      const id = inspectedLocal();
      return id && state.status ? storage(state.status, id) : null;
    },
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
    requestRemoval(rendered: Rendered) {
      const id = inspectedLocal();
      if (!id || !state.status || state.confirming || !currentControl('remove', rendered)) return false;
      state.confirming = { id, generation: state.status.models[id].generation, sequence: state.status.sequence };
      return true;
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
