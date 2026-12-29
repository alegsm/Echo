import { operationLabels, type AppleController } from './apple-speech-controller';
import { parakeetQ8, type TranscriptionSource } from '#lib/core/settings.ts';
import { selectionLocked, saveDestination, type ProviderOperation, type Readiness } from './provider-selection';
import type { DashboardContext } from '../context';
import type { EngineStatus, LocalModelClient, ModelCatalog, ModelEnvelope, ModelId, ModelStatus } from '#lib/runtime/desktop/local-model-client.ts';

export type EngineView = { status?: EngineStatus; error?: string };

export type LocalModelView = {
  readonly modelId: ModelId;
  catalog?: ModelCatalog;
  engineAvailable?: boolean;
  stopError?: string;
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

function fileSummary(view: LocalModelView) {
  const status = view.status;
  if (!status || !view.catalog) return view.failure ? 'Status unavailable' : 'Checking model…';
  switch (status.state) {
    case 'installed': return view.engineAvailable ? undefined : 'Engine unavailable';
    case 'downloading': return `Downloading · ${Math.floor(100 * status.downloadedBytes / status.totalBytes)}%`;
    case 'present_unverified': return 'Needs verification';
    case 'invalid': return 'Invalid file';
    case 'discard_required': return 'Needs attention';
    default: return phaseLabels[status.state];
  }
}

export function localSummary(models: LocalModelController[], apple: AppleController) {
  const selected = models.find(model => model.selected());
  if (selected) {
    const problem = fileSummary(selected.view);
    if (problem) return selected.variant + ' · ' + problem;
  }
  let installed = models.filter(model => model.view.status?.state === 'installed').length;
  if (apple.visible()) {
    const { status, readFailed } = apple.view;
    if (status?.operation) return operationLabels[status.operation.phase] + ' · ' + status.operation.locale;
    if (readFailed || (status && status.availability !== 'available')) return 'Apple Speech unavailable';
    if (!status) return 'Checking languages…';
    if (apple.active() && status.locales[apple.savedLocale() ?? ''] !== 'installed') return 'Language unavailable';
    installed += Number(Object.values(status.locales).includes('installed'));
  }
  const pending = models.filter(model => model.view.status?.state === 'downloading');
  if (pending.length > 1) return pending.length + ' downloading';
  const attention = pending[0] ?? models.find(model => model.view.status?.state !== 'missing' && fileSummary(model.view));
  if (attention) return attention.variant + ' · ' + fileSummary(attention.view);
  return installed ? installed + ' installed' : 'None installed';
}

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

export type LocalModelController = ReturnType<typeof createLocalModelController>;

export function createLocalModelSession(
  client: LocalModelClient, ctx: DashboardContext, views: LocalModelView[], engine: EngineView,
  operation: ProviderOperation, tick: () => Promise<void>
) {
  let disposed = false;
  let subscription: Promise<void> | undefined;
  let unlisten: (() => void) | undefined;
  let unlistenEngine: (() => void) | undefined;

  // Concurrent reads (including retries) must share the same pending registration.
  function subscribe() {
    return subscription ??= client.listen(envelope => {
      models.find(model => model.modelId === envelope.modelId)?.apply(envelope);
    }).then(stop => {
      if (disposed) stop();
      else unlisten = stop;
    }).catch(error => {
      subscription = undefined;
      throw error;
    });
  }

  function applyEngine(status: EngineStatus) {
    if (disposed || status.sequence <= (engine.status?.sequence ?? -1)
      || (status.modelId !== null && !models.some(model => model.modelId === status.modelId))) return;
    const previous = engine.status?.modelId;
    engine.status = status;
    engine.error = undefined;
    for (const model of models) {
      model.view.stopError = undefined;
      if (previous === model.modelId) model.preserveStopFocus();
      if (status.state === 'failed' && model.selected()) void model.refresh();
    }
  }

  async function readEngine(subscribe = false) {
    try {
      if (subscribe) {
        const stop = await client.listenEngine(applyEngine);
        if (disposed) return stop();
        unlistenEngine = stop;
      }
      applyEngine(await client.engine());
    } catch {
      if (!disposed && !engine.status) engine.error = 'Engine status unavailable.';
    }
  }

  const shared = { engine, subscribe, applyEngine, readEngine, disposed: () => disposed };
  const models = views.map(view => createLocalModelController(client, ctx, view, operation, tick, shared));

  function mount() {
    for (const model of models) void model.refresh();
    void readEngine(true);
    return () => { disposed = true; unlisten?.(); unlistenEngine?.(); };
  }

  return { models, mount };
}

function createLocalModelController(
  client: LocalModelClient, ctx: DashboardContext, view: LocalModelView, operation: ProviderOperation, tick: () => Promise<void>,
  session: {
    engine: EngineView;
    subscribe: () => Promise<void>;
    applyEngine: (status: EngineStatus) => void;
    readEngine: () => Promise<void>;
    disposed: () => boolean;
  }
) {
  const { modelId } = view;
  const variant = modelId === parakeetQ8 ? 'Q8_0' : 'Q4_K_M';
  const { engine, disposed } = session;
  const selected = () => ctx.settings().transcriptionSource === 'local' && ctx.settings().localModel === modelId;
  // The catalog stays subscribed while the controls are off screen.
  let actions: HTMLElement | undefined;
  let dialog: HTMLDialogElement | undefined;
  function attachActions(node: HTMLElement) {
    actions = node;
    return () => { actions = undefined; view.sourceError = undefined; };
  }
  function attachDialog(node: HTMLDialogElement) {
    dialog = node;
    return () => { dialog = undefined; confirmation = undefined; };
  }
  let sequence = -1;
  let confirmation: string | undefined;

  function preserveStopFocus() {
    if (actions?.querySelector('[data-action="stop"]') === document.activeElement) void restoreFocus();
  }

  async function stopEngine(generation: number) {
    if (disposed() || locked() || view.pending || engine.status?.modelId !== modelId
      || engine.status.state !== 'idle' || engine.status.idleGeneration !== generation) return;
    operation.busy = true;
    view.stopError = undefined;
    try {
      const reply = await client.stop(modelId, generation);
      if (reply.modelId === null || reply.modelId === modelId) session.applyEngine(reply);
    } catch {
      if (disposed()) return;
      await session.readEngine();
      if (!disposed() && engine.status?.modelId === modelId && engine.status.idleGeneration === generation) {
        view.stopError = 'Couldn’t stop Parakeet. Finish dictation and check the engine status.';
      }
    } finally {
      operation.busy = false;
    }
  }

  function canSelectLocal() {
    return view.catalog?.modelId === modelId && view.engineAvailable === true && view.status?.state === 'installed';
  }

  function readiness(): Readiness {
    if (view.engineAvailable === false) return 'unsupported';
    if (canSelectLocal()) return 'ready';
    if (!view.catalog || !view.status) return view.failure ? 'not_ready' : 'checking';
    return ['missing', 'partial', 'discard_required', 'downloading', 'cancelling'].includes(view.status.state) ? 'missing' : 'not_ready';
  }

  function locked() {
    return selectionLocked(ctx, operation);
  }

  function canRemove() {
    return !locked() && !selected()
      && modelActions(view).some(([action]) => action === 'remove');
  }

  async function select(next: TranscriptionSource) {
    const changeModel = next === 'local' && ctx.settings().localModel !== modelId;
    if (disposed() || locked() || view.savingSource) return;
    if (next === 'hosted' ? !selected() : selected() || !canSelectLocal() || view.pending) return;
    const origin = actions;
    const ownedFocus = origin?.contains(document.activeElement);
    view.savingSource = true;
    view.sourceError = undefined;
    const generation = view.status?.generation;
    const error = await saveDestination(ctx, operation,
      { transcriptionSource: next, ...(changeModel && { localModel: modelId }) },
      () => !disposed() && (next !== 'local' || (canSelectLocal() && view.status?.generation === generation)));
    if (disposed()) return;
    view.savingSource = false;
    if (origin !== actions) return;
    view.sourceError = error;
    if (error) void run('read');
    if (ownedFocus) void restoreFocus();
  }

  async function restoreFocus() {
    const origin = actions;
    await tick();
    if (disposed() || !actions || actions !== origin) return;
    if (document.activeElement === document.body || document.activeElement === actions || !document.activeElement?.isConnected) {
      const details = actions.closest('.local-model')?.querySelector<HTMLElement>('summary');
      (actions.querySelector('button') ?? details ?? actions).focus();
    }
  }

  function apply(envelope: ModelEnvelope) {
    if (disposed() || envelope.modelId !== modelId
      || (envelope.catalog !== undefined && envelope.catalog?.modelId !== modelId)
      || envelope.sequence <= sequence) return;
    const ownedFocus = actions?.contains(document.activeElement);
    sequence = envelope.sequence;
    view.status = envelope.status;
    view.engineAvailable = envelope.engineAvailable;
    if (view.catalog) view.failure = undefined;
    if (confirmation && (confirmation !== view.status.generation || !canRemove())) closeDialog();
    if (ownedFocus) void restoreFocus();
  }

  async function read() {
    await session.subscribe();
    if (disposed()) return;
    const snapshot = await client.read(modelId);
    if (disposed()) return;
    if (snapshot.modelId !== modelId || snapshot.catalog?.modelId !== modelId) {
      throw new Error('Unexpected model status');
    }
    // A newer event can arrive first. The catalog is immutable.
    view.catalog = snapshot.catalog;
    apply(snapshot);
  }

  async function run(action: Action, generation?: string) {
    if (disposed() || view.pending) return;
    const initial = sequence;
    const origin = actions;
    const ownedFocus = origin?.contains(document.activeElement);
    view.pending = true;
    view.failure = undefined;
    try {
      if (action === 'read') return await read();
      const status = view.status;
      if (!status) return;
      switch (action) {
        case 'download': case 'verify': apply(await client[action](modelId)); break;
        case 'cancel': if (status.operationId) apply(await client.cancel(modelId, status.operationId)); break;
        case 'discard': apply(await client.discard(modelId, status.generation)); break;
        case 'remove': if (generation === status.generation && canRemove()) apply(await client.remove(modelId, generation)); break;
      }
    } catch {
      if (disposed() || (sequence !== initial && view.catalog)) return;
      if (action !== 'read') {
        try { await read(); } catch { /* Report only the safe message below. */ }
      }
      if (!disposed() && action === 'remove' && view.status?.generation === generation) {
        view.failure = 'Couldn’t remove Parakeet. Finish dictation or dismiss its retry, then try again.';
      } else if (!disposed() && (sequence === initial || !view.catalog)) {
        view.failure = 'Echo couldn’t update the model status. Try again.';
      }
    } finally {
      if (!disposed()) {
        view.pending = false;
        if (ownedFocus && origin === actions) void restoreFocus();
      }
    }
  }

  function choose(action: Action) {
    if (disposed() || locked() || view.pending || confirmation || !modelActions(view).some(([next]) => next === action)) return;
    if (action === 'remove' && (!canRemove() || !dialog)) return;
    if (action !== 'remove') return void run(action);
    confirmation = view.status?.generation;
    dialog?.showModal();
    dialog?.querySelector('button')?.focus();
  }

  function closeDialog(remove = false) {
    const observed = confirmation;
    if (!observed) return;
    confirmation = undefined;
    dialog?.close();
    if (document.activeElement === document.body || dialog?.contains(document.activeElement)) {
      actions?.querySelector<HTMLButtonElement>('[data-action="remove"]')?.focus();
    }
    if (remove && observed) void run('remove', observed);
    void restoreFocus();
  }

  function dialogKey(event: KeyboardEvent) {
    if (!dialog) return;
    if (event.key === 'Escape') {
      event.preventDefault();
      closeDialog();
    } else if (event.key === 'Tab') {
      const buttons = [...dialog.querySelectorAll('button')];
      const index = buttons.findIndex((item) => item === document.activeElement);
      event.preventDefault();
      buttons[(index + (event.shiftKey ? -1 : 1) + buttons.length) % buttons.length]?.focus();
    }
  }

  return { modelId, variant, view, engine, selected, apply, refresh: () => run('read'), preserveStopFocus,
    stopEngine, attachActions, attachDialog, locked, canRemove, choose, closeDialog, dialogKey, select, canSelectLocal, readiness };
}
