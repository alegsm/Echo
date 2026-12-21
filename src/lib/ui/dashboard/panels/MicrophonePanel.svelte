<script lang="ts">
  import { getDashboardContext } from '../context.js';
  import DashboardCard from '../layout/DashboardCard.svelte';
  import { createMicrophoneController, type MicrophoneState } from './microphone-controller';

  const ctx = getDashboardContext();
  const initial = $state<MicrophoneState>({ saving: false });
  const { failed, disabled, toggle, status } = createMicrophoneController(ctx, initial);
</script>

<section aria-labelledby="settings-microphone">
  <DashboardCard padding="var(--card-pad)">
    <h2 id="settings-microphone">Microphone</h2>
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
  </DashboardCard>
</section>

<style>
  section { grid-column: 1 / -1; min-width: 0; }
  h2 { margin: 0 0 12px; font: var(--t-caps); letter-spacing: 0.08em; text-transform: uppercase; color: var(--echo-fg-3); }
  .microphone-row { display: flex; align-items: center; justify-content: space-between; gap: 16px; }
  span { font: var(--t-label); color: var(--echo-fg); }
  p { margin: 3px 0 0; font: var(--t-meta); color: var(--echo-fg-3); }
  p[role="status"] { color: var(--echo-fg-2); }
  p.failed { color: var(--tone-error-text); }
  .echo-switch[aria-disabled="true"] { opacity: 0.45; cursor: default; }
</style>
