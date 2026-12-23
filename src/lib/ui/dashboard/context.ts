import type { DestinationChange } from '#lib/core/types.ts';
import { getContext, setContext } from 'svelte';
import type { TranscriptRecord } from '#lib/core/transcript.ts';
import type { EchoRuntime, EchoSnapshot, DesktopPermissions, ProviderKeyDeletion } from '#lib/core/types.ts';
import type { EchoSettings, ProviderId, RetiredAccount, TranscriptionSource } from '#lib/core/settings.ts';
import type { KeyController } from './panels/key-controller';
export type { PermissionKind, PermissionItem, DesktopPermissions } from '#lib/core/types.ts';

export type SettingsTab = 'history' | 'phrasebook' | 'providers' | 'polish' | 'settings' | 'setup' | 'permissions' | 'languages';

/** `failed` means Echo could not ask the credential store, or the store refused. */
export type RetiredKeyState = { busy?: boolean; outcome?: ProviderKeyDeletion | 'failed' };

const KEY = Symbol('echo:dashboard');
const PROVIDER_KEYS = Symbol('echo:provider-keys');

export type DashboardContext = {
  runtime: () => EchoRuntime | undefined;
  snapshot: () => EchoSnapshot;
  settings: () => EchoSettings;
  history: () => TranscriptRecord[];
  permissions: () => DesktopPermissions | undefined;
  permissionCheckState: () => 'checking' | 'ready' | 'unknown';
  loadHistory: (limit?: number) => Promise<void>;
  refreshPermissions: () => Promise<void>;
  setActionError: (message: string | null) => void;

  // Settings round-trip — panels call this instead of runtime.updateSettings
  // directly so the shell's reactive $state is always updated.
  settingsRevision?: () => number;
  refreshSettings?: () => void;
  updateSettings: (patch: Partial<EchoSettings>, change?: DestinationChange) => Promise<EchoSettings>;

  // Permissions immediate update — avoids the 1.5 s stale window after invoke.
  setPermissions: (next: DesktopPermissions) => void;

  // In-content navigation focuses the destination heading.
  setActiveTab: (tab: SettingsTab) => void;

  // The open list in Transcription. Any page can open it, and leaving Transcription closes it.
  modelSection?: () => TranscriptionSource | undefined;
  openModels?: (section?: TranscriptionSource) => void;

  // Deletes the key saved for a removed model. The notices above every page show the outcome.
  retiredKey?: (account: RetiredAccount) => RetiredKeyState;
  deleteRetiredKey?: (account: RetiredAccount) => Promise<void>;

  // Native presence reports saved-key markers without reading the credential store.
  providerKeyPresence: () => Record<ProviderId, boolean>;
  refreshProviderKeyPresence: () => Promise<void>;
  /** `failed` means the last read of the markers failed, so what they say may be old. */
  presenceStatus?: () => 'loading' | 'ready' | 'failed';
  setupRequired: () => boolean;

  // Drafts — shell-owned, panel-mutated. Lifted here so they survive tab
  // switches (panels unmount/remount; shell stays alive).
  hotkeyDraft: () => string;
  setHotkeyDraft: (value: string) => void;
  phrasebookInput: () => string;
  setPhrasebookInput: (value: string) => void;
};

export function provideDashboardContext(ctx: DashboardContext): void {
  setContext(KEY, ctx);
}

export function getDashboardContext(): DashboardContext {
  const ctx = getContext<DashboardContext>(KEY);
  if (!ctx) throw new Error('Dashboard context missing — must be inside DashboardApp');
  return ctx;
}

/** One key controller serves every page, so an operation keeps its lock across page changes. */
export function provideKeys(keys: KeyController): void {
  setContext(PROVIDER_KEYS, keys);
}

export function getKeys(): KeyController {
  const keys = getContext<KeyController>(PROVIDER_KEYS);
  if (!keys) throw new Error('Key controller missing — must be inside DashboardApp');
  return keys;
}
