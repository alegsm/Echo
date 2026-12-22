<script lang="ts">
  import { untrack } from 'svelte';
  import { getDashboardContext } from '../context.js';
  import DashboardCard from '../layout/DashboardCard.svelte';
  import { createMicrophoneController, type MicrophoneState } from './microphone-controller';

  const ctx = getDashboardContext();
  const initial = $state<MicrophoneState>({ saving: false });
  const { busy, toggleSounds, volume, volumeDisabled, previewVolume, commitVolume, soundFailed,
    failed, disabled, toggle, status, state: view, watch, refresh, choose, missing, inputStatus } = createMicrophoneController(ctx, initial);
  $effect(() => {
    const runtime = ctx.runtime();
    if (runtime) return untrack(() => watch(runtime));
  });
</script>

<svelte:window onfocus={() => void refresh(ctx.runtime(), true)} />

<section aria-labelledby="settings-microphone">
  <DashboardCard padding="var(--card-pad)">
    <h2 id="settings-microphone">Microphone</h2>
    <div class="input">
      <label for="microphone-input">Input</label>
      <div class="microphone-row">
        <select id="microphone-input" class="language-picker" aria-describedby="microphone-status"
          value={ctx.settings().microphoneInput ?? ''} aria-disabled={busy()}
          onchange={event => void choose(event.currentTarget)}>
          <option value="">System default</option>
          {#if missing()}
            <option value={missing()} disabled>Saved microphone · {view.loading || view.readFailed ? 'Not checked' : 'Unavailable'}</option>
          {/if}
          {#each view.inputs ?? [] as input, index}
            <option value={input.selectable ? input.id : 'unavailable-' + index} disabled={!input.selectable || view.loading}>
              {input.label}{input.selectable ? '' : ' · Unavailable'}
            </option>
          {/each}
        </select>
        <button type="button" aria-label="Refresh microphones" aria-disabled={view.loading ?? false}
          onclick={() => void refresh()}>Refresh</button>
      </div>
      <p id="microphone-status" role="status" class:failed={view.readFailed || view.inputFailedAt === (ctx.settingsRevision?.() ?? 0)}>{inputStatus()}</p>
    </div>
    <div class="microphone-row">
      <div>
        <span>Voice isolation</span>
        <p id="isolation-help">Reduce background noise on this device before transcription. Overlapping voices may still come through.</p>
        <p id="isolation-status" role="status" class:failed={failed()}>{status()}</p>
      </div>
      <button type="button" class="echo-switch" role="switch" aria-label="Voice isolation"
        aria-describedby="isolation-help isolation-status" aria-checked={ctx.settings().voiceIsolation}
        aria-disabled={disabled()} onclick={() => void toggle()}></button>
    </div>
    <div class="sounds">
      <div class="microphone-row">
        <div>
          <span>Recording sounds</span>
          <p id="sound-help">Start plays only when Echo detects headphones. Stop plays after recording ends.</p>
        </div>
        <button type="button" class="echo-switch" role="switch" aria-label="Recording sounds"
          aria-describedby="sound-help sound-status" aria-checked={ctx.settings().recordingSounds}
          aria-disabled={busy()} onclick={toggleSounds}></button>
      </div>
      <div class="microphone-row volume">
        <label for="recording-volume">Volume</label>
        <input type="range" id="recording-volume" min="0" max="100" step="1"
          value={volume()} aria-valuetext={volume() + '%'} aria-describedby="sound-status" disabled={volumeDisabled()}
          oninput={event => previewVolume(event.currentTarget.valueAsNumber)}
          onchange={event => commitVolume(event.currentTarget.valueAsNumber)} />
        <span aria-hidden="true">{volume()}%</span>
      </div>
      <p id="sound-status" role="status" class:failed={soundFailed()}>{view.savingSound ? 'Saving…' : soundFailed() ? 'Could not save recording sounds. Try again.' : ''}</p>
    </div>
  </DashboardCard>
</section>

<style>
  section { grid-column: 1 / -1; min-width: 0; }
  h2 { margin: 0 0 12px; font: var(--t-caps); letter-spacing: 0.08em; text-transform: uppercase; color: var(--echo-fg-3); }
  .microphone-row { display: flex; align-items: center; justify-content: space-between; gap: 16px; }
  .input { padding-bottom: 16px; margin-bottom: 16px; border-bottom: 1px solid var(--echo-hairline); }
  .input .microphone-row { margin-top: 8px; gap: 10px; }
  .sounds { border-top: 1px solid var(--echo-hairline); padding-top: 16px; margin-top: 16px; overflow-wrap: anywhere; }
  .volume { margin-top: 10px; gap: 10px; }
  .volume input { flex: 1; margin: 0; min-width: 0; height: 32px; accent-color: var(--tone-record); }
  .volume span { width: 5ch; text-align: right; font-variant-numeric: tabular-nums; }
  select { flex: 1; min-width: 0; }
  .input button { min-height: 38px; padding: 6px 14px; border: 0; border-radius: var(--r-bar); background: var(--echo-fill-1); box-shadow: inset 0 0 0 1px var(--echo-hairline); color: var(--echo-fg); font: var(--t-label); cursor: pointer; }
  .input button[aria-disabled="false"]:hover { background: var(--echo-fill-2); }
  .input [aria-disabled="true"] { cursor: default; }
  label, span { font: var(--t-label); color: var(--echo-fg); }
  p { margin: 3px 0 0; font: var(--t-meta); color: var(--echo-fg-3); }
  p[role="status"] { color: var(--echo-fg-2); }
  p.failed { color: var(--tone-error-text); }
  .echo-switch[aria-disabled="true"] { opacity: 0.45; cursor: default; }
</style>
