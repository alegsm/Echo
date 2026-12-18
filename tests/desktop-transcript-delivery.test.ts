// @ts-nocheck
import { expect, test } from 'bun:test';
import { createDesktopTranscriptDelivery } from '../src/lib/runtime/desktop/transcript-delivery';
import { createReportedTranscriptDelivery } from '../src/lib/runtime/desktop/reported-transcript-delivery';
import { createNativeTranscriptionClient } from '../src/lib/runtime/desktop/native-transcription-client';

const proof = { intentId: 'intent', sessionId: 'session', artifactId: 'artifact' };

// Keep: the renderer forwards frozen policy in one native invocation and exposes only its outcome.
for (const [pasteAfterTranscription, restoreClipboard, outcome] of [
  [true, true, 'pasted'], [true, false, 'pasted'], [false, true, 'copied']
]) {
  test(`native delivery forwards frozen policy ${pasteAfterTranscription}/${restoreClipboard}`, async () => {
    const calls = [];
    const delivery = createDesktopTranscriptDelivery({ boundary: {
      async invoke(command, args) { calls.push([command, args]); return outcome; }
    } });
    const text = ' Echo  studio $1\\ ';
    expect(await delivery.deliver({ id: 'a', text }, {
      pasteAfterTranscription, restoreClipboard
    }, proof)).toBe(outcome);
    expect(calls).toEqual([['deliver_transcript', {
      request: { text, pasteAfterTranscription, restoreClipboard, proof: { ...proof, transcriptId: 'a' } }
    }]]);
    await delivery.copy({ id: 'a', text });
    expect(calls[1]).toEqual(['copy_transcript', { request: { text } }]);
  });
}

// Keep: native failures retain their public classification and never expose arbitrary native details.
for (const code of ['clipboard_failed', 'insertion_failed']) {
  test(`native ${code} remains typed`, async () => {
    const delivery = createDesktopTranscriptDelivery({ boundary: {
      async invoke() { throw { code, message: 'private native detail' }; }
    } });
    await expect(delivery.deliver({ text: 'hello' }, {
      pasteAfterTranscription: true, restoreClipboard: true
    }, proof)).rejects.toMatchObject({ code, message: code === 'clipboard_failed'
      ? 'Transcript could not be copied.' : 'Transcript could not be pasted.' });
  });
}

// Keep: explicit Copy invokes only the ordinary native copy command, with no delivery or report.
test('explicit Copy preserves its independent command and feedback failure', async () => {
  const calls = [];
  let fail = false;
  const delivery = createDesktopTranscriptDelivery({ boundary: {
    async invoke(command, args) {
      calls.push([command, args]);
      if (fail) throw new Error('private clipboard detail');
    }
  } });
  await delivery.copy({ id: 'a', text: 'hello' });
  expect(calls).toEqual([['copy_transcript', { request: { text: 'hello' } }]]);
  fail = true;
  await expect(delivery.copy({ text: 'hello' })).rejects.toMatchObject({
    code: 'clipboard_failed', message: 'Transcript could not be copied.'
  });
});

test('disposal suppresses late feedback and queued delivery across overlapping sources', async () => {
  const events = [];
  const started = Promise.withResolvers<void>();
  const completed = Promise.withResolvers<'pasted'>();
  const queue = createReportedTranscriptDelivery({
    delivery: { deliver(record) { events.push(record.providerId); started.resolve(); return completed.promise; } },
    client: { async reportDelivery() { events.push('reported'); } },
    onDelivered() { events.push('delivered'); }
  });
  const enqueue = (providerId: string) => queue.enqueue(Promise.resolve({
    delivery: { pasteAfterTranscription: true, restoreClipboard: true },
    proof, persistence: { saved: true }, transcript: { id: providerId, providerId }
  }));
  const first = enqueue('local');
  const second = enqueue('groq-whisper-turbo');
  await started.promise;
  queue.dispose();
  completed.resolve('pasted');
  await Promise.all([first, second]);
  expect(events).toEqual(['local']);
});

test('local recovery forwards only the original artifact proof and the single-use token', async () => {
  const calls = [];
  const client = createNativeTranscriptionClient({
    async invoke(command, args) { calls.push([command, args]); }
  });
  await client.retryLocal(proof, '<redacted>');
  await client.dismissLocal(proof, '<redacted>');
  const args = { request: { ...proof, token: '<redacted>' } };
  expect(calls).toEqual([['retry_local_dictation', args], ['dismiss_local_dictation', args]]);
});
