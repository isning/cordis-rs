export async function run() {
  const trace = []
  const params = new URLSearchParams('a=1&a=2&space=x+y')
  const url = new URL('../next?x=1', 'https://example.test/base/path')
  url.searchParams.append('x', '2')
  trace.push(['url', url.href, params.getAll('a'), params.get('space')])

  const reason = new Error('t055-abort')
  const controller = new AbortController()
  let eventSignal
  let events = 0
  controller.signal.addEventListener('abort', event => {
    events += 1
    eventSignal = event.target
  }, { once: true })
  controller.abort(reason)
  controller.abort(new Error('ignored'))
  trace.push(['abort', controller.signal.aborted, controller.signal.reason === reason,
    eventSignal === controller.signal, events])

  queueMicrotask(() => trace.push(['microtask']))
  Promise.resolve().then(() => trace.push(['promise']))
  const cancelled = setTimeout(() => trace.push(['cancelled']), 1000)
  cancelled.unref()
  clearTimeout(cancelled)
  await new Promise(resolve => setTimeout(() => {
    trace.push(['timer'])
    queueMicrotask(() => trace.push(['timer-microtask']))
    resolve()
  }, 0))
  return trace
}

export async function runMicrotaskFailure() {
  queueMicrotask(() => { throw new TypeError('t055 uncaught microtask') })
  await new Promise(resolve => setTimeout(resolve, 0))
}
