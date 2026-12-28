import {
  MalformedStatus, type LocalModelId, type PolishClient, type PolishEnvelope, type PolishError, type PolishRow
} from '#lib/runtime/desktop/polish-client.ts';
import type { DashboardContext } from '../context';
import { models, type ModelId } from './polish-catalog';
import type { KeyController } from './key-controller';
import { createHostedController, initialHostedState } from './hosted-polish-controller';
import { createCorrectionController, initialEditor } from './correction-controller';
import { recording } from './provider-selection';

export type LocalAction = 'download' | 'use' | 'stop' | 'off' | 'remove' | 'cancel';
export type PolishState = {
  editor: ReturnType<typeof initialEditor>;
  inspected: ModelId;
  sample: { count: string; input: string; output: string };
  status: PolishEnvelope | null;
  reading: boolean;
  localPending: LocalAction | null;
  localError: { target: ModelId; code: PolishError } | 'unreachable' | null;
  confirming: { id: LocalModelId; generation: string; sequence: number } | null;
  hosted: ReturnType<typeof initialHostedState>;
};

export function initialPolishState(): PolishState {
  return {
    editor: initialEditor(), inspected: 'off', sample: { count: '1000', input: '300', output: '100' },
    status: null, reading: false, localPending: null, localError: null, confirming: null,
    hosted: initialHostedState()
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
  unreachable: 'Local AI Correction status is unavailable. Retry the connection.'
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

export function createPolishController(ctx: DashboardContext, state: PolishState,
  visible: () => boolean, local: PolishClient, keys: KeyController) {
  let disposed = false;
  let unlisten: (() => void) | undefined;
  let mutation = 0;
  /** The highest sequence of any status that came, malformed ones included. An older status is never used. */
  let floor = 0;
  /** A malformed status had no sequence. Only a read that began after it and reaches the floor can say what is newer. */
  let unordered = false;
  /** Counts what a read that is already under way cannot settle. */
  let doubts = 0;
  const locked = () => disposed || !visible() || recording(ctx);
  const inspectedLocal = () => state.inspected === 'onivo' || state.inspected === 's1' ? state.inspected : null;

  const strength = createCorrectionController(ctx, state, local, visible, locked, accept, distrust, refreshStatus,
    () => hosted.busy());
  const hosted = createHostedController(ctx, state, keys, local, locked, visible, accept, distrust, refresh,
    strength.canActivate);

  function error() {
    if (state.localError === 'unreachable') return state.localError;
    if (state.localError?.target === state.inspected) return state.localError.code;
    const id = inspectedLocal();
    return id ? state.status?.models[id].errorCode : null;
  }

  function selection() {
    if (state.localError === 'unreachable' || !state.status) return null;
    if (state.status.hosted?.active) return state.status.hosted.modelId;
    return state.status.selectedModelId ?? 'off';
  }

  function summary() {
    const selected = selection();
    if (!selected) return state.localError === 'unreachable' && !state.reading ? 'Unavailable' : 'Checking…';
    const status = state.status;
    const session = selected === 'off' ? 'Off'
      : (selected !== 'onivo' && selected !== 's1') || selected === status?.activeModelId ? `On · ${models[selected].name}`
      : `${shortName(selected)} stopped · Selected`;
    const id = status?.operationModelId;
    if (!id || state.localError === 'unreachable') return session;
    const phase = phases[status.models[id].state];
    const work = `${phase} ${shortName(id)}…`;
    return selected === id ? work : `${session} · ${work}`;
  }

  function accept(next: PolishEnvelope) {
    if (disposed || next.sequence < floor || (state.status && next.sequence <= state.status.sequence)) return;
    floor = next.sequence;
    if (unordered) {
      // It may be older than the malformed status, so a new read has to reach it.
      doubts++;
      if (!state.reading) void refreshStatus();
      return;
    }
    // A start event unlocks Cancel before the command reply. Progress must not unlock a second Cancel.
    if (state.localPending !== 'cancel' || next.operationId !== state.status?.operationId
      || next.operationModelId !== state.status?.operationModelId
      || !next.operationModelId || next.models[next.operationModelId].state === 'stopping') state.localPending = null;
    const changed = next.generation !== state.status?.generation;
    state.status = next;
    state.confirming = null;
    state.localError = null;
    hosted.statusChanged();
    if (changed && !state.reading) void strength.read();
  }

  /**
   * Something changed and this status cannot say what. Until a valid one reaches it, nothing may be allowed.
   * Answers whether it is news. Reading again is up to the caller, so a malformed read cannot repeat itself.
   */
  function distrust({ sequence }: Pick<MalformedStatus, 'sequence'>) {
    if (disposed || (sequence !== null && state.status && sequence <= state.status.sequence)) return false;
    if (sequence === null) unordered = true;
    else floor = Math.max(floor, sequence);
    doubts++;
    state.localError = 'unreachable';
    withdraw();
    return true;
  }

  function doubt(status: MalformedStatus) {
    if (distrust(status)) void refreshStatus();
  }

  /** Discards every step that waits for the user's next press. */
  function withdraw() {
    state.confirming = null;
    state.editor.confirmation = null;
    hosted.reset();
  }

  async function refresh() {
    if (disposed || !visible()) return;
    const status = refreshStatus();
    void keys.refresh();
    await status;
  }

  async function refreshStatus() {
    if (disposed || !visible() || state.reading) return;
    state.reading = true;
    state.confirming = null;
    const sequence = state.status?.sequence;
    const request = mutation;
    let doubted = doubts;
    const current = () => !disposed && request === mutation && doubted === doubts && sequence === state.status?.sequence;
    try {
      if (!unlisten) {
        const release = await local.listen(accept, doubt);
        if (disposed) return release();
        unlisten = release;
      }
      const next = await local.read();
      const isKnown = next.sequence >= floor;
      if (doubted === doubts && isKnown) unordered = false;
      if (current() && next.sequence === sequence && isKnown) state.localError = null;
      accept(next);
    } catch (error) {
      if (current()) state.localError = 'unreachable';
      // Its own answer asks for no other read. Whatever else came meanwhile does.
      if (error instanceof MalformedStatus && distrust(error)) doubted++;
    } finally {
      if (!disposed) {
        state.reading = false;
        if (state.localError !== 'unreachable') void strength.read();
        else if (doubted !== doubts) void refreshStatus();
      }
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
    return locked() || (hosted.busy() && !eligible('cancel')) || !!state.localPending || (state.reading && !eligible('cancel'));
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
      if (reason instanceof MalformedStatus) doubt(reason);
      // What went wrong here cannot settle a status that came into doubt meanwhile.
      if (!disposed && request === mutation && state.status?.sequence === status.sequence && error() !== 'unreachable') {
        state.localError = typeof reason === 'string' && Object.hasOwn(messages, reason)
          ? { target, code: reason as PolishError } : 'unreachable';
      }
    } finally {
      if (!disposed && request === mutation) state.localPending = null;
    }
  }

  function leave() {
    strength.leave();
    state.confirming = null;
    hosted.reset();
  }

  return {
    state, hosted, strength, locked, leave, selection, summary, refresh,
    retryStrength: refreshStatus,
    eligible, localBusy, localAction, proof, inspectedLocal, error,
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
      hosted.reset();
      keys.leave();
      state.confirming = null;
      state.inspected = id;
      return strength.preview();
    },
    credentialsChanged() {
      hosted.reset();
      if (visible()) void refresh();
    },
    reconcileKey: hosted.reconcileKey,
    snapshotChanged() {
      if (recording(ctx)) withdraw();
    },
    /** The dashboard is hidden. A key draft stays in its input, and nothing the user allowed does. */
    hide: withdraw,
    dispose() {
      disposed = true;
      strength.dispose();
      hosted.dispose();
      unlisten?.();
    },
    requestRemoval(rendered: Rendered) {
      const id = inspectedLocal();
      if (!id || !state.status || state.confirming || !currentControl('remove', rendered)) return false;
      state.confirming = { id, generation: state.status.models[id].generation, sequence: state.status.sequence };
      return true;
    }
  };
}

export type PolishController = ReturnType<typeof createPolishController>;
