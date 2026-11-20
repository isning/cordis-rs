import 'cordis';
import { fetch, Request, Response, Headers } from 'undici';

export const name = 'carrier';
export const inject = [];
export async function apply() {
  async function readReader(reader) {
    const bytes = [];
    for (;;) {
      const result = await reader.read();
      if (result.done) return String.fromCharCode(...bytes);
      bytes.push(...result.value);
    }
  }
  const origin = __cordisT056AcceptanceOrigin();
  const response = await fetch(origin + '/chunks', { method: 'PATCH', headers: { 'x-cordis-test': 'arbitrary' }, body: 'request-body' });
  const reader = response.body.getReader();
  const chunks = [];
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    chunks.push(...value);
  }
  const pre = new AbortController();
  pre.abort();
  let preAbort = false;
  try { await fetch(origin + '/chunks', { signal: pre.signal }); } catch (error) { preAbort = error.name === 'AbortError'; }
  let propagated = false;
  try { await fetch('http://127.0.0.1:1/network-error'); } catch (error) { propagated = error instanceof TypeError; }
  let invalidRequest = false;
  try { await fetch('http://['); } catch (error) { invalidRequest = error instanceof TypeError; }
  const textResult = await (await fetch(origin + '/text')).text();
  const arrayBufferResult = String.fromCharCode(...new Uint8Array(await (await fetch(origin + '/array-buffer')).arrayBuffer()));
  const cloneSource = await fetch(origin + '/clone');
  const clone = cloneSource.clone();
  const cloneResults = await Promise.all([cloneSource.text(), clone.text()]);
  const teeSource = await fetch(origin + '/tee');
  const teeBranches = teeSource.body.tee();
  const teeResults = await Promise.all(teeBranches.map(branch => new Response(branch).text()));
  const pipeSource = await fetch(origin + '/pipe');
  const pipeChunks = [];
  await pipeSource.body.pipeTo(new WritableStream({ write(chunk) { pipeChunks.push(...chunk); } }));
  const failedPipeResponse = await fetch(origin + '/slow');
  let failedPipe = false;
  try {
    await failedPipeResponse.body.pipeTo(new WritableStream({ write() { throw new Error('default destination failed'); } }));
  } catch { failedPipe = true; }
  const lockedDestinationResponse = await fetch(origin + '/locked-destination');
  const lockedDestination = new WritableStream();
  const destinationWriter = lockedDestination.getWriter();
  let lockedDestinationRejected = false;
  try { await lockedDestinationResponse.body.pipeTo(lockedDestination); } catch (error) { lockedDestinationRejected = error instanceof TypeError; }
  destinationWriter.releaseLock();
  const lockedDestinationResult = await readReader(lockedDestinationResponse.body.getReader());
  const iteratorChunks = [];
  for await (const chunk of (await fetch(origin + '/async-iterator')).body) iteratorChunks.push(...chunk);
  const valuesChunks = [];
  const values = (await fetch(origin + '/values')).body.values();
  for (;;) {
    const result = await values.next();
    if (result.done) break;
    valuesChunks.push(...result.value);
  }
  const piped = (await fetch(origin + '/pipe-through')).body.pipeThrough(new TransformStream({
    transform(chunk, controller) { controller.enqueue(chunk); },
  }));
  const pipeThroughResult = await new Response(piped).text();
  const failedThrough = (await fetch(origin + '/pipe-through-failure')).body.pipeThrough(new TransformStream({
    transform() { throw new Error('transform failed'); },
  }));
  let failedThroughRejected = false;
  try { await new Response(failedThrough).text(); } catch { failedThroughRejected = true; }
  const sourceErrorThrough = (await fetch(origin + '/source-error')).body.pipeThrough(new TransformStream());
  let sourceErrorThroughRejected = false;
  try { await new Response(sourceErrorThrough).text(); } catch { sourceErrorThroughRejected = true; }
  const byobResponse = await fetch(origin + '/byob');
  const byobReader = byobResponse.body.getReader({ mode: 'byob' });
  const byobChunks = [];
  for (;;) {
    const result = await byobReader.read(new Uint8Array(16));
    if (result.done) break;
    byobChunks.push(...result.value);
  }
  const metadataResponse = await fetch(origin + '/metadata');
  const metadata = {
    status: metadataResponse.status,
    statusText: metadataResponse.statusText,
    url: metadataResponse.url,
    redirected: metadataResponse.redirected,
    type: metadataResponse.type,
  };
  let immutableHeaders = false;
  try { metadataResponse.headers.set('x-mutated', 'no'); } catch (error) { immutableHeaders = error instanceof TypeError; }
  await metadataResponse.body.cancel();
  let convenienceErrorRejected = false;
  try { await (await fetch(origin + '/source-error')).text(); } catch { convenienceErrorRejected = true; }
  const directCancelResponse = await fetch(origin + '/slow');
  await directCancelResponse.body.cancel('test cancel');
  const releaseResponse = await fetch(origin + '/delayed-first');
  const releaseReader = releaseResponse.body.getReader();
  const pendingRead = releaseReader.read();
  let releaseSucceeded = false;
  try { releaseReader.releaseLock(); releaseSucceeded = true; } catch {}
  const releaseChunks = [];
  try {
    const result = await pendingRead;
    if (!result.done) releaseChunks.push(...result.value);
  } catch {}
  if (!releaseSucceeded) releaseReader.releaseLock();
  const reacquired = releaseResponse.body.getReader();
  for (;;) {
    const result = await reacquired.read();
    if (result.done) break;
    releaseChunks.push(...result.value);
  }
  const lockedCancelResponse = await fetch(origin + '/locked-cancel');
  const lockedCancelReader = lockedCancelResponse.body.getReader();
  let lockedCancelRejected = false;
  try { await lockedCancelResponse.body.cancel(); } catch (error) { lockedCancelRejected = error instanceof TypeError; }
  const lockedCancelResult = await readReader(lockedCancelReader);
  const lockedTextResponse = await fetch(origin + '/locked-text');
  const lockedTextReader = lockedTextResponse.body.getReader();
  let lockedTextRejected = false;
  try { await lockedTextResponse.text(); } catch (error) { lockedTextRejected = error instanceof TypeError; }
  const lockedTextResult = await readReader(lockedTextReader);
  const preventPipeResponse = await fetch(origin + '/slow');
  let preventPipeRejected = false;
  try {
    await preventPipeResponse.body.pipeTo(new WritableStream({ write() { throw new Error('destination failed'); } }), { preventCancel: true });
  } catch { preventPipeRejected = true; }
  const preventPipeResult = await readReader(preventPipeResponse.body.getReader());
  const preventThroughResponse = await fetch(origin + '/slow');
  const preventThroughOutput = preventThroughResponse.body.pipeThrough(new TransformStream(), { preventCancel: true });
  const preventThroughReader = preventThroughOutput.getReader();
  await preventThroughReader.read();
  await preventThroughReader.cancel();
  await new Promise(resolve => setTimeout(resolve, 0));
  const preventThroughResult = await readReader(preventThroughResponse.body.getReader());
  const throwResponse = await fetch(origin + '/slow');
  const throwingIterator = throwResponse.body.values({ preventCancel: true });
  const iteratorThrowShape = typeof throwingIterator.throw;
  await throwingIterator.next();
  let iteratorThrowRejected = false;
  try { await throwingIterator.throw(new Error('iterator throw')); } catch { iteratorThrowRejected = true; }
  await throwingIterator.return();
  const iteratorThrowResult = await readReader(throwResponse.body.getReader());
  const hostPath = process.env.PATH;
  process.env.CORDIS_T056_LOCAL = 'mutable';
  const hostEnv = typeof hostPath === 'string' && process.env.CORDIS_T056_LOCAL === 'mutable';
  delete process.env.CORDIS_T056_LOCAL;
  const hostEnvDeleted = !('CORDIS_T056_LOCAL' in process.env);
  const mid = new AbortController();
  const midResponse = await fetch(origin + '/slow', { signal: mid.signal });
  const midReader = midResponse.body.getReader();
  const first = await midReader.read();
  mid.abort();
  let midAbort = false;
  try { await midReader.read(); } catch (error) { midAbort = error.name === 'AbortError'; }
  globalThis.__cordisPackageServiceProbe = () => ({
    carrierText: String.fromCharCode(...chunks),
    bodyUsed: response.bodyUsed,
    preAbort, propagated, invalidRequest, midAbort,
    textResult, arrayBufferResult, cloneResults, teeResults,
    pipeResult: String.fromCharCode(...pipeChunks),
    failedPipe, lockedDestinationRejected, lockedDestinationResult,
    iteratorResult: String.fromCharCode(...iteratorChunks),
    valuesResult: String.fromCharCode(...valuesChunks),
    pipeThroughResult,
    failedThroughRejected, sourceErrorThroughRejected,
    byobResult: String.fromCharCode(...byobChunks),
    metadata, immutableHeaders, convenienceErrorRejected,
    releaseResult: String.fromCharCode(...releaseChunks),
    lockedCancelRejected, lockedCancelResult,
    lockedTextRejected, lockedTextResult,
    preventPipeRejected, preventPipeResult,
    preventThroughResult,
    iteratorThrowShape, iteratorThrowRejected, iteratorThrowResult,
    hostEnv: hostEnv && hostEnvDeleted,
    requestMethod: response.headers.get('x-request-method'),
    requestHeader: response.headers.get('x-request-header'),
    requestBody: response.headers.get('x-request-body'),
    firstChunk: String.fromCharCode(...first.value),
    sameContract: fetch === globalThis.fetch && Request === globalThis.Request && Response === globalThis.Response && Headers === globalThis.Headers,
  });
}
