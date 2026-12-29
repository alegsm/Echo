// @ts-nocheck
import { expect, test } from 'bun:test';
import { createDictationController } from '../src/lib/runtime/desktop/dictation-controller';
import { createTranscriptDeliveryQueue, DeliveryReportError } from '../src/lib/runtime/desktop/transcript-delivery-queue';

test('captured artifact is transcribed natively and applied without audio IPC', async () => {
  const harness = createHarness();
  const result = await harness.controller.stop();

  expect(harness.proofs).toEqual([{
    artifactId: 'artifact-a', intentId: 'capture-intent', sessionId: 'session-a'
  }]);
  expect(JSON.stringify(harness.proofs)).not.toContain('audio');
  expect(harness.applied).toEqual([7]);
  expect(harness.transcripts).toEqual(['transcript-capture-intent']);
  expect(harness.completionIdentities).toEqual(['capture-intent']);
  expect(result?.state).toBe('done');
});

test('dispose cancels active native jobs and suppresses late transcript publication', async () => {
  const pending = deferred();
  const harness = createHarness({ transcribe: () => pending.promise });
  const stopping = harness.controller.stop();
  await waitFor(() => harness.proofs.length === 1);
  const disposing = harness.controller.dispose();
  pending.resolve(completion('capture-intent', 9));
  await Promise.all([stopping, disposing]);

  expect(harness.cancelledJobs).toEqual([['session-a', 'capture-intent']]);
  expect(harness.transcripts).toEqual([]);
  expect(harness.applied).toEqual([]);
  expect(harness.delivered).toEqual([]);
});

test('canceling a newer capture does not cancel an older transcription job', async () => {
  const pending = deferred();
  const harness = createHarness({ transcribe: () => pending.promise });
  const stopping = harness.controller.stop();
  await waitFor(() => harness.proofs.length === 1);
  await harness.controller.start();
  await harness.controller.cancel();
  expect(harness.cancelledJobs).toEqual([]);
  pending.resolve(completion('capture-intent', 10));
  await stopping;
  expect(harness.transcripts).toEqual(['transcript-capture-intent']);
});

test('history failure still publishes the completed transcript and surfaces persistence error', async () => {
  const persistenceErrors = [];
  const harness = createHarness({
    completion: { persistence: { errorCode: 'history_write_failed', saved: false } },
    onPersistenceError: () => persistenceErrors.push('history_write_failed')
  });
  const result = await harness.controller.stop();
  expect(result?.lastTranscript?.id).toBe('transcript-capture-intent');
  expect(harness.transcripts).toEqual(['transcript-capture-intent']);
  expect(persistenceErrors).toEqual(['history_write_failed']);
});

// Keep: a hosted answer is published before its delivery, once, and only the overlay can hold that delivery back. Nothing that
// goes wrong with the display may keep the text.
test('a hosted answer is published once, and its delivery waits for the first display only', async () => {
  const hostedFinal = { activation: 11, tailStart: 0 }, corrections = { tailStart: 0, edits: [] };
  for (const [display, delivers] of [['painted', false], ['failed', false], ['none', true], ['late', true], ['throws', true]]) {
    const painted = deferred(), claims = [], published = [];
    const harness = createHarness({
      completion: { hostedFinal, corrections },
      claimPreview: (...claim) => { claims.push(claim); return true; },
      onTranscript(...args) {
        const final = args[4];
        published.push([args[2], final && { activation: final.activation, tailStart: final.tailStart }, [...harness.delivered]]);
        if (display === 'painted') { final.awaitPaint(painted.promise); final.awaitPaint(new Promise(() => {})); }
        if (display === 'failed') final.awaitPaint(painted.promise.then(() => { throw new Error('synthetic'); }));
        if (display === 'late') setTimeout(() => final.awaitPaint(new Promise(() => {})), 0);
        if (display === 'throws') throw new Error('synthetic');
      }
    });
    const stopping = harness.controller.stop();
    await waitFor(() => published.length > 0);
    for (let i = 0; i < 20; i++) await Promise.resolve();
    expect([display, harness.delivered.length]).toEqual([display, delivers ? 1 : 0]);
    painted.resolve();
    await stopping;
    expect(harness.delivered).toEqual(['transcript-capture-intent']);
    expect(claims).toHaveLength(1);
    expect(claims[0]).toEqual([{ artifactId: 'artifact-a', intentId: 'capture-intent', sessionId: 'session-a' }, 7, 11]);
    expect(published[0]).toEqual([corrections, hostedFinal, []]);
    // A publication that failed has still told what there is to tell.
    expect(published).toHaveLength(1);
    expect(harness.clock.timers.size).toBe(0);
  }
});

