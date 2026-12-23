import { hostedModelRequired, voiceIsolationError, type DestinationChange } from '#lib/core/types.ts';
import {
  defaultSettings, needsHostedModel, providerOptions, savedKey,
  type EchoSettings, type ProviderId, type RetiredAccount, type TranscriptionSource
} from '#lib/core/settings.ts';
import type { EchoErrorCode, EchoRuntime, EchoRuntimeEvent, EchoSnapshot, DesktopPermissions } from '#lib/core/types.ts';
import type { TranscriptRecord } from '#lib/core/transcript.ts';
import type { DashboardContext, RetiredKeyState, SettingsTab } from './context';
import { chooseAnotherModel } from './panels/provider-selection';

const permissionCheckError = 'Permission check failed. Re-check to try again.';

export type DashboardSeed = {
  tab?: SettingsTab;
  settings?: Partial<EchoSettings>;
  history?: TranscriptRecord[];
  permissions?: DesktopPermissions;
  permissionCheckState?: 'checking' | 'ready' | 'unknown';
  actionError?: string | null;
  providerKeyPresence?: Partial<Record<ProviderId, boolean>>;
  providerPresenceKnown?: boolean;
};

export type DashboardState = {
  runtime: EchoRuntime | undefined;
  snapshot: EchoSnapshot;
  settings: EchoSettings;
  settingsRevision: number;
  settingsTab: SettingsTab;
  modelSection: TranscriptionSource | undefined;
  retiredKeys: Partial<Record<RetiredAccount, RetiredKeyState>>;
  history: TranscriptRecord[];
  historyLimit: number;
  permissions: DesktopPermissions | undefined;
  permissionCheckState: 'checking' | 'ready' | 'unknown';
  bootError: string | null;
  actionError: string | null;
  apiKeyDrafts: Record<ProviderId, string>;
  hotkeyDraft: string;
  phrasebookInput: string;
  providerKeyPresence: Record<ProviderId, boolean>;
  providerPresenceKnown: boolean;
};

export function initialDashboardState(initial: DashboardSeed = {}): DashboardState {
  return {
    runtime: undefined,
    snapshot: { mode: 'desktop', state: 'idle', activeProviderId: 'groq-whisper-turbo', activeShortcut: defaultSettings.pushToTalkShortcut },
    settingsRevision: 0, settings: { ...defaultSettings, ...initial.settings }, settingsTab: initial.tab ?? 'history',
    modelSection: undefined, retiredKeys: {},
    history: initial.history ?? [], historyLimit: 100,
    permissions: initial.permissions, permissionCheckState: initial.permissionCheckState ?? 'checking',
    bootError: null, actionError: initial.actionError ?? null,
    apiKeyDrafts: Object.fromEntries(providerOptions.map((p) => [p.id, ''])) as Record<ProviderId, string>,
    hotkeyDraft: defaultSettings.pushToTalkShortcut, phrasebookInput: '',
    providerKeyPresence: Object.fromEntries(providerOptions.map((p) => [p.id, initial.providerKeyPresence?.[p.id] ?? false])) as Record<ProviderId, boolean>,
    providerPresenceKnown: initial.providerPresenceKnown ?? false
  };
}

export const errorLabels: Record<EchoErrorCode, string> = {
  shortcut_conflict: 'Shortcut is already in use.',
  microphone_permission_denied: 'Allow microphone access in Settings > Permissions.',
  microphone_unavailable: 'Check the input in Settings > Microphone and access in Settings > Permissions.',
  voice_isolation_unavailable: voiceIsolationError,
  capture_failed: 'Recording failed.',
  empty_audio: 'No speech was captured.',
  hosted_model_required: hostedModelRequired,
  missing_provider_key: 'Provider key missing. Add a key or use Find saved key in Transcription > Hosted models.',
  provider_timeout: 'Provider timed out.',
  provider_failed: `Provider transcription failed. ${chooseAnotherModel}`,
  local_failed: 'Local transcription failed. Check Transcription > Local models.',
  clipboard_failed: 'Transcript could not be copied.',
  insertion_failed: 'Transcript could not be inserted.',
  history_write_failed: 'Transcript saved locally, but history write failed.',
  not_implemented: 'This runtime path is not implemented yet.'
};

/** The store confirmed the deletion or held no key, so nothing is left to retry. */
export function keyGone({ outcome }: RetiredKeyState = {}) {
  return outcome === 'deleted' || outcome === 'not_found';
}

type DashboardEffects = {
  tick: () => Promise<void>;
  focusPermissions: () => void;
  focusLanguages?: () => void;
  settingsChanged?: (status: 'pending' | 'ready' | 'failed') => void;
  focusHeading?: () => void;
  focusModels?: (section?: TranscriptionSource) => void;
  resetScroll?: () => void;
  leavePolish?: () => void;
  snapshotChanged?: () => void;
  credentialsChanged?: () => void;
  reconcileKey?: (presence?: 'known' | 'failed') => void;
};

