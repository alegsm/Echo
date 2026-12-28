import { companyName, keyAccount, needsHostedModel, providerOptions, type KeyProvider, type ProviderId } from '#lib/core/settings.ts';
import type { EchoRuntime, EchoSnapshot, ProviderKeySearchOutcome } from '#lib/core/types.ts';
import type { HostedModelId } from '#lib/runtime/desktop/polish-client.ts';
import type {
  CredentialEntry, CredentialSnapshot, GroqComparison, GroqItem, ProviderCredentialsClient
} from '#lib/runtime/desktop/provider-credentials-client.ts';
import type { DashboardContext } from '../context';
import { credentialStoreName, desktopPlatform } from './permissions-controller';
import { hostedNotices, hostedProviders, models } from './polish-catalog';
import { keySaved } from './provider-controller';
import { chooseAnotherModel, operationFor, recording, selectionLocked, type ProviderOperation } from './provider-selection';

/** The model a key editor was opened for. The key belongs to the model's company. */
export type KeyUse = { kind: 'speech'; id: ProviderId } | { kind: 'correction'; id: HostedModelId };
export type KeyControl = 'key' | 'check' | 'find' | 'compare';
/** The open editor. Its draft stays in its own input and never reaches shared state. */
type Editor = { use: KeyUse; draft: () => string; clear: () => void; focus: (control: KeyControl) => void };
export type KeyQuestion =
  /** With a `generation`, Echo has just found the key this question is about. */
  | { kind: 'save' | 'replace' | 'remove'; generation?: string }
  | { kind: 'compare' }
  | ({ kind: 'choose' } & GroqComparison);
type Work = 'save' | 'remove' | 'find' | 'check' | 'compare' | 'choose' | 'inspect';
type Result = { message: string; tone?: 'success' | 'error' };
type Outcome = Partial<Result> & { focus?: KeyControl; ask?: KeyQuestion };
export type KeyState = {
  operation: ProviderOperation;
  snapshot: CredentialSnapshot | null;
  reading: boolean;
  unavailable: boolean;
  dialog: KeyQuestion | null;
  pending: { kind: Work; provider: KeyProvider } | null;
  cancelling: string | null;
  result: Result | null;
};

export function initialKeyState(): KeyState {
  return {
    operation: { busy: false }, snapshot: null, reading: false, unavailable: false,
    dialog: null, pending: null, cancelling: null, result: null
  };
}

export const keyStates = {
  loading: 'Checking…', missing: 'Missing', unchecked: 'Saved · unchecked',
  valid: 'Valid', invalid: 'Invalid', unavailable: 'Unavailable'
} as const;
export const accessStates = { unchecked: 'Unchecked', confirmed: 'Confirmed', denied: 'Denied' } as const;
export const groqItems = { speech: 'Transcription', legacy: 'AI Correction' } as const satisfies Record<GroqItem, string>;
/** The items the user can choose after each comparison. Equal keys keep the Transcription one. */
export const groqChoices = {
  different: ['speech', 'legacy'], equal: ['speech'], speech: ['speech'], legacy: ['legacy'], none: []
} as const satisfies Record<GroqComparison['outcome'], GroqItem[]>;

const phases = { checking: 'Checking', committing: 'Updating', verifying: 'Verifying', cancelling: 'Cancelling' };
const chooseFirst = 'Choose a model before you check a key.';
const compareFailed = 'Echo couldn’t compare the Groq keys. Check access and try again.';
const checkFailed = 'Key check failed. Try again.';
const keyRejected = 'Key unavailable or rejected. Update it and try again.';
const cancelled: Outcome = { message: 'Cancelled. The key didn’t change.' };
const failed = (message: string, focus?: KeyControl): Outcome => ({ message, tone: 'error', focus });

/** The longest key Rust accepts is 4,096 UTF-8 bytes. */
export function draftFit(value: string) {
  const bytes = new TextEncoder().encode(value.trim()).length;
  return bytes === 0 ? 'empty' : bytes > 4096 ? 'long' : 'valid';
}