// Keep: what fails while a hosted answer is published, or while its end is, is told once and costs the user nothing. The text
// goes out in its turn, and an error of the delivery is still the error that they hear of.
test('a hosted answer whose every announcement fails keeps its text, its place in the queue and its error', async () => {
  const fail = () => { throw new Error('synthetic'); };
  for (const [name, deliver, expected] of [
    ['delivered', async () => 'pasted', undefined],
    ['refused', async () => { throw { code: 'insertion_failed', message: 'Paste failed' }; }, 'insertion_failed']
  ]) {
    const calls = [], sent = [], jobs = [deferred(), deferred()];
    let captures = 0;
    const harness = createHarness({
      transcribe: (_, call) => jobs[call - 1].promise,
      capture: { async release() { return { status: 'captured', artifact: artifact(), intentId: 'intent-' + ++captures }; } },
      delivery: createTranscriptDeliveryQueue({ deliver(task) { sent.push(task.transcript.id); return deliver(); } }),
      claimPreview: () => true,
      onSettled(intentId, phase) { if (intentId === 'intent-2') { calls.push(phase); fail(); } },
      apply(envelope) { if (envelope.sequence === 8) { calls.push('state'); fail(); } },
      onTranscript(transcript) { if (transcript.id === 'transcript-intent-2') { calls.push('transcript'); fail(); } },
      onPersistenceError() { calls.push('unsaved'); fail(); }
    });
    const older = harness.controller.stop().catch(() => undefined);
    await waitFor(() => harness.proofs.length === 1);
    const newest = harness.controller.stop().then(() => undefined, error => error);
    await waitFor(() => harness.proofs.length === 2);
    jobs[1].resolve({ ...completion('intent-2', 8), hostedFinal: { activation: 11, tailStart: 0 },
      persistence: { saved: false, errorCode: 'history_write_failed' } });
    for (let i = 0; i < 40; i++) await Promise.resolve();
    expect([name, calls, sent]).toEqual([name, ['completed', 'state', 'transcript', 'unsaved'], []]);
    jobs[0].resolve(completion('intent-1', 7));
    await older;
    expect([name, (await newest)?.code]).toEqual([name, expected]);
    expect(sent).toEqual(['transcript-intent-1', 'transcript-intent-2']);
    expect(calls.slice(4)).toEqual(expected ? ['cleared'] : []);
  }
});

// Keep: the text waits 400 ms at most from its acceptance, whoever holds it. The time that the publication itself takes counts,
// and what has not been painted by then is told to go before the text goes out.
test('a display that never settles holds a hosted text for 400 ms from its acceptance and no longer', async () => {
  for (const [name, spent, waits] of [['no work', 0, 400], ['work in the claim and the publication', 150, 250],
    ['work that leaves one', 399, 1], ['work that takes it all', 400, 0], ['work that takes more', 900, 0]]) {
    const log = [];
    const harness = createHarness({
      completion: { hostedFinal: { activation: 11, tailStart: 0 } },
      claimPreview: () => { harness.clock.spend(Math.floor(spent / 3)); return true; },
      onSettled: () => harness.clock.spend(Math.floor(spent / 3)),
      onDelivered: () => log.push('delivered'),
      onTranscript(...args) {
        args[4].awaitPaint(new Promise(() => {}), () => { log.push('first'); throw new Error('synthetic'); });
        args[4].awaitPaint(Promise.reject(new Error('synthetic')), () => log.push('second'));
        harness.clock.spend(spent - 2 * Math.floor(spent / 3));
      }
    });
    const stopping = harness.controller.stop();
    for (let i = 0; i < 40; i++) await Promise.resolve();
    expect([name, harness.clock.timers.size]).toEqual([name, waits ? 1 : 0]);
    if (waits) {
      await harness.clock.advance(waits - 1);
      expect([name, log]).toEqual([name, []]);
      await harness.clock.advance(1);
    }
    expect([name, log]).toEqual([name, ['first', 'second', 'delivered']]);
    await stopping;
    expect(harness.clock.timers.size).toBe(0);
  }
});

