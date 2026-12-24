import type { EchoSnapshot, NamedResult } from '#lib/core/types.ts';
import type { NativeCaptureBoundary } from '#lib/runtime/desktop/native-capture-client.ts';

type DesktopStateEnvelope = { sequence: number; snapshot: EchoSnapshot };

/** Projects the native desktop snapshot without allowing late reads to roll state back. */
export function createNativeRuntimeState(boundary: NativeCaptureBoundary, onNewestResult: (result: NamedResult) => void = () => undefined) {
  let current: DesktopStateEnvelope | undefined;
  let newest: { sequence: number; result: NamedResult } | undefined;
  let isDisposed = false;
  let unlisten: (() => void) | undefined;
  const listeners = new Set<(snapshot: EchoSnapshot) => void>();

  // The envelope with the highest sequence that names a result says which one is the newest, also when it is too old to
  // be the current state. An envelope that names none, such as that of a History clear, changes nothing here.
  function nameResult({ sequence, snapshot: { lastTranscript } }: DesktopStateEnvelope) {
    if (isDisposed || !lastTranscript || (newest && sequence <= newest.sequence)) return;
    const { id, fallbackFrom } = lastTranscript;
    const isNew = newest?.result.id !== id;
    newest = { sequence, result: { id, fallback: Boolean(fallbackFrom) } };
    if (isNew) onNewestResult(newest.result);
  }

  function apply(envelope: DesktopStateEnvelope) {
    nameResult(envelope);
    if (isDisposed || (current && envelope.sequence <= current.sequence)) return false;
    current = envelope;
    for (const listener of listeners) listener(envelope.snapshot);
    return true;
  }

  return {
    async start() {
      if (isDisposed || unlisten) return;
      const pendingUnlisten = await boundary.listen<DesktopStateEnvelope>(
        'echo-desktop-state',
        (event) => apply(event.payload)
      );
      if (isDisposed) {
        pendingUnlisten();
        return;
      }
      unlisten = pendingUnlisten;
      apply(await boundary.invoke<DesktopStateEnvelope>('get_desktop_runtime_snapshot'));
    },
    apply,
    /** Learns only the newest result from the answer of a dictation that was canceled meanwhile. */
    nameResult,
    getNewestResult: () => newest?.result,
    async refresh() {
      apply(await boundary.invoke<DesktopStateEnvelope>('get_desktop_runtime_snapshot'));
    },
    getSnapshot: () => current?.snapshot,
    subscribe(listener: (snapshot: EchoSnapshot) => void) {
      if (isDisposed) return () => undefined;
      listeners.add(listener);
      if (current) listener(current.snapshot);
      return () => listeners.delete(listener);
    },
    dispose() {
      if (isDisposed) return;
      isDisposed = true;
      unlisten?.();
      unlisten = undefined;
      listeners.clear();
    }
  };
}
