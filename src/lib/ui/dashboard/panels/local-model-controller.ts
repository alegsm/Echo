import type { TranscriptionSource } from '#lib/core/settings.ts';
import type { DashboardContext } from '../context';
import type { LocalModelClient, ModelCatalog, ModelEnvelope, ModelStatus } from '#lib/runtime/desktop/local-model-client.ts';

export type LocalModelView = {
  catalog?: ModelCatalog;
  engineAvailable?: boolean;
  savingSource: boolean;
  sourceError?: string;
  status?: ModelStatus;
  pending: boolean;
  failure?: string;
};

export const phaseLabels: Record<ModelStatus['state'], string> = {
  missing: 'Not installed',
  partial: 'Download interrupted',
  discard_required: 'Discard the unusable partial download to continue',
  downloading: 'Downloading',
  verifying: 'Verifying',
  cancelling: 'Cancelling download',
  present_unverified: 'Installed file needs verification',
  installed: 'Installed and verified',
  invalid: 'Invalid model file. Remove it to download again.',
  unavailable: 'Model storage unavailable'
};

export function modelError(status?: ModelStatus) {
  switch (status?.error) {
    case null: case undefined: return;
    case 'space': return 'Free up disk space and try again.';
    case 'filesystem': return 'Check disk space and file permissions, then try again.';
    case 'unsafe_path': return 'Echo can’t use a link or an unexpected file in model storage. Check the models folder.';
    case 'conflict': return 'The files changed. Check the current state before trying again.';
    case 'checksum': return status.state === 'invalid' ? 'The file failed verification.' : 'The download failed verification. Try again.';
    case 'protocol': case 'redirect': case 'overflow': return 'Echo rejected an unexpected download response. Try again later.';
    case 'worker': return 'Echo couldn’t finish this operation. Try again.';
    default: return 'Download interrupted. Check your connection and try again.';
  }
}

type Action = 'download' | 'verify' | 'cancel' | 'discard' | 'remove' | 'read';
type Choice = [Action, string];

export function modelActions(view: LocalModelView): Choice[] {
  if (!view.catalog || !view.status) return view.failure ? [['read', 'Retry']] : [];
  const { state, operationId, downloadedBytes, totalBytes, error } = view.status;
  switch (state) {
    case 'missing': return [['download', error ? 'Retry' : 'Download']];
    case 'partial': return [
      downloadedBytes === totalBytes ? ['verify', 'Verify'] : ['download', downloadedBytes ? 'Resume' : 'Retry'],
      ['discard', 'Discard']
    ];
    case 'discard_required': return [['discard', 'Discard']];
    case 'downloading': case 'verifying': return operationId ? [['cancel', 'Cancel download']] : [];
    case 'cancelling': return [];
    case 'present_unverified': return [['verify', 'Verify'], ['remove', 'Remove']];
    case 'installed': case 'invalid': return [['remove', 'Remove']];
    case 'unavailable': return [['read', 'Retry']];
  }
}

type Effects = {
  dialog(): HTMLDialogElement;
  actions(): HTMLElement;
  tick(): Promise<void>;
};

export function createLocalModelController(
  client: LocalModelClient, ctx: Pick<DashboardContext, 'settings' | 'updateSettings'>, view: LocalModelView, effects: Effects
) {
  let disposed = false;
  let sequence = -1;
  let confirmation: string | undefined;
  let unlisten: (() => void) | undefined;

  function canSelectLocal() {
    return view.engineAvailable === true && view.status?.state === 'installed';
  }

  async function select(next: TranscriptionSource) {
    if (disposed || view.savingSource || next === ctx.settings().transcriptionSource
      || (next === 'local' && !canSelectLocal())) return;
    view.savingSource = true;
    view.sourceError = undefined;
    try {
      const committed = await ctx.updateSettings({ transcriptionSource: next });
      if (!disposed && committed.transcriptionSource !== next) view.sourceError = 'Settings changed. Check the selected source.';
    } catch {
      if (disposed) return;
      view.sourceError = 'Echo couldn’t confirm the change. Check the selected source and try again.';
      void run('read');
    } finally {
      if (!disposed) view.savingSource = false;
    }
  }

  async function restoreFocus() {
    await effects.tick();
    if (disposed) return;
    const actions = effects.actions();
    if (document.activeElement === document.body || document.activeElement === actions || !document.activeElement?.isConnected) {
      (actions.querySelector('button') ?? actions).focus();
    }
  }

  function apply(envelope: ModelEnvelope) {
    if (disposed || envelope.sequence <= sequence) return;
    const ownedFocus = effects.actions().contains(document.activeElement);
    sequence = envelope.sequence;
    view.status = envelope.status;
    view.engineAvailable = envelope.engineAvailable;
    if (view.catalog) view.failure = undefined;
    if (confirmation && confirmation !== view.status.generation) closeDialog();
    if (ownedFocus) void restoreFocus();
  }

  async function read() {
    if (!unlisten) {
      const stop = await client.listen(apply);
      if (disposed) return stop();
      unlisten = stop;
    }
    const snapshot = await client.read();
    if (disposed) return;
    // A newer event can arrive first. The catalog is immutable.
    view.catalog = snapshot.catalog;
    apply(snapshot);
  }

  async function run(action: Action, generation?: string) {
    if (disposed || view.pending) return;
    const initial = sequence;
    const ownedFocus = effects.actions().contains(document.activeElement);
    view.pending = true;
    view.failure = undefined;
    try {
      if (action === 'read') return await read();
      const status = view.status;
      if (!status) return;
      switch (action) {
        case 'download': case 'verify': apply(await client[action]()); break;
        case 'cancel': if (status.operationId) apply(await client.cancel(status.operationId)); break;
        case 'discard': apply(await client.discard(status.generation)); break;
        case 'remove': if (generation === status.generation) apply(await client.remove(generation)); break;
      }
    } catch {
      if (disposed || (sequence !== initial && view.catalog)) return;
      if (action !== 'read') {
        try { await read(); } catch { /* Report only the safe message below. */ }
      }
      if (!disposed && (sequence === initial || !view.catalog)) {
        view.failure = 'Echo couldn’t update the model status. Try again.';
      }
    } finally {
      if (!disposed) {
        view.pending = false;
        if (ownedFocus) void restoreFocus();
      }
    }
  }

  function choose(action: Action) {
    if (view.pending || confirmation) return;
    if (action !== 'remove') return void run(action);
    confirmation = view.status?.generation;
    const dialog = effects.dialog();
    dialog.showModal();
    dialog.querySelector('button')?.focus();
  }

  function closeDialog(remove = false) {
    const observed = confirmation;
    confirmation = undefined;
    effects.dialog().close();
    effects.actions().querySelector<HTMLButtonElement>('[data-action="remove"]')?.focus();
    if (remove && observed) void run('remove', observed);
    void restoreFocus();
  }

  function dialogKey(event: KeyboardEvent) {
    if (event.key === 'Escape') {
      event.preventDefault();
      closeDialog();
    } else if (event.key === 'Tab') {
      const buttons = [...effects.dialog().querySelectorAll('button')];
      const index = buttons.findIndex((item) => item === document.activeElement);
      event.preventDefault();
      buttons[(index + (event.shiftKey ? -1 : 1) + buttons.length) % buttons.length]?.focus();
    }
  }

  function mount() {
    void run('read');
    return () => { disposed = true; unlisten?.(); };
  }

  return { mount, choose, closeDialog, dialogKey, select, canSelectLocal };
}