test('a hosted display that settles, fails or is refused leaves no timer, and Off starts none', async () => {
  for (const [name, waits, register] of [
    ['painted at 399 ms', true, (hold, painted) => hold(painted)],
    ['failed at 399 ms', true, (hold, painted) => hold(painted.then(() => { throw new Error('synthetic'); }))],
    ['on screen already', false, () => {}],
    ['off', false, undefined]
  ]) {
    const painted = deferred(), log = [];
    const harness = createHarness({
      completion: register ? { hostedFinal: { activation: 11, tailStart: 0 } } : {},
      claimPreview: () => true,
      onDelivered: () => log.push('delivered'),
      onTranscript: (...args) => register?.(promise => args[4].awaitPaint(promise, () => log.push('withdrawn')), painted.promise)
    });
    const stopping = harness.controller.stop();
    for (let i = 0; i < 40; i++) await Promise.resolve();
    expect([name, harness.clock.timers.size, log]).toEqual([name, waits ? 1 : 0, waits ? [] : ['delivered']]);
    if (!register) expect(harness.clock.reads).toBe(0);
    if (waits) {
      await harness.clock.advance(399);
      expect([name, log]).toEqual([name, []]);
      painted.resolve();
    }
    await stopping;
    expect([name, log]).toEqual([name, waits ? ['withdrawn', 'delivered'] : ['delivered']]);
    expect(harness.clock.timers.size).toBe(0);
  }
});

// Keep: the overlay knows that its text is gone, and then nobody waits for it, whoever asked first and whenever it is said.
test('a display that is given up ends the wait of every other one, and one without a promise starts none', async () => {
  const hang = () => new Promise(() => {});
  for (const [name, register, waits] of [
    ['given up before another one asks', (wait, log) => { wait()(); wait(hang(), () => log.push('withdrawn')); }, false],
    ['given up after another one asked', (wait, log) => { wait(hang(), () => log.push('withdrawn')); wait()(); }, false],
    ['given up later', (wait, log) => { wait(hang(), () => log.push('withdrawn')); return wait(); }, true],
    ['painted behind another one', (wait, log) => { wait(hang(), () => log.push('withdrawn')); return wait(Promise.resolve()); }, true],
    ['on screen already', (wait, log) => { log.push('withdrawn'); wait(); }, false]
  ]) {
    const log = [];
    let abandon;
    const harness = createHarness({
      completion: { hostedFinal: { activation: 11, tailStart: 0 } },
      claimPreview: () => true,
      onDelivered: () => log.push('delivered'),
      onTranscript: (...args) => { abandon = register(args[4].awaitPaint, log); }
    });
    const stopping = harness.controller.stop();
    for (let i = 0; i < 40; i++) await Promise.resolve();
    expect([name, harness.clock.timers.size, log]).toEqual([name, waits ? 1 : 0, waits ? [] : ['withdrawn', 'delivered']]);
    abandon?.();
    await stopping;
    abandon?.();
    expect([name, log]).toEqual([name, ['withdrawn', 'delivered']]);
    expect(harness.clock.timers.size).toBe(0);
  }
});

