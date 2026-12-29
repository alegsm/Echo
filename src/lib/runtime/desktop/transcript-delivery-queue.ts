import type { TranscriptRecord } from '#lib/core/transcript.ts';
import type { ArtifactProof } from '#lib/runtime/desktop/native-transcription-client.ts';

export type TranscriptDeliveryTask = {
  delivery: { pasteAfterTranscription: boolean; restoreClipboard: boolean };
  persistence: { errorCode?: 'history_write_failed'; saved: boolean };
  proof: ArtifactProof;
  transcript: TranscriptRecord;
};

/** How the text reached the user, or nothing when it did not or when its dictation ended meanwhile. */
export type DeliveredAs = 'pasted' | 'copied' | undefined;

/** The text reached the user, but History could not note how. `cause` is that failure. */
export class DeliveryReportError extends Error {
  readonly deliveredAs: DeliveredAs;

  constructor(deliveredAs: DeliveredAs, cause: unknown) {
    super('The delivery could not be reported.', { cause });
    this.deliveredAs = deliveredAs;
  }
}

type TranscriptDeliveryQueueOptions = {
  deliver(task: TranscriptDeliveryTask, live: () => boolean): Promise<DeliveredAs>;
};

/** Orders clipboard/paste delivery while allowing native transcription jobs to overlap. */
export function createTranscriptDeliveryQueue(options: TranscriptDeliveryQueueOptions) {
  let deliveryTail: Promise<unknown> = Promise.resolve();
  let isDisposed = false;

  return {
    enqueue(transcription: Promise<TranscriptDeliveryTask>, active: () => boolean = () => true) {
      const live = () => !isDisposed && active();
      const settled = transcription.then(
        (task) => ({ ok: true as const, task }),
        (error: unknown) => ({ error, ok: false as const })
      );
      const delivery = deliveryTail.then(async () => {
        const result = await settled;
        if (!result.ok) throw result.error;
        return live() ? options.deliver(result.task, live) : undefined;
      });
      deliveryTail = delivery.catch(() => undefined);
      return delivery;
    },
    dispose() {
      isDisposed = true;
    }
  };
}