export function createDashboardController(state: DashboardState, effects: DashboardEffects) {
  let navigation = 0;
  let setupEvaluated = false;
  let presenceRequest = 0;
  let settingsRequest = 0;
  let historyRequest = 0;
  let snapshotReceived = false;

  function alert(): { label: string; message: string } | null {
    if (state.bootError) return { label: 'Network Failure', message: state.bootError };
    if (state.actionError) return { label: 'Action failed', message: state.actionError };
    const code = state.snapshot.lastError;
    if (!code || (code === 'missing_provider_key' && state.settings.transcriptionSource === 'local')
      || (code === 'hosted_model_required' && !needsHostedModel(state.settings))) return null;
    const label = code === 'missing_provider_key' || code === 'hosted_model_required' ? 'Provider setup'
      : code === 'provider_timeout' || code === 'provider_failed' ? 'Network Failure'
      : 'Action failed';
    return { label, message: errorLabels[code] };
  }

  function selectTab(tab: SettingsTab, focusHeading = false) {
    const request = ++navigation;
    const destination = tab === 'permissions' || tab === 'languages' ? 'settings' : tab;
    if (state.settingsTab !== destination) {
      if (state.settingsTab === 'polish') effects.leavePolish?.();
      state.settingsTab = destination;
      state.modelSection = undefined;
      // A finished deletion has been read by now. A failed one stays with its Delete key button.
      for (const key of Object.values(state.retiredKeys)) if (keyGone(key)) key.outcome = undefined;
      effects.resetScroll?.();
    }
    const focus = tab === 'permissions' ? effects.focusPermissions
      : tab === 'languages' ? effects.focusLanguages : focusHeading && effects.focusHeading;
    if (focus) void effects.tick().then(() => {
      if (request === navigation && state.settingsTab === destination) focus();
    });
  }

  function openModels(section?: TranscriptionSource) {
    selectTab('providers');
    state.modelSection = section;
    const request = navigation;
    void effects.tick().then(() => {
      if (request === navigation && state.settingsTab === 'providers') effects.focusModels?.(section);
    });
  }

  async function deleteRetiredKey(account: RetiredAccount) {
    if (state.retiredKeys[account]?.busy) return;
    // Clearing the last outcome lets screen readers announce the same result again.
    state.retiredKeys[account] = { busy: true };
    let outcome: RetiredKeyState['outcome'] = 'failed';
    try {
      if (state.runtime) outcome = await state.runtime.deleteProviderApiKey(account);
    } catch { /* The credential store refused, so the key and its marker are unchanged. */ }
    state.retiredKeys[account] = { outcome };
  }

  function setActionError(message: string | null) {
    state.actionError = message;
  }

  async function updateSettings(patch: Partial<EchoSettings>, change?: DestinationChange): Promise<EchoSettings> {
    if (!state.runtime) throw new Error('Runtime not ready');
    const request = ++settingsRequest;
    const committed = await (change ? state.runtime.updateSettings(patch, change) : state.runtime.updateSettings(patch));
    if (request === settingsRequest) {
      state.settingsRevision = state.runtime.getSettingsRevision?.() ?? 0;
      state.settings = committed;
      effects.settingsChanged?.('ready');
      effects.reconcileKey?.();
    }
    return committed;
  }

  function setPermissions(next: DesktopPermissions) {
    state.permissions = next;
    state.permissionCheckState = 'ready';
    if (state.actionError === permissionCheckError) state.actionError = null;
  }

  function needsSetup() {
    return state.settings.transcriptionSource === 'hosted' && state.providerPresenceKnown && !Object.values(state.providerKeyPresence).some(Boolean);
  }

  async function refreshProviderKeyPresence() {
    const request = ++presenceRequest;
    if (state.settings.transcriptionSource === 'local') {
      setupEvaluated = true;
      state.providerKeyPresence = Object.fromEntries(providerOptions.map(({ id }) =>
        [id, savedKey(state.settings, id)])) as Record<ProviderId, boolean>;
      state.providerPresenceKnown = true;
      effects.reconcileKey?.('known');
      return;
    }
    try {
      const presence = await state.runtime?.getProviderApiKeyPresence();
      if (presence && request === presenceRequest) {
        state.providerKeyPresence = presence;
        state.providerPresenceKnown = true;
        effects.reconcileKey?.('known');
        if (!setupEvaluated) {
          setupEvaluated = true;
          if (needsSetup() && state.settingsTab === 'history') state.settingsTab = 'setup';
        }
      }
    } catch {
      if (request === presenceRequest) {
        effects.reconcileKey?.('failed');
        state.actionError = 'Provider configuration could not be checked. Try again.';
      }
    }
  }

  function handleRuntimeEvent(event: EchoRuntimeEvent) {
    if (event.type === 'state_changed') {
      snapshotReceived = true;
      state.snapshot = event.snapshot;
      effects.snapshotChanged?.();
    }

    if (event.type === 'transcript_completed') {
      state.history = [event.transcript, ...state.history.filter((record) => record.id !== event.transcript.id)];
    }

    if (event.type === 'settings_changed') {
      readSettings();
    }

    if (event.type === 'credentials_updated') {
      effects.credentialsChanged?.();
      void refreshProviderKeyPresence();
    }

    if (event.type === 'error') {
      state.actionError = event.code === 'missing_provider_key' || event.code === 'local_failed'
        ? errorLabels[event.code] : event.message || errorLabels[event.code];
    }
  }

  async function refreshPermissions() {
    state.permissionCheckState = 'checking';
    try {
      const permissions = await state.runtime?.getDesktopPermissions();
      if (permissions) return setPermissions(permissions);
    } catch {
      state.actionError = permissionCheckError;
    }
    state.permissions = undefined;
    state.permissionCheckState = 'unknown';
  }

  async function loadHistory(limit = state.historyLimit) {
    if (!state.runtime) return;

    state.historyLimit = Math.max(100, Math.floor(limit));
    const request = ++historyRequest;
    const records = await state.runtime.listHistory(state.historyLimit);
    if (request === historyRequest) state.history = records;
  }

  function readSettings(initial = false) {
    const request = ++settingsRequest;
    effects.settingsChanged?.('pending');
    void state.runtime?.getSettings().then((next) => {
      if (request === settingsRequest) setSettingsFromRuntime(next);
    }).catch((error: unknown) => {
      if (request !== settingsRequest) return;
      effects.settingsChanged?.('failed');
      if (initial) state.bootError = error instanceof Error ? error.message : 'Settings failed to load';
      else state.actionError = 'Settings could not be refreshed. Try again.';
    });
  }

  function setSettingsFromRuntime(nextSettings: EchoSettings) {
    if (state.hotkeyDraft === state.settings.pushToTalkShortcut) {
      state.hotkeyDraft = nextSettings.pushToTalkShortcut;
    }
    state.settingsRevision = state.runtime?.getSettingsRevision?.() ?? 0;
    state.settings = nextSettings;
    effects.settingsChanged?.('ready');
    effects.reconcileKey?.();
    void refreshProviderKeyPresence();
  }
  const context: DashboardContext = {
    runtime: () => state.runtime, snapshot: () => state.snapshot,
    settingsRevision: () => state.settingsRevision, refreshSettings: () => readSettings(),
    settings: () => state.settings, history: () => state.history,
    permissions: () => state.permissions, permissionCheckState: () => state.permissionCheckState,
    loadHistory, refreshPermissions, setActionError, updateSettings, setPermissions,
    providerKeyPresence: () => state.providerKeyPresence, refreshProviderKeyPresence, setupRequired: needsSetup,
    apiKeyDrafts: () => state.apiKeyDrafts,
    setApiKeyDraft: (provider, value) => { state.apiKeyDrafts = { ...state.apiKeyDrafts, [provider]: value }; },
    hotkeyDraft: () => state.hotkeyDraft, setHotkeyDraft: (value) => { state.hotkeyDraft = value; },
    phrasebookInput: () => state.phrasebookInput, setPhrasebookInput: (value) => { state.phrasebookInput = value; },
    setActiveTab: tab => selectTab(tab, true),
    modelSection: () => state.modelSection, openModels,
    retiredKey: account => state.retiredKeys[account] ?? {}, deleteRetiredKey
  };

  function mount(createRuntime: () => EchoRuntime, html?: Pick<HTMLElement, 'setAttribute'> | null) {
    html?.setAttribute('data-theme', 'chalk');
    html?.setAttribute('data-accent', 'chalk');
    state.runtime = createRuntime();
    const unsubscribe = state.runtime.subscribe(handleRuntimeEvent);
    state.runtime.getSnapshot().then((next) => {
      if (snapshotReceived) return;
      state.snapshot = next;
      effects.snapshotChanged?.();
    }).catch((error: unknown) => {
      state.bootError = error instanceof Error ? error.message : 'Runtime failed to boot';
    });
    readSettings(true);
    void refreshPermissions();
    return () => { navigation++; settingsRequest++; historyRequest++; presenceRequest++; unsubscribe(); void state.runtime?.dispose(); };
  }

  return { context, selectTab, handleRuntimeEvent, mount, alert };
}