// Keep: a display that hangs belongs to one text. Its end, by time, cancellation or disposal, lets the next one through.
test('a stalled display gives way to the next text at its limit, at a cancel and at disposal', async () => {
  for (const end of ['limit', 'cancel', 'dispose']) {
    const sent = [], withdrawn = [], jobs = [deferred(), deferred()];
    let captures = 0;
    const harness = createHarness({
      transcribe: (_, call) => jobs[call - 1].promise,
      transcription: { async cancel() { return { canceled: true, snapshot: { sequence: 9, snapshot: echoSnapshot('idle') } }; } },
      capture: { async release() { return { status: 'captured', artifact: artifact(), intentId: 'intent-' + ++captures }; } },
      delivery: createTranscriptDeliveryQueue({ async deliver(task) { sent.push(task.transcript.id); return 'pasted'; } }),
      claimPreview: () => true,
      onTranscript: (transcript, _id, _corrections, _recovered, display) =>
        display?.awaitPaint(new Promise(() => {}), () => withdrawn.push(transcript.id))
    });
    const first = harness.controller.stop();
    await waitFor(() => harness.proofs.length === 1);
    jobs[0].resolve({ ...completion('intent-1', 7), hostedFinal: { activation: 11, tailStart: 0 } });
    for (let i = 0; i < 20; i++) await Promise.resolve();
    const pending = harness.controller.actions().pendingJob;
    const second = harness.controller.stop();
    await waitFor(() => harness.proofs.length === 2);
    jobs[1].resolve(completion('intent-2', 8));
    for (let i = 0; i < 40; i++) await Promise.resolve();
    expect([end, sent, harness.clock.timers.size]).toEqual([end, [], 1]);
    if (end === 'limit') await harness.clock.advance(400);
    else if (end === 'cancel') await harness.controller.cancelJob(pending);
    else { harness.controller.dispose(); }
    await Promise.all([first, second]);
    expect([end, sent]).toEqual([end, { limit: ['transcript-intent-1', 'transcript-intent-2'], cancel: ['transcript-intent-2'], dispose: [] }[end]]);
    expect([end, withdrawn, harness.clock.timers.size]).toEqual([end, ['transcript-intent-1'], 0]);
  }
}, 5_000);

test('a hosted answer that lost the preview is published without its marks and goes out at once', async () => {
  for (const [hostedFinal, marks] of [[{ activation: 11, tailStart: 0 }, false], [undefined, true]]) {
    const published = [], corrections = { tailStart: 0, edits: [] };
    const harness = createHarness({ completion: { hostedFinal, corrections }, claimPreview: () => false,
      onTranscript: (...args) => published.push([args[2], args[4]]) });
    await harness.controller.stop();
    expect(published).toEqual([[marks ? corrections : undefined, undefined]]);
    expect(harness.delivered).toEqual(['transcript-capture-intent']);
  }
});

function createHarness(overrides = {}) {
  const proofs = [];
  const applied = [];
  const transcripts = [];
  const completionIdentities = [];
  const cancelledJobs = [];
  const delivered = [];
  const notices = [];
  let deliveryDisposed = false;
  let transcribeCalls = 0;
  const clock = fakeClock();
  const state = {
    apply(envelope) { applied.push(envelope.sequence); overrides.apply?.(envelope); },
    async refresh() {},
    getSnapshot() { return echoSnapshot('idle'); }
  };
  const transcription = {
    async transcribe(proof) {
      proofs.push(proof);
      transcribeCalls += 1;
      return overrides.transcribe
        ? overrides.transcribe(proof, transcribeCalls)
        : { ...completion(proof.intentId, 7), ...overrides.completion };
    },
    async cancel(sessionId, intentId) { cancelledJobs.push([sessionId, intentId]); },
    ...overrides.transcription
  };
  const controller = createDictationController({
    capture: {
      async press() { return { status: 'recording', session: {} }; },
      async release() {
        return { status: 'captured', artifact: artifact(), intentId: 'capture-intent' };
      },
      async cancel() {},
      async dispose() {},
      isHeld() { return false; },
      claimedDictation() { return undefined; },
      async cancelRefused() {},
      ...overrides.capture
    },
    delivery: overrides.delivery ?? {
      enqueue: (request) => request.then((value) => {
        if (!deliveryDisposed) { delivered.push(value.transcript.id); overrides.onDelivered?.(); }
        return 'deliveredAs' in overrides ? overrides.deliveredAs : 'pasted';
      }),
      dispose() { deliveryDisposed = true; }
    },
    clock,
    onSettled: overrides.onSettled,
    isReplaced: overrides.isReplaced,
    onPersistenceError: overrides.onPersistenceError ?? (() => undefined),
    onDeliveryReportError: overrides.onDeliveryReportError,
    onFallbackDelivered: () => notices.push('fallback'),
    onCorrectionNotice: (...notice) => notices.push(notice),
    claimPreview: overrides.claimPreview,
    onTranscript: overrides.onTranscript ?? ((transcript, dictationId) => {
      transcripts.push(transcript.id);
      completionIdentities.push(dictationId);
    }),
    state,
    transcription
  });
  return { applied, cancelledJobs, clock, completionIdentities, controller, delivered, notices, proofs, transcripts };
}

