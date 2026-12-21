import type { PolishClient, PolishEnvelope } from '#lib/runtime/desktop/polish-client.ts';
import type {
  CredentialEntry, CredentialSnapshot, KeySource, PolishCredentialsClient, PolishProvider
} from '#lib/runtime/desktop/polish-credentials-client.ts';
import type { DashboardContext } from '../context';
import { hostedId, hostedProviders, speechKeys } from './polish-catalog';
import type { PolishState } from './polish-controller';
import { keySaved } from './provider-controller';

type Step = 'choose' | 'warn' | 'create' | 'manage' | 'replace' | 'delete' | 'consent' | 'use';
type KeyAction = NonNullable<CredentialSnapshot['operation']>['action'];
type HostedState = {
  snapshot: CredentialSnapshot | null;
  reading: boolean;
  unavailable: boolean;
  speech: 'unknown' | 'known' | 'failed';
  pending: KeyAction | 'use' | null;
  cancelling: string | null;
  stopping: string | null;
  stopError: boolean;
  uncertain: PolishProvider | null;
  step: Step;
  revision: number;
  source: KeySource | null;
  inspection: string | null;
  error: string | null;
  message: string | null;
};

export function initialHostedState(): HostedState {
  return {
    snapshot: null, reading: false, unavailable: false, speech: 'unknown',
    pending: null, cancelling: null, stopping: null, stopError: false, uncertain: null,
    step: 'choose', revision: 0, source: null, inspection: null, error: null, message: null
  };
}

export function validDraft(value: string) {
  const trimmed = value.trim();
  return trimmed.length > 0 && new TextEncoder().encode(trimmed).length <= 4096;
}