export function trapDialogFocus(event: KeyboardEvent) {
  if (event.key !== 'Tab') return;
  const dialog = event.currentTarget as HTMLDialogElement;
  const controls = [...dialog.querySelectorAll<HTMLButtonElement>('button:not(:disabled)')];
  const index = controls.indexOf(dialog.ownerDocument.activeElement as HTMLButtonElement);
  const next = (index + (event.shiftKey ? -1 : 1) + controls.length) % controls.length;
  event.preventDefault();
  controls[next]?.focus();
}

export function keyCompany(use: KeyUse): KeyProvider {
  return use.kind === 'correction' ? hostedProviders[use.id]
    : providerOptions.find(({ id }) => id === use.id)!.company;
}

type KeyContext = Pick<DashboardContext, 'settings' | 'providerKeyPresence' | 'refreshProviderKeyPresence' | 'updateSettings'>
  & Partial<Pick<DashboardContext, 'presenceStatus' | 'permissions' | 'settingsRevision' | 'openModels' | 'deleteRetiredKey'>> & {
  runtime: () => Pick<EchoRuntime, 'findProviderApiKey' | 'probeProviderKey'> | undefined;
  snapshot: () => Pick<EchoSnapshot, 'state'>;
};

/**
 * One controller for every key editor. Rust owns the keys. This side asks, shows what Rust
 * answers and stops a request whose editor, key or question is no longer current.
 * `permitted` says whether AI Correction has a permission that uses the provider's key.
 */