function fakeClock() {
  let now = 0;
  const timers = new Map();
  return {
    timers, reads: 0,
    now() { this.reads++; return now; },
    schedule(run, delay) {
      const timer = {};
      timers.set(timer, { run, at: now + delay });
      return () => { timers.delete(timer); };
    },
    /** Synchronous work, during which no timer runs. */
    spend(ms) { now += ms; },
    async advance(ms) {
      now += ms;
      for (const [timer, { run, at }] of [...timers]) if (at <= now && timers.delete(timer)) run();
      for (let i = 0; i < 40; i++) await Promise.resolve();
    }
  };
}

function completion(intentId, sequence) {
  const transcript = transcriptRecord(`transcript-${intentId}`);
  return {
    delivery: { pasteAfterTranscription: true, restoreClipboard: true },
    jobSequence: sequence,
    persistence: { saved: true },
    snapshot: { sequence, snapshot: { ...echoSnapshot('done'), lastTranscript: transcript } },
    transcript
  };
}

function artifact() {
  return { artifactId: 'artifact-a', byteSize: 1024, channelCount: 1, durationMs: 500, mimeType: 'audio/wav', purpose: 'push_to_talk', sampleRate: 48_000, sessionId: 'session-a' };
}

function transcriptRecord(id) {
  return { id, text: 'hello', createdAt: new Date().toISOString(), durationMs: 500, providerId: 'groq-whisper-turbo', timings: { recordingMs: 500, blobReadyMs: 0, uploadMs: 0, stopToTranscriptMs: 10 }, audio: { mimeType: 'audio/wav', byteSize: 1024 }, insertionMode: 'copied', source: 'desktop' };
}

function echoSnapshot(state) {
  return { activeProviderId: 'groq-whisper-turbo', activeShortcut: 'Fn', mode: 'desktop', state };
}

function deferred() {
  let resolve;
  const promise = new Promise((resolveValue) => { resolve = resolveValue; });
  return { promise, resolve };
}

async function waitFor(predicate) {
  for (let attempt = 0; attempt < 20; attempt += 1) {
    if (predicate()) return;
    await Promise.resolve();
  }
  throw new Error('Condition was not met');
}

test('delivery and transcript publication wait for the one final native result', async () => {
  const pending = deferred();
  const harness = createHarness({ transcribe: () => pending.promise });
  const stopping = harness.controller.stop();
  await waitFor(() => harness.proofs.length === 1);
  expect(harness.transcripts).toEqual([]);
  expect(harness.delivered).toEqual([]);
  expect(harness.applied).toEqual([]);
  pending.resolve(completion('capture-intent', 11));
  await stopping;
  expect(harness.transcripts).toEqual(['transcript-capture-intent']);
  expect(harness.delivered).toEqual(['transcript-capture-intent']);
  expect(harness.applied).toEqual([11]);
});

