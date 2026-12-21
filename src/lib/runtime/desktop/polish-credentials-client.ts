import type { NativeCaptureBoundary } from './native-capture-client';

export type PolishProvider = 'groq' | 'mistral' | 'anthropic';
export type KeySource = 'dedicated' | 'transcription';
export type CredentialEntry = {
  provider: PolishProvider;
  source: KeySource;
  generation: string;
  presence: 'unknown' | 'missing' | 'saved' | 'invalid' | 'unavailable';
};
export type CredentialSnapshot = {
  sequence: number;
  entries: CredentialEntry[];
  operation: {
    operationId: string;
    provider: PolishProvider;
    source: KeySource;
    action: 'inspect' | 'create' | 'replace' | 'delete';
    phase: 'checking' | 'committing' | 'verifying' | 'cancelling';
  } | null;
  errorCode: string | null;
};

export function createPolishCredentialsClient(boundary: NativeCaptureBoundary) {
  return {
    listen: (receive: (value: CredentialSnapshot) => void) =>
      boundary.listen<CredentialSnapshot>('echo-polish-credentials', event => receive(event.payload)),
    read: () => boundary.invoke<CredentialSnapshot>('get_polish_credentials', {}),
    inspect: ({ provider, source, generation }: CredentialEntry) =>
      boundary.invoke<CredentialSnapshot>('inspect_polish_credential', { provider, source, generation }),
    save: ({ provider, generation }: CredentialEntry, apiKey: string, intent: 'create' | 'replace') =>
      boundary.invoke<CredentialSnapshot>('save_polish_key', { provider, generation, apiKey, intent }),
    remove: ({ provider, generation }: CredentialEntry) =>
      boundary.invoke<CredentialSnapshot>('delete_polish_key', { provider, generation, intent: 'delete' }),
    cancel: (operationId: string) => boundary.invoke<CredentialSnapshot>('cancel_polish_credential', { operationId })
  };
}

export type PolishCredentialsClient = ReturnType<typeof createPolishCredentialsClient>;
