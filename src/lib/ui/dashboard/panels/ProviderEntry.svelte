<script lang="ts">
  import type { TranscriptionSource } from '#lib/core/settings.ts';

  let { section, current, count, status, open }: {
    section: TranscriptionSource;
    current?: TranscriptionSource;
    count: number;
    status: string;
    open: (section: TranscriptionSource) => void;
  } = $props();
  const local = $derived(section === 'local');
  const title = $derived(local ? 'Local models' : 'Hosted models');
  const bars = Array.from({ length: 29 }, (_, index) => {
    const i = index - 14;
    const height = 2 + Math.round(14 * Math.exp(-i * i / 40) * (.58 + .42 * Math.sin(i * 1.43 + 2)));
    return { x: 110 + i * 5, height, opacity: .12 + .85 * Math.exp(-i * i / 47) };
  });
</script>

<button type="button" data-section={section} class:local class:compact={!!current}
  aria-pressed={current ? current === section : undefined} onclick={() => open(section)}>
  {#if current}
    <span class="name">
      <svg aria-hidden="true" width="17" height="17" viewBox="0 0 24 24">
        {#if local}<rect x="4" y="4" width="16" height="13" rx="2" /><path d="M2 20h20" />
        {:else}<path d="M6.5 19a5 5 0 0 1-1-9.9A7 7 0 0 1 19 10a4.5 4.5 0 0 1-.5 9Z" />{/if}
      </svg>
      {title}<span class="count">{count}</span>
    </span>
    <span class="status">{status}</span>
  {:else}
    <span class="spread"><span class="count">{count} {count === 1 ? 'model' : 'models'}</span><span class="status">{status}</span></span>
    <svg class="art" aria-hidden="true" viewBox="0 0 220 104">
      {#if local}
        <g stroke-width="1.6">
          <rect x="63" y="18" width="94" height="63" rx="6" stroke-opacity=".85" />
          <rect x="67" y="22" width="86" height="55" rx="3" stroke-opacity=".17" />
          <path d="M53 82h114l-5 4H58zM102 83h16" />
        </g>
      {:else}
        <path d="M81 79C56 79 55 43 79 41C87 7 134 10 140 40C167 37 169 79 143 79Z" stroke-width="1.8" />
        <path d="M79 41q12-1 17 8M140 40q-8 1-12 7" stroke-opacity=".6" />
      {/if}
      <g stroke-width="2.3">
        {#each bars as bar}<path d="M{bar.x} {52 - bar.height}v{2 * bar.height}" opacity={bar.opacity} />{/each}
      </g>
      <path stroke-opacity=".4" stroke-dasharray=".1 6" stroke-width="2" d="M7 52H37M183 52H213M26 45H49M171 45H194M22 59H49M171 59H198" />
    </svg>
    <span class="name">{title}</span>
    <span class="description">{local ? 'Audio stays on this device. No API key needed.' : 'Audio goes to your provider. An API key is required.'}</span>
    <span class="meta">
      <svg aria-hidden="true" width="16" height="16" viewBox="0 0 24 24">
        {#if local}<rect x="5" y="10" width="14" height="11" rx="3" /><path d="M8 10V7a4 4 0 0 1 8 0v3m-4 5v2" />
        {:else}<circle cx="12" cy="12" r="9" /><ellipse cx="12" cy="12" rx="4" ry="9" /><path d="M3 12h18" />{/if}
      </svg>
      {local ? 'Runs offline' : 'Internet required'}
    </span>
    <span class="spread browse">View {section} models
      <svg aria-hidden="true" width="17" height="17" viewBox="0 0 24 24"><path d="m9 6 6 6-6 6" /></svg>
    </span>
  {/if}
</button>

<style>
  button {
    --accent: var(--tone-loading);
    --base: color-mix(in srgb, var(--echo-card) 96%, var(--echo-canvas));
    display: flex;
    flex-direction: column;
    align-items: stretch;
    min-width: 0;
    text-align: left;
    padding: clamp(16px, 2.4vw, 24px);
    border-radius: var(--r-card);
    border: 1px solid var(--echo-fill-3);
    background: linear-gradient(color-mix(in srgb, var(--accent) 7%, var(--base)), var(--base) 68%);
    -webkit-backdrop-filter: var(--echo-frost);
    backdrop-filter: var(--echo-frost);
    font: var(--t-meta);
    color: var(--echo-fg);
    cursor: pointer;
    transition: border-color var(--fast) ease;
  }
  .local { --accent: var(--tone-record); }
  button:hover, button[aria-pressed=true] { border-color: color-mix(in srgb, var(--accent) 60%, transparent); background: color-mix(in srgb, var(--accent) 7%, var(--base)); }
  button[aria-pressed=true] { box-shadow: inset 0 0 0 1px var(--accent); }
  button[aria-pressed=true] .name, .art, .browse, .count { color: var(--accent); }
  svg { flex: none; fill: none; stroke: currentColor; stroke-linecap: round; stroke-linejoin: round; stroke-width: 1.65; }
  .spread, .meta, .name { display: flex; align-items: center; gap: 7px; }
  .spread { flex-wrap: wrap; justify-content: space-between; }
  .count { font: 500 12px/1.4 var(--font); }
  .status, .description, .meta { color: var(--echo-fg-2); }
  .status { font-size: 12px; }
  .art { margin: 7px 0 10px; height: clamp(98px, 13.5vw, 140px); width: 100%; }
  .name { font: 600 clamp(20px, 2.6vw, 25px)/1.2 var(--font); letter-spacing: -.04em; }
  .description { margin-top: 7px; font-size: 13px; line-height: 1.5; min-height: 3em; }
  .meta { margin: 17px 0 15px; min-height: 20px; }
  .browse { margin-top: auto; padding-top: 14px; border-top: 1px solid var(--echo-fill-3); font: 600 13px/1.3 var(--font); }
  .compact { gap: 5px; padding: 14px; border-radius: 16px; }
  .compact .name { font-size: 15px; letter-spacing: -.02em; }
  .compact .count { margin-left: auto; }
  @media (max-width: 530px) {
    .compact { padding: 10px; }
    .compact .name { flex-wrap: wrap; font-size: 13px; }
    .compact svg { display: none; }
  }
</style>