test('cancel during capture prevents final STT and delivery', async () => {
  let cancelled = false;
  const harness = createHarness({ capture: {
    async cancel() { cancelled = true; },
    async release() { return cancelled ? { status: 'cancelled' } : { status: 'captured', artifact: artifact(), intentId: 'capture-intent' }; }
  } });
  await harness.controller.start();
  await harness.controller.cancel();
  await harness.controller.stop();
  expect(harness.proofs).toEqual([]);
  expect(harness.transcripts).toEqual([]);
  expect(harness.delivered).toEqual([]);
});

// Keep: the notice is about a text that arrived, so it comes after the delivery and after the fallback's own message, once.
// Without a delivery, or for a dictation that is no longer the newest, there is nothing to say.
test('a correction notice follows the delivery of the newest dictation only', async () => {
  const notice = ['timeout', 'transcript-capture-intent', 'capture-intent'];
  for (const deliveredAs of ['pasted', 'copied', undefined]) {
    const harness = createHarness({ deliveredAs, completion: { correctionNotice: 'timeout' } });
    await harness.controller.stop();
    expect(harness.notices).toEqual(deliveredAs ? [notice] : []);
  }

  const fallback = completion('capture-intent', 7);
  fallback.transcript.fallbackFrom = 'groq-whisper-turbo';
  const local = createHarness({ transcribe: () => ({ ...fallback, correctionNotice: 'timeout' }) });
  await local.controller.stop();
  expect(local.notices).toEqual(['fallback', notice]);

  const plain = createHarness();
  await plain.controller.stop();
  expect(plain.notices).toEqual([]);

  const pending = deferred();
  const older = createHarness({ transcribe: () => pending.promise });
  const stopping = older.controller.stop();
  await waitFor(() => older.proofs.length === 1);
  await older.controller.start();
  pending.resolve({ ...completion('capture-intent', 7), correctionNotice: 'skipped' });
  await stopping;
  expect([older.delivered, older.notices]).toEqual([['transcript-capture-intent'], []]);
});

// Keep: a capture that another one of the same dictation replaced has lost the screen, and nothing else. Its text still goes out,
// and what fails is reported until the user begins another dictation.
test('what a replaced capture ends with goes out without the name of the dictation or its notices, but with its errors', async () => {
  const isReplaced = proof => proof.sessionId === 'session-a';
  const answer = completion('capture-intent', 7);
  answer.transcript.fallbackFrom = 'groq-whisper-turbo';
  const cause = new Error('synthetic report'), failure = new Error('synthetic failure');
  for (const isOlder of [false, true]) {
    const settled = [], errors = [];
    const options = { isReplaced, onSettled: (...args) => settled.push(args), onPersistenceError: () => errors.push('history'),
      onDeliveryReportError: error => errors.push(error) };
    const end = async (answers, overrides) => {
      const pending = deferred();
      const harness = createHarness({ ...options, ...overrides, transcribe: () => pending.promise.then(answers) });
      const stopping = harness.controller.stop().catch(error => { errors.push(error); });
      await waitFor(() => harness.proofs.length === 1);
      if (isOlder) await harness.controller.start();
      pending.resolve();
      await stopping;
      return harness;
    };
    const works = await end(() => ({ ...answer, persistence: { saved: false }, correctionNotice: 'timeout' }));
    expect([works.delivered, works.completionIdentities, works.notices]).toEqual([['transcript-capture-intent'], [undefined], []]);
    await end(() => answer, { delivery: createTranscriptDeliveryQueue({ async deliver() { throw new DeliveryReportError('pasted', cause); } }) });
    await end(() => { throw failure; });
    expect([isOlder, errors]).toEqual([isOlder, isOlder ? [] : ['history', cause, failure]]);
    // Whoever hears of an end can tell which capture it was.
    expect(settled).toEqual(['completed', 'completed', 'cleared', 'cleared'].map(phase => ['capture-intent', phase, 'session-a']));
  }
});
