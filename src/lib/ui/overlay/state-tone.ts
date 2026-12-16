/** Palette, animation speed and orb light pose for each overlay tone. */
export type StatusTone = 'idle' | 'active' | 'handsFree' | 'warning' | 'loading' | 'success' | 'error' | 'copied';

/** Orb light pose values: resting line, active cycle, or loading spin. */
export type TonePose = 'rest' | 'halo' | 'ring';
/** Orb light halo mode used by the overlay. */
export type ToneHaloMode = 'live';

/** Halo color for each tone. */
export const TONE_COLOR: Record<StatusTone, string> = {
  idle: '#f7f4ef',
  active: '#bdeeff',
  handsFree: '#ffd18a',
  warning: '#ff5b64',
  loading: '#c9b8ff',
  success: '#47f08a',
  error: '#ff5a2d',
  copied: '#b26bff',
};

/** Halo `animationSpeed` per tone — matches `orbMotionSpeed` in OverlayApp. */
export const TONE_SPEED: Record<StatusTone, number> = {
  idle: 1,
  active: 3,
  handsFree: 3,
  warning: 3,
  loading: 3,
  success: 3,
  error: 3,
  copied: 3,
};

const TONE_POSE: Record<StatusTone, { pose: TonePose; haloMode?: ToneHaloMode }> = {
  idle: { pose: 'rest' },
  active: { pose: 'halo', haloMode: 'live' },
  handsFree: { pose: 'halo', haloMode: 'live' },
  warning: { pose: 'halo', haloMode: 'live' },
  loading: { pose: 'ring' },
  success: { pose: 'halo', haloMode: 'live' },
  error: { pose: 'halo', haloMode: 'live' },
  copied: { pose: 'halo', haloMode: 'live' },
};

export function resolveTonePose(tone: StatusTone): {
  pose: TonePose;
  haloMode?: ToneHaloMode;
} {
  return { ...TONE_POSE[tone] };
}

/** Whether a tone change restarts the orb cycle at its moving entry pose. */
export function restartsOrbCycle(from: StatusTone, to: StatusTone): boolean {
  if (from === to) return false;
  if (to === 'success' || to === 'error' || to === 'copied') return true;
  return from === 'idle' && (to === 'active' || to === 'handsFree');
}
