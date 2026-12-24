import type { EchoSnapshot, NamedResult } from '#lib/core/types.ts';
import type { NativeCaptureBoundary } from '#lib/runtime/desktop/native-capture-client.ts';

type DesktopStateEnvelope = { sequence: number; snapshot: EchoSnapshot };

/** Projects the native desktop snapshot without allowing late reads to roll state back. */
export function createNativeRuntimeState(
  boundary: NativeCaptureBoundary,
  onNamed: (newest: NamedResult, owner: NamedResult | undefined) => void = () => undefined,
  carriedOwner?: NamedResult
) {
  let current: DesktopStateEnvelope | undefined;
  // The results native named, by rising sequence: the owner of the current state, if one is known, and every later one.
  // An overlay that reloaded itself starts with the owner of the state it held before.
  let namings: NamedResult[] = carriedOwner ? [carriedOwner] : [];
  let isDisposed = false;
  let unlisten: (() => void) | undefined;
  const listeners = new Set<(snapshot: EchoSnapshot, owner: NamedResult | undefined) => void>();

  const getNewestResult = () => namings.at(-1);
  const ownerIndex = () => namings.findLastIndex(({ sequence }) => current && sequence <= current.sequence);
  // The result that the current state belongs to: the last one named at or below its sequence. A state that names a result
  // is its own naming. One that names none, such as that of a History clear, still belongs to the result before it.
  const getOwner = (): NamedResult | undefined => namings[ownerIndex()];
  // A state only gives way to a later one, so no result named before its owner can own a state anymore.
  const dropOlder = () => { namings = namings.slice(Math.max(0, ownerIndex())); };

  // Every envelope that names a result counts, also when it is too old to be the current state.
  function nameResult({ sequence, snapshot: { lastTranscript } }: DesktopStateEnvelope) {
    if (isDisposed || !lastTranscript) return;
    const before = namings.findLastIndex(naming => naming.sequence <= sequence);
    if (namings[before]?.sequence === sequence) return;
    const newestId = getNewestResult()?.id, ownerId = getOwner()?.id;
    const { id, fallbackFrom } = lastTranscript;
    namings.splice(before + 1, 0, { sequence, id, fallback: Boolean(fallbackFrom) });
    dropOlder();
    const newest = getNewestResult()!, owner = getOwner();
    if (newest.id !== newestId || owner?.id !== ownerId) onNamed(newest, owner);
  }

  function apply(envelope: DesktopStateEnvelope) {
    nameResult(envelope);
    if (isDisposed || (current && envelope.sequence <= current.sequence)) return false;
    current = envelope;
    dropOlder();
    for (const listener of listeners) listener(envelope.snapshot, getOwner());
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
    /** Learns only the named result from the answer of a dictation that was canceled meanwhile. */
    nameResult,
    getNewestResult,
    getOwner,
    async refresh() {
      apply(await boundary.invoke<DesktopStateEnvelope>('get_desktop_runtime_snapshot'));
    },
    getSnapshot: () => current?.snapshot,
    subscribe(listener: (snapshot: EchoSnapshot, owner: NamedResult | undefined) => void) {
      if (isDisposed) return () => undefined;
      listeners.add(listener);
      if (current) listener(current.snapshot, getOwner());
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