export function createHostedController(ctx: DashboardContext, page: PolishState,
  client: PolishCredentialsClient, models: PolishClient, locked: () => boolean, visible: () => boolean,
  acceptStatus: (status: PolishEnvelope) => void, refresh: () => void, canActivate: () => boolean) {
  const state = page.hosted;
  let release: (() => void) | undefined;
  let disposed = false;
  let lifetime = 0;
  let clearDraft: (() => void) | undefined;

  function provider() {
    const id = hostedId(page.inspected);
    return id && hostedProviders[id];
  }

  function entry(source = state.source) {
    return state.snapshot?.entries.find(e => e.provider === provider() && e.source === source);
  }

  function speechHint(id: PolishProvider) {
    if (id === 'anthropic' || state.speech !== 'known') return state.speech;
    const speech = speechKeys[id];
    if (!keySaved(ctx, speech) || ctx.settings().providerKeySaved?.[speech] === false) return 'missing';
    return ctx.settings().providerKeyStatuses?.[speech] === 'invalid' ? 'invalid' : 'saved';
  }

  function transition(step: Step) {
    clearDraft?.();
    state.revision++;
    state.step = step;
    state.message = state.error = null;
  }

  function reset() {
    lifetime++;
    transition('choose');
    state.inspection = state.source = null;
  }

  function speechChanged(presence?: HostedState['speech']) {
    if (presence) state.speech = presence;
    const id = provider();
    if (id && state.source === 'transcription' && speechHint(id) !== 'saved') reset();
  }

  function statusChanged() {
    state.stopError = false;
    // Starting inspection itself can revoke the old grant before its reply.
    if (state.step === 'use' || state.step === 'warn' || (state.inspection &&
      (page.status?.operationId || page.status?.hosted?.credentialGeneration === state.inspection))) reset();
  }

  function accept(next: CredentialSnapshot) {
    if (disposed || (state.snapshot && next.sequence <= state.snapshot.sequence)) return;
    const before = entry();
    state.snapshot = next;
    state.unavailable = false;
    if (next.operation?.operationId !== state.cancelling) state.cancelling = null;
    if (!state.pending && (next.operation || before?.generation !== entry()?.generation)) reset();
  }

  async function read() {
    if (disposed || state.reading) return;
    const sequence = state.snapshot?.sequence;
    state.reading = true;
    try {
      if (!release) {
        const unsubscribe = await client.listen(accept);
        if (disposed) return unsubscribe();
        release = unsubscribe;
      }
      const next = await client.read();
      if (!disposed && next.sequence === state.snapshot?.sequence) state.unavailable = false;
      accept(next);
    } catch {
      if (!disposed && sequence === state.snapshot?.sequence) {
        state.unavailable = true;
        reset();
      }
    } finally {
      if (!disposed) state.reading = false;
    }
  }

  const busy = () => !!state.pending || !!state.snapshot?.operation;
  const blocked = () => locked() || busy() || state.reading || state.unavailable || !page.status
    || page.localError === 'unreachable' || page.reading || !!page.localPending || !!page.status.operationId || !!state.stopping;
  // The DOM carries the proof from render time, even before Svelte flushes a newer snapshot.
  const proof = () => [page.inspected, state.revision, page.status?.generation, state.snapshot?.sequence,
    ['manage', 'consent', 'use'].includes(state.step) ? page.editor.version : ''].join('/');
  const current = (token?: string) => token === proof() && !blocked();

  function inspect(source: KeySource, token?: string) {
    const row = entry(source);
    if (!current(token) || !row || (source === 'transcription' && speechHint(row.provider) !== 'saved')) return;
    const matching = page.status?.hosted?.credentialGeneration === row.generation;
    if (matching && (state.step !== 'warn' || state.source !== source)) {
      reset();
      state.source = source;
      transition('warn');
      return;
    }
    void run(row, 'inspect');
  }

  function failure(action: KeyAction, code?: string | null) {
    reset();
    state.error = code === 'cancelled' ? 'Cancelled. Inspect the key again to continue.'
      : action === 'inspect' ? 'Couldn’t inspect the key. Check access to your OS key store and try again.'
      : 'Couldn’t verify the change. The OS store may have changed. Check access and key size, then inspect again.';
  }

  async function run(row: CredentialEntry, action: KeyAction, draft = '') {
    reset();
    const owner = lifetime;
    state.source = row.source;
    state.pending = action;
    if (action !== 'inspect') state.uncertain = row.provider;
    const sequence = state.snapshot!.sequence;
    try {
      const result = action === 'inspect' ? client.inspect(row) : action === 'delete' ? client.remove(row)
        : client.save(row, draft, action);
      draft = '';
      const next = await result;
      accept(next);
      if (disposed || owner !== lifetime || locked()) return;
      const observed = entry();
      if (next.sequence !== state.snapshot?.sequence || next.sequence <= sequence || next.operation
        || next.errorCode !== null || !observed || observed.generation === row.generation
        || (action !== 'inspect' && observed.presence !== (action === 'delete' ? 'missing' : 'saved'))) {
        return failure(action, next.errorCode);
      }
      if (state.uncertain === row.provider && row.source === 'dedicated') state.uncertain = null;
      if (action === 'delete') {
        reset();
        state.message = 'AI Correction key deleted.';
      } else if (action !== 'inspect') {
        transition('consent');
        state.message = 'AI Correction key saved and verified.';
      } else if (observed.source === 'transcription') {
        if (observed.presence === 'saved') transition('consent');
        else {
          reset();
          state.error = 'Transcription key unavailable. Check the key in Transcription or add a separate AI Correction key.';
        }
      } else if (['saved', 'invalid', 'missing'].includes(observed.presence)) {
        state.inspection = observed.generation;
        transition(observed.presence === 'missing' ? 'create' : 'manage');
      } else failure(action);
    } catch {
      if (!disposed && owner === lifetime) {
        failure(action);
        refresh();
      }
    } finally {
      if (!disposed) state.pending = null;
    }
  }

  function edit(step: 'replace' | 'delete', token?: string) {
    const row = entry();
    if (current(token) && state.step === 'manage' && row?.generation === state.inspection) transition(step);
  }

  function submit(token: string | undefined, draft = '') {
    const row = entry();
    const step = state.step;
    if (!current(token) || !row || row.source !== 'dedicated' || row.generation !== state.inspection) return;
    if (step === 'delete') void run(row, step);
    else if ((step === 'create' || step === 'replace') && validDraft(draft)) void run(row, step, draft.trim());
  }

  function cancelEdit(token?: string) {
    if (!current(token)) return;
    if (state.step === 'replace' || state.step === 'delete' || (state.step === 'use' && state.inspection)) {
      transition('manage');
    } else if (state.step === 'use') transition('consent');
    else reset();
  }

  async function cancel(operationId?: string, token?: string) {
    const op = state.snapshot?.operation;
    if (token !== proof() || !op || op.phase !== 'checking' || op.operationId !== operationId || state.cancelling || locked()) return;
    state.cancelling = operationId;
    try {
      accept(await client.cancel(operationId));
    } catch {
      if (!disposed && state.snapshot?.operation?.operationId === operationId) {
        state.error = 'Couldn’t cancel. Wait for the key operation to finish.';
        void read();
      }
    } finally {
      if (!disposed && state.cancelling === operationId) state.cancelling = null;
    }
  }

  async function activate(token?: string) {
    const model = hostedId(page.inspected);
    const row = entry();
    const status = page.status;
    if (!current(token) || !canActivate() || !model || !status || status.activeModelId || row?.presence !== 'saved'
      || (row.source === 'transcription' && speechHint(row.provider) !== 'saved')) return;
    if (state.step === 'consent' || state.step === 'manage') return transition('use');
    if (state.step !== 'use') return;
    reset();
    const owner = lifetime;
    state.pending = 'use';
    try {
      const next = await models.useHosted(model, row.provider, row.source, status.generation, row.generation);
      acceptStatus(next);
    } catch {
      if (!disposed && owner === lifetime && page.status?.generation === status.generation) {
        state.error = 'Couldn’t activate AI Correction. Check the key and model status, then allow access again.';
        refresh();
      }
    } finally {
      if (!disposed) state.pending = null;
    }
  }

  async function stop(action: 'off' | 'revoke', generation?: string, grantId?: string) {
    const grant = page.status?.hosted;
    if (disposed || !visible() || state.stopping || !grant || grant.grantId !== grantId
      || !generation || generation !== page.status?.generation || (action === 'off' && !grant.active)) return;
    state.stopping = grantId;
    state.stopError = false;
    try {
      acceptStatus(await (action === 'off' ? models.off(generation) : models.revoke(generation, grantId)));
    } catch {
      if (!disposed && page.status?.hosted?.grantId === grantId) {
        state.stopError = true;
        refresh();
      }
    } finally {
      if (!disposed) state.stopping = null;
    }
  }

  return {
    state, entry, speechHint, busy, blocked, proof, inspect, edit, submit, cancelEdit, cancel, activate, stop,
    reset, read, statusChanged, speechChanged,
    registerDraft(clear: () => void) {
      clearDraft = clear;
      return () => {
        clear();
        if (clearDraft === clear) clearDraft = undefined;
      };
    },
    dispose() {
      disposed = true;
      reset();
      release?.();
    }
  };
}
