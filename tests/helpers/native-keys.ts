import { keyAccount, providerOptions, type EchoSettings, type ProviderId, type ProviderKeyStatus } from '../../src/lib/core/settings';
import type {
  CredentialEntry, CredentialSnapshot, GroqItem, KeyProvider
} from '../../src/lib/runtime/desktop/provider-credentials-client';

/** A credential item by its owner. Groq has one for Transcription and one AI Correction made. */
export type Item = KeyProvider | 'polish-groq';
type Phase = NonNullable<CredentialSnapshot['operation']>['phase'];
type Row = Omit<CredentialEntry, 'provider' | 'saved'> & { inspected: boolean };

export const companies = ['groq', 'openai', 'elevenlabs', 'deepgram', 'anthropic'] as const satisfies KeyProvider[];
export const speechModels = {
  groq: 'groq-whisper-turbo', openai: 'openai-gpt-4o-mini-transcribe',
  elevenlabs: 'elevenlabs-scribe-v3', deepgram: 'deepgram-nova-3'
} as const satisfies Partial<Record<KeyProvider, ProviderId>>;
const owner = (id: ProviderId) => companies.find(company => company !== 'anthropic' && speechModels[company] === id)!;

export function keyUuid(sequence: number, prefix = '9') {
  return `00000000-0000-4000-8000-${prefix}${String(sequence).padStart(11, '0')}`;
}

/**
 * The native key commands over a store in memory, with the rules the dashboard depends on: every
 * change needs a current inspection, settings commit before the key notice, and only a check
 * sends a request. `commit` saves settings the way the harness does.
 */
