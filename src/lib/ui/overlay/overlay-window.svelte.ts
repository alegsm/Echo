import { invoke } from '@tauri-apps/api/core';
import { LogicalSize } from '@tauri-apps/api/dpi';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';
import { getCurrentWindow, type Window as TauriWindow } from '@tauri-apps/api/window';
import type { CarriedState, NamedResult } from '#lib/core/types.ts';
import { OverlayWindowShapes } from './overlay-window-shape';

type OverlayWindowOptions = { onError(message: string): void };
type DragStart = { dragging: boolean; x: number; y: number };
const RESUMED_STORAGE_KEY = 'echo-overlay-resumed';
const CARRIED_STORAGE_KEY = 'echo-overlay-owner';
const CARRIED_LIMIT = 16;

const isSequence = (value: unknown): value is number => Number.isSafeInteger(value) && (value as number) >= 0;

function isNamedResult(value: unknown): value is NamedResult {
  const { sequence, id, fallback, ...rest } = value as Record<string, unknown>;
  return isSequence(sequence) && typeof id === 'string' && id !== '' && typeof fallback === 'boolean' && !Object.keys(rest).length;
}

function isCarriedState(value: unknown): value is CarriedState {
  const { sequence, namings, ...rest } = value as Record<string, unknown>;
  return (sequence === undefined || isSequence(sequence)) && Array.isArray(namings) && namings.length <= CARRIED_LIMIT
    && namings.every(isNamedResult) && namings.every((naming, at) => at === 0 || naming.sequence > namings[at - 1].sequence)
    && !Object.keys(rest).length;
}

/** Owns Tauri overlay sizing and pointer-drag transitions. */
export function createOverlayWindowController(options: OverlayWindowOptions) {
  return new OverlayWindowController(options);
}

class OverlayWindowController {
  expanded = $state(false);
  previewReady = $state(false);
  warningReady = $state(false);
  placement = $state<number>();
  private dragStart: DragStart | undefined;
  private suppressNextClick = false;
  private window: TauriWindow | undefined;
  private readonly shapes: OverlayWindowShapes;

  constructor(options: OverlayWindowOptions) {
    this.shapes = new OverlayWindowShapes({
      onError: options.onError,
      onChanged: (state) => {
        this.expanded = state.expanded;
        this.previewReady = state.previewReady;
        this.warningReady = state.warningReady;
        this.placement = state.placement;
      }
    });
  }

  get atRest() {
    return this.shapes.atRest;
  }

  /** Leaves the reloaded overlay its hints: that it resumes, and what its runtime held. Never any text. */
  markResumed(carried?: CarriedState) {
    try {
      // A value that an earlier reload left must not outlast this one.
      window.sessionStorage.removeItem(CARRIED_STORAGE_KEY);
    } catch {
      // Best-effort hints: never block a recycle reload.
    }
    try {
      window.sessionStorage.setItem(RESUMED_STORAGE_KEY, '1');
      if (!carried) return;
      const { sequence, namings } = carried;
      // The first result owns the state held now, if its owner is known.
      const kept = namings.length > CARRIED_LIMIT ? [namings[0], ...namings.slice(1 - CARRIED_LIMIT)] : namings;
      window.sessionStorage.setItem(CARRIED_STORAGE_KEY, JSON.stringify({ sequence, namings: kept }));
    } catch {
      // As above.
    }
  }

  /** Reads the carried state once. A value that is wrong in any part counts as none. */
  takeCarried(): CarriedState | undefined {
    try {
      const stored = window.sessionStorage.getItem(CARRIED_STORAGE_KEY);
      if (stored === null) return;
      window.sessionStorage.removeItem(CARRIED_STORAGE_KEY);
      const carried: unknown = JSON.parse(stored);
      if (isCarriedState(carried)) return carried;
    } catch {
      // Without the hint the overlay starts as if it had held nothing.
    }
  }

  async initialize() {
    if (typeof window === 'undefined' || !(window as any).__TAURI_INTERNALS__) return;
    if (getCurrentWebviewWindow().label !== 'overlay') return;
    const resumed = this.consumeResumed();
    this.window = getCurrentWindow();
    void this.window.setBackgroundColor([0, 0, 0, 0]).catch(() => undefined);
    void getCurrentWebview().setAutoResize(false).catch(() => undefined);
    const nativeWindow = this.window;
    await this.shapes.initialize({
      setSize: ({ width, height }) => nativeWindow.setSize(new LogicalSize(width, height)),
      position: (placement) => invoke('position_overlay', placement),
      show: () => nativeWindow.show()
    }, resumed);
  }

  private consumeResumed(): boolean {
    try {
      const resumed = window.sessionStorage.getItem(RESUMED_STORAGE_KEY) !== null;
      if (resumed) window.sessionStorage.removeItem(RESUMED_STORAGE_KEY);
      return resumed;
    } catch {
      return false;
    }
  }

  setPreview(retained: boolean) {
    return this.shapes.setPreview(retained);
  }

  setWarning(warning: boolean) {
    return this.shapes.setWarning(warning);
  }

  async toggle(event: MouseEvent) {
    event.stopPropagation();
    if (this.suppressNextClick) {
      this.suppressNextClick = false;
      return;
    }
    await this.shapes.setExpanded(!this.expanded);
  }

  collapseFrom(event?: MouseEvent) {
    event?.stopPropagation();
    return this.shapes.setExpanded(false);
  }

  handleDragStart(event: PointerEvent) {
    if (this.expanded || event.button !== 0) return;
    this.dragStart = { x: event.clientX, y: event.clientY, dragging: false };
  }

  async handleDragMove(event: PointerEvent) {
    if (!this.dragStart || this.dragStart.dragging || this.expanded) return;
    const deltaX = Math.abs(event.clientX - this.dragStart.x);
    const deltaY = Math.abs(event.clientY - this.dragStart.y);
    if (deltaX < 4 && deltaY < 4) return;
    this.dragStart.dragging = true;
    this.suppressNextClick = true;
    await this.window?.startDragging().catch(() => undefined);
  }

  handleDragEnd() {
    this.dragStart = undefined;
  }
}
