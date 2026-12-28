export type OverlaySize = { width: number; height: number };
export type OverlayPlacement = OverlaySize & {
  bottomGap: number;
  keepCell: boolean;
  sourceCellOffset: { x: number; y: number };
};

type Shape = 'compact' | 'preview' | 'warning' | 'expanded';
type NativeWindow = {
  setSize(size: OverlaySize): Promise<void>;
  position(placement: OverlayPlacement): Promise<void>;
  show(): Promise<void>;
};
type ShapeState = { expanded: boolean; previewReady: boolean; warningReady: boolean; placement: number | undefined };
type ShapeOptions = {
  onChanged(state: ShapeState): void;
  onError(message: string): void;
};

const SHAPES = {
  compact: { width: 80, height: 80, cellOffset: { x: 0, y: 0 } },
  preview: { width: 380, height: 80, cellOffset: { x: 150, y: 0 } },
  warning: { width: 380, height: 144, cellOffset: { x: 150, y: 64 } },
  expanded: { width: 380, height: 210, cellOffset: { x: 150, y: 130 } }
};

function isPreviewShape(shape: Shape | undefined): shape is 'preview' | 'warning' {
  return shape === 'preview' || shape === 'warning';
}

/** Serializes native geometry and exposes placement-complete preview and warning readiness. */
export class OverlayWindowShapes {
  expanded = false;
  private preview = false;
  private warning = false;
  private committed: Shape | undefined;
  // Placement may succeed before show fails; its cell offset still owns the next transition.
  private placed: Shape | undefined;
  // True while an in-flight resize moves between preview and warning so the pill stays ready.
  private preservingPreview = false;
  private resizes = 0;
  private native: NativeWindow | undefined;
  private running: Promise<void> | undefined;

  constructor(private readonly options: ShapeOptions) {}

  get previewReady() {
    return isPreviewShape(this.requested) && (isPreviewShape(this.committed) || this.preservingPreview);
  }

  get warningReady() {
    return this.requested === 'warning' && this.committed === 'warning';
  }

  /** Numbers the window that holds the preview now. Unlike `previewReady` it is gone during every resize. */
  get placement() {
    return isPreviewShape(this.requested) && this.committed === this.requested ? this.resizes : undefined;
  }

  get atRest() {
    return this.requested === 'compact' && this.committed === 'compact' && this.running === undefined;
  }

  private get requested(): Shape {
    return this.expanded ? 'expanded' : this.warning ? 'warning' : this.preview ? 'preview' : 'compact';
  }

  initialize(native: NativeWindow, resumed = false) {
    this.native = native;
    if (resumed) this.placed = 'compact';
    return this.reconcile();
  }

  setPreview(preview: boolean) {
    this.preview = preview;
    return this.reconcile();
  }

  setWarning(warning: boolean) {
    this.warning = warning;
    return this.reconcile();
  }

  setExpanded(expanded: boolean) {
    this.expanded = expanded;
    return this.reconcile();
  }

  private publish() {
    this.options.onChanged({
      expanded: this.expanded,
      previewReady: this.previewReady,
      warningReady: this.warningReady,
      placement: this.placement
    });
  }

  private reconcile() {
    this.publish();
    if (!this.native) return Promise.resolve();
    if (!this.running) {
      if (this.committed === this.requested) return Promise.resolve();
      this.running = this.resizeUntilCurrent(this.native);
    }
    return this.running;
  }

  private async resizeUntilCurrent(native: NativeWindow) {
    try {
      // Yield before reading target so paired synchronous updates (setPreview + setWarning)
      // coalesce into one resize and the worker is registered before native code can throw.
      await Promise.resolve();
      while (this.committed !== this.requested) {
        const target = this.requested;
        const { width, height } = SHAPES[target];
        this.preservingPreview = isPreviewShape(this.committed) && isPreviewShape(target);
        this.committed = undefined;
        this.resizes++;
        this.publish();
        try {
          await native.setSize({ width, height });
          await native.position({
            width, height, bottomGap: 0,
            keepCell: this.placed !== undefined,
            sourceCellOffset: SHAPES[this.placed ?? 'compact'].cellOffset
          });
          this.placed = target;
          await native.show();
          this.committed = target;
          this.preservingPreview = false;
          this.publish();
        } catch (error) {
          if (this.preservingPreview) {
            this.preservingPreview = false;
            this.publish();
          }
          this.options.onError(error instanceof Error ? error.message : 'Window resize failed');
          if (this.requested === target) {
            if (target !== 'expanded') return;
            this.expanded = false;
            this.publish();
          }
        }
      }
    } finally {
      // Clear before resolving; requests queued at commit must start a new worker.
      this.preservingPreview = false;
      this.running = undefined;
    }
  }
}