export function nativeKeys({ items = {}, item = null, settings, commit, emit, endPermission }: {
  items?: Partial<Record<Item, string>>;
  item?: GroqItem | null;
  settings: () => EchoSettings;
  commit: (patch: Partial<EchoSettings>) => void;
  emit: (event: string, payload: unknown) => void;
  /** The native side ends a correction permission when an operation begins, before it can be cancelled. */
  endPermission?: (company: KeyProvider) => void;
}) {
  const store = new Map(Object.entries(items) as [Item, string][]);
  const reads: Item[] = [];
  const writes: string[] = [];
  const requests: string[] = [];
  const faults = new Map<string, string>();
  const lateFaults = new Map<string, string>();
  const gates = new Map<string, { entered: () => void; wait: Promise<void> }>();
  let correctionAllowed = true;
  let speechError: string | undefined;
  let anthropicSaved = false;
  let sequence = 0, generations = 0, operations = 0;
  let error: string | null = null;
  let operation: CredentialSnapshot['operation'] = null;
  let comparison: (NonNullable<CredentialSnapshot['comparison']> & { found: string }) | null = null;
  const fresh = (presence: Row['presence'] = 'unknown', inspected = false): Row =>
    ({ presence, generation: keyUuid(++generations), access: 'unchecked', inspected });
  const rows = Object.fromEntries(companies.map(company => [company, fresh()])) as Record<KeyProvider, Row>;

  const address = (company: KeyProvider): Item => company === 'groq' && item === 'legacy' ? 'polish-groq' : company;
  function saved(company: KeyProvider) {
    return company === 'anthropic' ? anthropicSaved
      : settings().providerKeySaved?.[keyAccount(speechModels[company])] === true;
  }
  function snapshot(): CredentialSnapshot {
    return structuredClone({
      sequence, groqItem: item, operation, errorCode: error,
      comparison: comparison && { generation: comparison.generation, outcome: comparison.outcome },
      entries: companies.map(provider => {
        const { presence, generation, access } = rows[provider];
        return { provider, presence, generation, access, saved: saved(provider) };
      })
    });
  }
  function publish() {
    sequence++;
    emit('echo-provider-credentials', snapshot());
  }
  function read(from: Item) {
    reads.push(from);
    return store.get(from);
  }
  /** Rust commits the marker and the status with the key operation that changed them. */
  function mark(company: KeyProvider, present: boolean, status: ProviderKeyStatus = 'unchecked') {
    if (company === 'anthropic') {
      anthropicSaved = present;
      return commit({});
    }
    const account = keyAccount(speechModels[company]);
    commit({ providerKeySaved: { ...settings().providerKeySaved, [account]: present },
      providerKeyStatuses: { ...settings().providerKeyStatuses, [account]: status } });
  }
  async function hold(name: string) {
    const gate = gates.get(name);
    gates.delete(name);
    gate?.entered();
    await gate?.wait;
  }
  function phase(next: Phase) {
    operation!.phase = next;
    publish();
  }
  /** Begins like the native authority: one at a time, and only with the current generation. */
  function begin(company: KeyProvider, generation: unknown, action: NonNullable<typeof operation>['action']) {
    if (operation) throw 'busy';
    const row = rows[company];
    const current = action === 'choose' ? comparison?.generation : row.generation;
    if (generation !== current) throw 'stale_generation';
    if ((action === 'create' && (!row.inspected || row.presence !== 'missing'))
      || ((action === 'replace' || action === 'delete') && (!row.inspected || !['saved', 'invalid'].includes(row.presence)))) {
      throw 'stale_generation';
    }
    operation = { operationId: keyUuid(++operations, 'b'), provider: company, action, phase: 'checking' };
    error = null;
    if (action !== 'compare' && action !== 'check') {
      rows[company] = fresh();
      endPermission?.(company);
    }
    publish();
  }
  async function finish(company: KeyProvider, name: string, work: () => string | void) {
    await hold(name);
    let changed: string | undefined;
    if (operation!.phase === 'cancelling') error = 'cancelled';
    else if (faults.has(name)) {
      error = faults.get(name)!;
      if (error === 'io_failed') rows[company] = fresh('unavailable');
    } else {
      changed = work() ?? undefined;
      if (lateFaults.has(name)) {
        error = lateFaults.get(name)!;
        rows[company] = fresh('unavailable');
      }
    }
    operation = null;
    publish();
    if (changed) emit('echo-credentials-updated', { action: changed, providerId: company === 'anthropic' ? company : speechModels[company] });
    return snapshot();
  }
  function compare() {
    const [speech, legacy] = [read('groq'), read('polish-groq')];
    const outcome = !speech && !legacy ? 'none' : !legacy ? 'speech' : !speech ? 'legacy' : speech === legacy ? 'equal' : 'different';
    comparison = { generation: keyUuid(++generations), outcome, found: `${speech}/${legacy}` };
  }

  async function invoke(command: string, args: Record<string, any> = {}): Promise<unknown> {
    const company = args.provider as KeyProvider;
    switch (command) {
      case 'get_provider_credentials': await hold('read'); return snapshot();
      case 'cancel_provider_credential':
        if (operation?.operationId !== args.operationId) throw 'stale_generation';
        if (operation!.phase !== 'checking') throw 'committed';
        phase('cancelling');
        return snapshot();
      case 'inspect_provider_credential':
        begin(company, args.generation, 'inspect');
        return finish(company, 'inspect', () => {
          const key = read(address(company));
          rows[company] = fresh(key === undefined ? 'missing' : 'saved', true);
          if (saved(company) !== (key !== undefined)) mark(company, key !== undefined);
        });
      case 'save_provider_credential': {
        const action = args.intent as 'create' | 'replace';
        begin(company, args.generation, action);
        writes.push(`${action} ${address(company)}`);
        return finish(company, 'save', () => {
          phase('committing');
          store.set(address(company), args.apiKey);
          rows[company] = fresh('saved');
          mark(company, true);
          return 'set';
        });
      }
      case 'remove_provider_credential':
        begin(company, args.generation, 'delete');
        writes.push(`delete ${address(company)}`);
        return finish(company, 'remove', () => {
          phase('committing');
          store.delete(address(company));
          rows[company] = fresh('missing');
          mark(company, false);
          return 'delete';
        });
      case 'compare_groq_keys':
        begin('groq', args.generation, 'compare');
        comparison = null;
        return finish('groq', 'compare', compare);
      case 'choose_groq_key': {
        begin('groq', args.generation, 'choose');
        const offered = comparison!;
        comparison = null;
        return finish('groq', 'choose', () => {
          if (`${read('groq')}/${read('polish-groq')}` !== offered.found) {
            error = 'identity_changed';
            return;
          }
          if (offered.outcome === 'none' && item) {
            error = 'invalid_request';
            return;
          }
          item = args.item;
          const key = store.get(address('groq'));
          rows.groq = fresh(key === undefined ? 'missing' : 'saved', true);
          mark('groq', key !== undefined);
        });
      }
      case 'probe_correction_model':
        begin(company, args.generation, 'check');
        return finish(company, 'check', () => {
          if (read(address(company)) === undefined) {
            error = 'missing_key';
            return;
          }
          requests.push(`correction ${args.modelId} ${address(company)}`);
          rows[company].access = correctionAllowed ? 'confirmed' : 'denied';
        });
      case 'provider_api_key_presence':
        return Object.fromEntries(providerOptions.map(({ id }) => [id, saved(owner(id))]));
      case 'find_provider_api_key': {
        await hold('find');
        const target = owner(args.providerId);
        if (faults.has('find')) return { outcome: faults.get('find') };
        if (saved(target)) return { outcome: 'already_saved' };
        const found = read(address(target)) !== undefined;
        if (found) mark(target, true);
        return { outcome: found ? 'found' : 'not_found' };
      }
      case 'probe_provider': {
        const target = owner(args.request.providerId);
        requests.push(`speech ${args.request.providerId} ${address(target)}`);
        await hold('probe');
        if (speechError === 'provider_credential_rejected') mark(target, true, 'invalid');
        if (speechError) throw { code: speechError, message: 'private native detail' };
        mark(target, true, 'valid');
        return { ok: true, providerId: args.request.providerId, timings: { backendMs: 1, providerMs: 1 } };
      }
      default: throw new Error(`Not a key command: ${command}`);
    }
  }

  return {
    invoke, snapshot, store, reads, writes, requests, saved,
    handles: (command: string) => /_provider_credentials?$|_groq_keys?$|probe_correction_model|provider_api_key_presence|find_provider_api_key|probe_provider/.test(command),
    /** Answers `name` with a native error code until `heal`. */
    fail(name: string, code: string) { faults.set(name, code); },
    /** Answers `name` with a native error code after its change has committed. */
    failAfter(name: string, code: string) { lateFaults.set(name, code); },
    heal() { faults.clear(); lateFaults.clear(); speechError = undefined; },
    rejectSpeech(code: string) { speechError = code; },
    denyCorrection(denied = true) { correctionAllowed = !denied; },
    gate(name: string) {
      const entered = Promise.withResolvers<void>(), release = Promise.withResolvers<void>();
      gates.set(name, { entered: entered.resolve, wait: release.promise });
      return { entered: entered.promise, release: () => release.resolve() };
    },
    /** Another program changes the item, and Echo notices. */
    rotate(company: KeyProvider, key?: string) {
      if (key === undefined) store.delete(address(company));
      else store.set(address(company), key);
      rows[company] = fresh();
      if (company === 'groq') comparison = null;
      mark(company, key !== undefined);
      publish();
    }
  };
}
