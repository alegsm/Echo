import type { EchoRuntime, MicrophoneInput } from '#lib/core/types.ts';
import type { DashboardContext } from '../context';

type MicrophoneContext = Pick<DashboardContext,
  'runtime' | 'settings' | 'settingsRevision' | 'snapshot' | 'permissions' | 'permissionCheckState' | 'updateSettings' | 'refreshPermissions'>;
export type MicrophoneState = {
  saving: boolean;
  failedAt?: number;
  savingInput?: boolean;
  inputFailedAt?: number;
  inputs?: MicrophoneInput[];
  loading?: boolean;
  readFailed?: boolean;
};

// The Settings tab can unmount and reopen while the native write is outstanding.
const pending = new WeakMap<MicrophoneContext, MicrophoneState>();

export function createMicrophoneController(ctx: MicrophoneContext, initial: MicrophoneState) {
  const state = pending.get(ctx) ?? initial;
  pending.set(ctx, state);

  const revision = () => ctx.settingsRevision?.() ?? 0;
  const failed = () => state.failedAt === revision();

  let request = 0;
  let scanning = false;

  function watch(runtime: EchoRuntime) {
    void refresh(runtime);
    return () => { request++; scanning = false; state.loading = false; };
  }

  async function refresh(runtime = ctx.runtime(), quiet = false) {
    if (!runtime) return;
    // A manual refresh can show progress for an already running focus scan.
    if (!quiet && !state.loading) {
      state.loading = true;
      state.readFailed = false;
      state.inputFailedAt = undefined;
    }
    if (scanning) return;
    scanning = true;
    const current = ++request;
    try {
      const inputs = await runtime.listMicrophoneInputs();
      if (current !== request) return;
      if (!Array.isArray(inputs) || inputs.length > 128) throw new Error();
      state.inputs = inputs;
      state.readFailed = false;
    } catch {
      if (current !== request) return;
      state.inputs = [];
      state.readFailed = true;
    } finally {
      if (current === request) {
        scanning = false;
        state.loading = false;
      }
    }
  }

  function missing() {
    const id = ctx.settings().microphoneInput;
    return id && !state.inputs?.some(input => input.selectable && input.id === id) ? id : undefined;
  }

  async function choose(select: HTMLSelectElement) {
    const microphoneInput = select.value || undefined;
    const saved = ctx.settings().microphoneInput;
    // Keep displaying the committed choice while the write is outstanding.
    select.value = saved ?? '';
    if (state.savingInput || state.saving || saved === microphoneInput) return;
    if (microphoneInput && (state.loading || !state.inputs?.some(input => input.selectable && input.id === microphoneInput))) return;
    state.savingInput = true;
    state.inputFailedAt = undefined;
    try {
      const committed = await ctx.updateSettings({ microphoneInput }, { revision: revision() });
      if (committed.microphoneInput !== microphoneInput) state.inputFailedAt = revision();
    } catch {
      if (ctx.settings().microphoneInput !== microphoneInput) state.inputFailedAt = revision();
    } finally {
      state.savingInput = false;
    }
  }

  function inputStatus() {
    if (state.savingInput) return 'Saving input…';
    if (state.loading) return 'Checking microphones…';
    if (state.readFailed) return 'Could not list microphones. Select Refresh to try again.';
    if (state.inputFailedAt === revision()) return 'Could not save this input. Refresh and try again.';
    const id = missing();
    if (id && state.inputs?.some(input => input.id === id || !input.id)) {
      return 'Echo can’t identify the saved microphone, so recording won’t start. Select Refresh or choose System default.';
    }
    if (id) return 'Saved microphone unavailable. Echo will use the system default until it reconnects.';
    if (!state.inputs?.length) return 'No microphones found. Connect one and select Refresh.';
    return 'Changes apply to the next recording.';
  }

  function availability() {
    const check = ctx.permissionCheckState();
    if (check !== 'ready') return check;
    const supported = ctx.permissions()?.voiceIsolationAvailable;
    if (typeof supported !== 'boolean') return 'unknown';
    return supported ? 'available' : 'unavailable';
  }

  function disabled() {
    return Boolean(state.savingInput) || state.saving || (!ctx.settings().voiceIsolation && availability() !== 'available');
  }

  async function toggle() {
    if (disabled()) return;
    const voiceIsolation = !ctx.settings().voiceIsolation;
    state.saving = true;
    state.failedAt = undefined;
    try {
      const saved = await ctx.updateSettings({ voiceIsolation }, { revision: revision() });
      if (saved.voiceIsolation !== voiceIsolation) state.failedAt = revision();
    } catch (error) {
      // A failed reply may still be followed by a committed settings reload.
      if (ctx.settings().voiceIsolation !== voiceIsolation) state.failedAt = revision();
      if (error === 'voice_isolation_unavailable') void ctx.refreshPermissions();
    } finally {
      state.saving = false;
    }
  }

  function status() {
    const saved = ctx.settings().voiceIsolation;
    const snapshot = ctx.snapshot();
    const active = snapshot.state === 'recording' && snapshot.voiceIsolationActive === true;
    const current = active ? 'Active for this recording. ' : '';
    if (state.saving) return current + 'Saving…';
    const saveError = disabled() ? 'Could not save. ' : 'Could not save. Try again. ';
    const prefix = current + (failed() ? saveError : '');
    const check = availability();
    if (check === 'checking') return prefix + 'Checking availability…';
    if (check === 'unknown') return prefix + 'Could not check availability. Select Re-check in Permissions.';
    if (check === 'unavailable') return prefix + (saved
      ? 'Unavailable. Turn off voice isolation to record without it.'
      : 'Unavailable. Requires a supported Mac with Apple silicon.');
    if (!saved) return prefix + (active ? 'Off for the next recording.' : 'Off');
    if (snapshot.lastError === 'voice_isolation_unavailable') return prefix + 'Unavailable for the last recording.';
    return active ? prefix.trim() : prefix + 'On for the next recording.';
  }

  return { failed, disabled, toggle, status, state, watch, refresh, choose, missing, inputStatus };
}