export function createKeyController(ctx: KeyContext, state: KeyState, client: ProviderCredentialsClient,
  permitted: (provider: KeyProvider) => boolean = () => false) {
  state.operation = operationFor(ctx, state.operation);
  let editor: Editor | undefined;
  /** Changes when the draft or the question ends, so that nothing asked before it is written. */
  let turn = 0;
  let disposed = false;
  /** Each new row of the key that `inspect` is reading, and whether an inspection had just begun. */
  let renewals: { generation?: string; began: boolean }[] = [];
  let unlisten: (() => void) | undefined;

  const entry = (provider: KeyProvider) => state.snapshot?.entries.find(row => row.provider === provider);
  const store = () => credentialStoreName(desktopPlatform(ctx.permissions?.()));
  const readFailed = (name: string) => `Echo couldn’t read the ${name} key. Check access to ${store()} and try again.`;
  const busy = () => !!state.pending || !!state.snapshot?.operation;
  const locked = () => disposed || selectionLocked(ctx, state.operation) || busy();

  function speechModel(provider: KeyProvider) {
    return providerOptions.find(({ company }) => company === provider)?.id;
  }

  /** The key's company also has a Transcription model, so the key has two uses and two answers. */
  const shared = (use: KeyUse) => !!speechModel(keyCompany(use));

  function saved(use: KeyUse) {
    const provider = keyCompany(use);
    const row = entry(provider);
    if (row?.presence === 'missing') return false;
    const model = speechModel(provider);
    return model ? keySaved(ctx, model) : row?.saved === true;
  }

  /** AI Correction may use a Groq key only after the user has chosen one of the two items. */
  function chosen(use: KeyUse) {
    return use.kind === 'speech' || keyCompany(use) !== 'groq' || !!state.snapshot?.groqItem;
  }

  function keyState(use: KeyUse): keyof typeof keyStates {
    const provider = keyCompany(use);
    const row = entry(provider);
    if (row?.presence === 'unavailable' || row?.presence === 'invalid') return row.presence;
    const model = speechModel(provider);
    if (model) {
      const markers = ctx.presenceStatus?.();
      if (markers === 'failed') return 'unavailable';
      if (saved(use)) return ctx.settings().providerKeyStatuses?.[keyAccount(model)] ?? 'unchecked';
      return markers === 'loading' ? markers : 'missing';
    }
    if (!row) return state.unavailable ? 'unavailable' : 'loading';
    if (row.saved === null) return 'unavailable';
    if (!saved(use)) return 'missing';
    // AI Correction is the only use of this key, so its check answers for the key itself.
    return row.access === 'unchecked' ? row.access : row.access === 'confirmed' ? 'valid' : 'invalid';
  }

  /** Transcription's own check is the only one that can clear a key the provider refused there. */
  function refusedForSpeech(use: KeyUse) {
    const model = speechModel(keyCompany(use));
    return !!model && ctx.settings().providerKeyStatuses?.[keyAccount(model)] === 'invalid';
  }

  const access = (use: KeyUse) => entry(keyCompany(use))?.access ?? 'unchecked';
  const removable = (use: KeyUse) => saved(use) || entry(keyCompany(use))?.presence === 'invalid';

  function close() {
    if (!state.dialog) return;
    state.dialog = null;
    state.operation.busy = false;
  }

  function interrupt() {
    turn++;
    editor?.clear();
    close();
  }

  function accept(next: CredentialSnapshot) {
    if (disposed || (state.snapshot && next.sequence <= state.snapshot.sequence)) return;
    const provider = editor && keyCompany(editor.use);
    const before = provider && entry(provider);
    const inspected = state.pending?.kind === 'inspect' ? entry(state.pending.provider) : undefined;
    state.snapshot = next;
    if (inspected && inspected.generation !== entry(inspected.provider)?.generation) {
      renewals.push({
        generation: entry(inspected.provider)?.generation,
        began: next.operation?.action === 'inspect' && next.operation.provider === inspected.provider
      });
    }
    state.unavailable = false;
    if (next.operation?.operationId !== state.cancelling) state.cancelling = null;
    // Echo's own operation renews the row. Any other change makes the draft and question stale.
    if (!state.pending && before && before.generation !== entry(before.provider)?.generation) interrupt();
    if (state.dialog?.kind === 'choose' && state.dialog.generation !== next.comparison?.generation) close();
  }

  /** Subscribes first, so no change is missed, and reads saved metadata only. */
  async function refresh() {
    if (disposed || state.reading) return;
    const sequence = state.snapshot?.sequence;
    state.reading = true;
    try {
      if (!unlisten) {
        const release = await client.listen(accept);
        if (disposed) return release();
        unlisten = release;
      }
      const next = await client.read();
      if (next.sequence === state.snapshot?.sequence) state.unavailable = false;
      accept(next);
    } catch {
      if (sequence === state.snapshot?.sequence) state.unavailable = true;
    } finally {
      state.reading = false;
    }
  }

  /** Sends one key command. A refused one is read again, because the refusal means the row is old. */
  async function send(command: Promise<CredentialSnapshot>) {
    try {
      const reply = await command;
      accept(reply);
      return reply;
    } catch (error) {
      void refresh();
      return typeof error === 'string' ? error : 'io_failed';
    }
  }

  /** Reads the key once from the OS store. Every change to a key needs a current inspection. */
  async function inspectRow(provider: KeyProvider, known = entry(provider)): Promise<CredentialEntry | Outcome> {
    const name = companyName(provider);
    if (!known) await refresh();
    const row = known ?? entry(provider);
    if (!row) return failed(readFailed(name));
    const reply = await send(client.inspect(row));
    const code = typeof reply === 'string' ? reply : reply.errorCode;
    if (code === 'cancelled') return cancelled;
    if (code === 'busy') return failed('Echo is busy. Wait for dictation or other work to finish, then try again.');
    const next = typeof reply !== 'string' && reply.entries.find(item => item.provider === provider);
    if (code || !next || next.generation === row.generation || next.generation !== entry(provider)?.generation
      || !['saved', 'missing', 'invalid'].includes(next.presence)) return failed(readFailed(name));
    return next;
  }

  /** Rust ends a permission when an operation begins, so cancelling the operation cannot keep it. */
  async function tellEnded<T extends CredentialEntry | Outcome>(provider: KeyProvider, work: () => Promise<T>) {
    const before = permitted(provider);
    const outcome = await work();
    return 'message' in outcome && outcome.message === cancelled.message && before && !permitted(provider)
      ? { ...outcome, message: `${cancelled.message} AI Correction permission for ${companyName(provider)} ended.` }
      : outcome;
  }

  /** Runs one operation at a time and gives its result to the editor that asked, if it is still open. */
  async function run(kind: Work, provider: KeyProvider, work: () => Promise<Outcome>) {
    const view = editor;
    state.dialog = null;
    state.result = null;
    state.pending = { kind, provider };
    state.operation.busy = true;
    let outcome: Outcome = {};
    try {
      outcome = await tellEnded(provider, work);
    } finally {
      state.pending = null;
      state.operation.busy = false;
    }
    if (disposed || !view || view !== editor) return;
    const { message, tone, ask } = outcome;
    if (ask && !recording(ctx)) {
      state.dialog = ask;
      state.operation.busy = true;
      return;
    }
    if (message !== undefined) state.result = { message, tone };
    if (outcome.focus && !locked()) view.focus(outcome.focus);
  }

  const reload = () => ctx.refreshProviderKeyPresence().catch(() => undefined);

  async function change(question: 'save' | 'replace' | 'remove', generation: string | undefined, view: Editor): Promise<Outcome> {
    const provider = keyCompany(view.use);
    const name = companyName(provider);
    const started = turn;
    const known = entry(provider);
    const row = generation && known?.generation === generation ? known : await inspectRow(provider);
    if (!('presence' in row)) return { ...row, focus: 'key' };
    if (started !== turn) return cancelled;
    if (question === 'remove') {
      const reply = row.presence === 'missing' ? null : await send(client.remove(row));
      await reload();
      const code = typeof reply === 'string' ? reply : reply?.errorCode;
      if (code === 'cancelled') return cancelled;
      if (code === 'unconfirmed') {
        return failed(`Echo couldn’t confirm deletion of your ${name} key. Check your system credential store.`, 'key');
      }
      if (code) return failed('Key could not be removed. Try again.', 'key');
      return { message: `${name} key removed.`, tone: 'success', focus: 'key' };
    }
    if (question === 'save' && row.presence !== 'missing') return { ask: { kind: 'replace', generation: row.generation } };
    if (draftFit(view.draft()) !== 'valid') return cancelled;
    // The key leaves the input with this one request and is kept nowhere else.
    const command = client.save(row, view.draft().trim(), row.presence === 'missing' ? 'create' : 'replace');
    view.clear();
    const reply = await send(command);
    await reload();
    if (typeof reply !== 'string') {
      if (reply.errorCode === 'cancelled') return cancelled;
      const next = reply.entries.find(item => item.provider === provider);
      if (!reply.errorCode && next?.presence === 'saved' && next.generation !== row.generation) {
        return { message: `${name} key saved. Select Check key to test it.`, tone: 'success', focus: 'check' };
      }
    }
    return failed(`Echo couldn’t confirm the new ${name} key. The saved key may have changed. Paste your key and save it again.`, 'key');
  }

  function searched(outcome: ProviderKeySearchOutcome | 'failed', name: string): Outcome {
    switch (outcome) {
      case 'found': return { message: `Found your saved ${name} key. Select Check key to test it.`, tone: 'success' };
      case 'not_found': return { message: `No saved ${name} key in ${store()}. Paste your key and select Save key.` };
      case 'invalid': return failed(`The saved ${name} key in ${store()} can't be used. Paste your key and select Save key.`);
      case 'unavailable': return failed(store() === 'Credential Manager'
        ? 'Credential Manager could not be read. Try again.'
        : store() === 'system keyring'
          ? 'The system keyring could not be read. Make sure GNOME Keyring or KWallet is running and unlocked, then try again.'
          : 'Keychain access was denied or unavailable. Select Find saved key again and choose Allow.');
      case 'already_saved': return { message: '' };
      case 'save_failed': return failed('Key found, but Echo could not save that. Try again.');
      default: return failed('Saved key search failed. Try again.');
    }
  }

  async function search(provider: KeyProvider): Promise<Outcome> {
    const name = companyName(provider);
    const model = speechModel(provider);
    if (!model) {
      const row = await inspectRow(provider);
      if (!('presence' in row)) return row;
      return searched(row.presence === 'saved' ? 'found' : row.presence === 'missing' ? 'not_found' : 'invalid', name);
    }
    let outcome: ProviderKeySearchOutcome | 'failed' = 'failed';
    try {
      outcome = await ctx.runtime()?.findProviderApiKey(model) ?? outcome;
    } catch { /* Any rejection means no result exists; it never claims a key was found. */ }
    // The marker is already committed after `found`; follow-up failures cannot change that result.
    if (outcome === 'found' || outcome === 'already_saved' || outcome === 'failed') await reload();
    return searched(outcome, name);
  }

  function works(): Outcome {
    const time = new Date().toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
    return { message: `Key works, checked at ${time}`, tone: 'success' };
  }

  async function checkSpeech(id: ProviderId): Promise<Outcome> {
    try {
      const runtime = ctx.runtime();
      if (!runtime) return failed(checkFailed);
      // Rust records what the provider answered before it returns.
      await runtime.probeProviderKey({ providerId: id });
      return works();
    } catch (error) {
      const code = error && typeof error === 'object' && 'code' in error ? String(error.code) : '';
      return failed(['missing_provider_key', 'credential_unavailable', 'provider_credential_rejected'].includes(code)
        ? keyRejected : checkFailed + (code === 'provider_failed' ? ` ${chooseAnotherModel}` : ''));
    } finally {
      await reload();
    }
  }

  async function checkCorrection(id: HostedModelId): Promise<Outcome> {
    const provider = hostedProviders[id];
    const row = entry(provider);
    if (!row) return failed(checkFailed);
    const reply = await send(client.check(row, id));
    await reload();
    const code = typeof reply === 'string' ? reply : reply.errorCode;
    if (code === 'cancelled') return cancelled;
    if (code === 'missing_key') return failed(keyRejected);
    if (code === 'check_limited') return failed(hostedNotices[id].limited);
    const answer = !code && typeof reply !== 'string' && reply.entries.find(item => item.provider === provider)?.access;
    if (answer === 'denied') return failed(`${companyName(provider)} refused this key for ${models[id].name}.`);
    return answer === 'confirmed' ? works() : failed(checkFailed);
  }

  async function compareGroq(): Promise<Outcome> {
    const row = entry('groq');
    const reply = row ? await send(client.compare(row)) : 'io_failed';
    if (typeof reply !== 'string') {
      if (reply.errorCode === 'cancelled') return { ...cancelled, focus: 'compare' };
      const current = state.snapshot?.comparison;
      if (!reply.errorCode && reply.comparison && reply.comparison.generation === current?.generation) {
        return { ask: { kind: 'choose', ...reply.comparison } };
      }
    }
    return failed(compareFailed, 'compare');
  }

  async function chooseGroq(generation: string, item: GroqItem, first: boolean, use: KeyUse): Promise<Outcome> {
    const reply = await send(client.choose(generation, item));
    await reload();
    const code = typeof reply === 'string' ? reply : reply.errorCode;
    if (code === 'cancelled') return { ...cancelled, focus: 'compare' };
    // `unconfirmed` means the choice was saved and something after it failed.
    if (code && code !== 'unconfirmed') return failed(compareFailed, 'compare');
    if (first) return { focus: 'key' };
    const message = `Transcription and AI Correction now use the Groq key from ${groqItems[item]}.`;
    if (code) return failed(`${message} Echo couldn’t save the key’s status. Select Check key to test it.`, 'check');
    return { message, tone: 'success', focus: saved(use) ? 'check' : 'key' };
  }

  function ask(question: KeyQuestion) {
    if (!editor || locked()) return;
    state.dialog = question;
    state.operation.busy = true;
  }

  return {
    state, entry, shared, saved, chosen, keyState, refusedForSpeech, access, removable, busy, locked, accept, refresh,
    /** The last result. Choosing a model answers the request to choose one. */
    result(): Result | undefined {
      if (state.result?.message === chooseFirst && !needsHostedModel(ctx.settings())) return;
      return state.result ?? undefined;
    },
    progress() {
      const { pending } = state;
      const operation = state.snapshot?.operation;
      const provider = operation?.provider ?? pending?.provider;
      if (!provider) return '';
      const name = companyName(provider);
      if (operation?.phase === 'cancelling') return `Cancelling ${name} key…`;
      if (pending?.kind === 'find') return `Looking in ${store()}`;
      if ((operation?.action ?? pending?.kind) === 'check') return `Checking key with ${name}`;
      if ((operation?.action ?? pending?.kind) === 'compare') return 'Comparing Groq keys…';
      return `${phases[operation?.phase ?? 'checking']} ${name} key…`;
    },
    /** Opens one editor. The returned function closes it and forgets its draft, question and result. */
    register(next: Editor) {
      if (editor) interrupt();
      editor = next;
      state.result = null;
      return () => {
        next.clear();
        if (editor !== next) return;
        interrupt();
        editor = undefined;
        state.result = null;
      };
    },
    requestSave() {
      if (editor && draftFit(editor.draft()) === 'valid') ask({ kind: removable(editor.use) ? 'replace' : 'save' });
    },
    requestRemove() {
      if (editor && removable(editor.use)) ask({ kind: 'remove' });
    },
    requestCompare() { ask({ kind: 'compare' }); },
    async dismiss() {
      const question = state.dialog;
      if (!question) return;
      close();
      editor?.focus(question.kind === 'compare' || question.kind === 'choose' ? 'compare' : 'key');
    },
    /** Answers the open question. `item` names the chosen Groq key. */
    async confirm(item?: GroqItem) {
      const question = state.dialog;
      const view = editor;
      if (!question || !view) return;
      if (recording(ctx)) return interrupt();
      if (question.kind === 'compare') return run('compare', 'groq', compareGroq);
      if (question.kind !== 'choose') {
        const { kind, generation } = question;
        return run(kind === 'remove' ? kind : 'save', keyCompany(view.use), () => change(kind, generation, view));
      }
      const first = question.outcome === 'none';
      if (first && state.snapshot?.groqItem) {
        // The earlier choice stays. A new key goes to the item it names.
        close();
        return view.focus('key');
      }
      const choice = first ? 'speech' : item;
      if (choice) return run('choose', 'groq', () => chooseGroq(question.generation, choice, first, view.use));
    },
    /** Reads the OS store only on this explicit request; the key itself never reaches the dashboard. */
    async find() {
      if (!editor || locked() || saved(editor.use)) return;
      const { use } = editor;
      await run('find', keyCompany(use), async () => {
        const outcome = await search(keyCompany(use));
        return { ...outcome, focus: saved(use) ? 'check' : 'find' };
      });
    },
    /** Sends exactly one request, and only for a key that is saved. */
    async check() {
      if (!editor || locked()) return;
      const { use, draft } = editor;
      const refusal = use.kind === 'speech' && needsHostedModel(ctx.settings()) ? chooseFirst
        : draft().trim() ? 'Save the key you pasted or clear it before you check.'
        : !saved(use) ? 'Save a key or choose Find saved key before you check it.' : '';
      if (refusal) {
        state.result = { message: refusal, tone: 'error' };
        return;
      }
      await run('check', keyCompany(use), async () => ({
        ...await (use.kind === 'speech' ? checkSpeech(use.id) : checkCorrection(use.id)), focus: 'check'
      }));
    },
    /** Reads the key of `row` for permission to use it. Answers with its new row, or with what went wrong. */
    async inspect(row: CredentialEntry) {
      if (locked()) return;
      const { provider } = row;
      state.pending = { kind: 'inspect', provider };
      state.operation.busy = true;
      renewals = [];
      try {
        const found = await tellEnded(provider, () => inspectRow(provider, row));
        if (!('presence' in found)) return found.message;
        // Rust renews the row once when the inspection begins and once when it ends. Any other change is not its own.
        const [first, ...more] = renewals.filter(({ generation }) => generation !== found.generation);
        return more.length || first?.began === false ? readFailed(companyName(provider)) : found;
      } finally {
        state.pending = null;
        state.operation.busy = false;
      }
    },
    async cancel(operationId?: string) {
      const operation = state.snapshot?.operation;
      if (!operationId || operation?.operationId !== operationId || operation.phase !== 'checking' || state.cancelling) return;
      state.cancelling = operationId;
      const reply = await send(client.cancel(operationId));
      if (state.cancelling === operationId) state.cancelling = null;
      if (typeof reply === 'string' && editor) {
        state.result = { message: 'Couldn’t cancel. Wait for the key operation to finish.', tone: 'error' };
      }
    },
    /** Leaving a page or a model ends its draft and question before the page is drawn again. */
    leave: interrupt,
    snapshotChanged() {
      if (recording(ctx)) interrupt();
    },
    dispose() {
      interrupt();
      disposed = true;
      unlisten?.();
    }
  };
}

export type KeyController = ReturnType<typeof createKeyController>;
