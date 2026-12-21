import type { DashboardContext } from '../context';

type MicrophoneContext = Pick<DashboardContext,
  'settings' | 'settingsRevision' | 'snapshot' | 'permissions' | 'permissionCheckState' | 'updateSettings' | 'refreshPermissions'>;
export type MicrophoneState = { saving: boolean; failedAt?: number };

// The Settings tab can unmount and reopen while the native write is outstanding.
const pending = new WeakMap<MicrophoneContext, MicrophoneState>();

export function createMicrophoneController(ctx: MicrophoneContext, initial: MicrophoneState) {
  const state = pending.get(ctx) ?? initial;
  pending.set(ctx, state);

  const revision = () => ctx.settingsRevision?.() ?? 0;
  const failed = () => state.failedAt === revision();

  function availability() {
    const check = ctx.permissionCheckState();
    if (check !== 'ready') return check;
    const supported = ctx.permissions()?.voiceIsolationAvailable;
    if (typeof supported !== 'boolean') return 'unknown';
    return supported ? 'available' : 'unavailable';
  }

  function disabled() {
    return state.saving || (!ctx.settings().voiceIsolation && availability() !== 'available');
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

  return { failed, disabled, toggle, status };
}
