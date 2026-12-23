import type { KeyProvider } from '#lib/core/settings.ts';
import type { NativeCaptureBoundary } from './native-capture-client';
import type { HostedModelId } from './polish-client';

export type { KeyProvider };
/** The two items a Groq key can be saved in: the Transcription one and the older AI Correction one. */
export type GroqItem = 'speech' | 'legacy';
export type CredentialEntry = {
  provider: KeyProvider;
  /** Names one state of the key. Every command that acts on the key must repeat it. */
  generation: string;
  presence: 'unknown' | 'missing' | 'saved' | 'invalid' | 'unavailable';
  /** What the last AI Correction check of this key found in this session. */
  access: 'unchecked' | 'confirmed' | 'denied';
  /** Saved metadata, or `null` when Rust could not read it. */
  saved: boolean | null;
};
export type GroqComparison = {
  generation: string;
  outcome: 'different' | 'equal' | 'speech' | 'legacy' | 'none';
};
export type CredentialSnapshot = {
  sequence: number;
  entries: CredentialEntry[];
  groqItem: GroqItem | null;
  comparison: GroqComparison | null;
  operation: {
    operationId: string;
    provider: KeyProvider;
    action: 'inspect' | 'create' | 'replace' | 'delete' | 'compare' | 'choose' | 'check';
    phase: 'checking' | 'committing' | 'verifying' | 'cancelling';
  } | null;
  errorCode: string | null;
};
type Row = Pick<CredentialEntry, 'provider' | 'generation'>;

export function createProviderCredentialsClient(boundary: NativeCaptureBoundary) {
  const call = (command: string, args: Record<string, unknown>) => boundary.invoke<CredentialSnapshot>(command, args);
  return {
    listen: (receive: (value: CredentialSnapshot) => void) =>
      boundary.listen<CredentialSnapshot>('echo-provider-credentials', event => receive(event.payload)),
    read: () => call('get_provider_credentials', {}),
    inspect: ({ provider, generation }: Row) => call('inspect_provider_credential', { provider, generation }),
    save: ({ provider, generation }: Row, apiKey: string, intent: 'create' | 'replace') =>
      call('save_provider_credential', { provider, generation, intent, apiKey }),
    remove: ({ provider, generation }: Row) => call('remove_provider_credential', { provider, generation }),
    cancel: (operationId: string) => call('cancel_provider_credential', { operationId }),
    compare: ({ generation }: Row) => call('compare_groq_keys', { generation }),
    choose: (generation: string, item: GroqItem) => call('choose_groq_key', { generation, item }),
    /** Sends one fixed sentence to the provider. */
    check: ({ provider, generation }: Row, modelId: HostedModelId) =>
      call('probe_correction_model', { provider, modelId, generation })
  };
}

export type ProviderCredentialsClient = ReturnType<typeof createProviderCredentialsClient>;
