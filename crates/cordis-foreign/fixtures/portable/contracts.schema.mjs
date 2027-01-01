// Canonical versioned portable-contract schema. Generated artifacts must not edit this source.
export const PORTABLE_SCHEMA_VERSION = 'cordis.portable.contracts/1'

const record = (name, fields) => ({ kind: 'record', name, fields })
const variant = (name, cases) => ({ kind: 'variant', name, cases })
const enumType = (name, cases) => ({ kind: 'enum', name, cases })
const resource = (name, methods = []) => ({ kind: 'resource', name, methods })
const operation = (name, params, result) => ({ name, params, result })
const func = (name, params, result) => ({ kind: 'func', ...operation(name, params, result) })

const contractRecord = record('contract', [
  ['namespace', 'string'], ['package-name', 'string'], ['interface-name', 'string'],
  ['exact-version', 'string'], ['schema-sha256', 'list<u8>'],
])
const providerFailure = record('provider-failure', [['code', 'string'], ['message', 'string']])

export const portableAbi = {
  service: {
    name: 'portable-service',
    uses: [
      ['types', ['callback-id', 'value-packet']],
      ['context', ['context']],
      ['portable-capability', ['capability-owner', 'capability-reference', 'capability-stream-sender', 'capability-stream-receiver']],
    ],
    declarations: [
      contractRecord,
      providerFailure,
      variant('error', [
        ['unavailable', 'string'], ['contract-mismatch', 'string'], ['stale-generation', 'string'],
        ['stale-occurrence', 'string'], ['malformed-packet', 'string'], ['provider-failure', 'provider-failure'],
        ['provider-panicked', 'string'], ['duplicate-publication', 'string'],
        ['execution-domain-unbound', 'string'], ['execution-domain-reentry-unsupported', 'string'],
        ['adapter-error', 'string'],
      ]),
      resource('service-reference', [
        operation('invoke', [['request', 'value-packet']], 'result<value-packet, error>'),
        operation('invoke-call', [
          ['request', 'value-packet'], ['owners', 'list<own<capability-owner>>'],
          ['borrows', 'list<borrow<capability-reference>>'], ['senders', 'list<own<capability-stream-sender>>'],
          ['receivers', 'list<own<capability-stream-receiver>>'],
        ], 'call-result'),
      ]),
      variant('call-result', [
        ['success', 'value-packet'],
        ['refused', 'tuple<error, list<own<capability-owner>>, list<own<capability-stream-sender>>, list<own<capability-stream-receiver>>>'],
      ]),
      func('resolve', [['ctx', 'borrow<context>'], ['service', 'string'], ['contract', 'contract']], 'result<own<service-reference>, error>'),
      func('provide', [['ctx', 'borrow<context>'], ['service', 'string'], ['contract', 'contract'], ['callback', 'callback-id']], 'result<_, error>'),
    ],
  },
  capability: {
    name: 'portable-capability',
    uses: [['types', ['callback-id', 'value-packet']], ['context', ['context']]],
    declarations: [
      contractRecord,
      providerFailure,
      variant('error', [
        ['contract-mismatch', 'string'], ['stale-generation', 'string'], ['stale-owner-generation', 'string'],
        ['stale-destination-generation', 'string'], ['stale-occurrence', 'string'],
        ['duplicate-owned-claim', 'string'], ['missing-owned-claim', 'string'], ['foreign-runtime', 'string'],
        ['malformed-packet', 'string'], ['provider-failure', 'provider-failure'], ['provider-panicked', 'string'],
        ['stream-closed', 'string'], ['credit-overflow', 'string'], ['identity-exhausted', 'string'],
        ['transfer-exhausted', 'string'], ['cleanup', 'string'], ['execution-domain-unbound', 'string'],
        ['execution-domain-reentry-unsupported', 'string'], ['adapter-error', 'string'],
      ]),
      resource('capability-owner', [
        operation('borrow-reference', [], 'result<own<capability-reference>, error>'),
        operation('release', [], 'result<_, error>'),
      ]),
      resource('capability-reference', [
        operation('start', [['request', 'value-packet']], 'result<own<capability-operation>, error>'),
        operation('open-stream', [['initial-credit', 'u32']], 'result<tuple<own<capability-stream-sender>, own<capability-stream-receiver>>, error>'),
      ]),
      resource('capability-operation', [
        operation('await-result', [], 'result<value-packet, error>'),
        operation('cancel', [], 'result<_, error>'),
      ]),
      resource('capability-stream-sender', [
        operation('send', [['item', 'value-packet']], 'result<_, error>'),
      ]),
      resource('capability-stream-receiver', [
        operation('receive', [], 'result<option<value-packet>, error>'),
        operation('grant', [['credit', 'u32']], 'result<_, error>'),
        operation('close', [], 'result<_, error>'),
      ]),
      func('issue', [['ctx', 'borrow<context>'], ['contract', 'contract'], ['callback', 'callback-id']], 'result<own<capability-owner>, error>'),
    ],
  },
  event: {
    name: 'portable-event',
    uses: [
      ['types', ['callback-id', 'guest-error', 'value-packet']],
      ['context', ['context']],
      ['portable-service', ['contract']],
    ],
    declarations: [
      record('event-contract', [['name', 'string'], ['args', 'contract'], ['output', 'contract']]),
      variant('query-outcome', [['unanswered'], ['answer', 'value-packet']]),
      enumType('invocation-kind', ['returned-error', 'panic']),
      resource('invocation-receipt'),
      func('consume-invocation-receipt', [['receipt', 'own<invocation-receipt>']], 'u32'),
      record('invocation-failure', [
        ['kind', 'invocation-kind'], ['diagnostic', 'string'], ['code', 'option<string>'],
        ['message', 'option<string>'], ['occurrence', 'option<own<invocation-receipt>>'],
      ]),
      record('codec-failure', [['code', 'string'], ['message', 'string']]),
      variant('continuation-error', [
        ['already-used'], ['invalid-packet', 'string'], ['invocation-failure', 'invocation-failure'],
        ['codec-failure', 'codec-failure'], ['adapter-error', 'string'],
      ]),
      variant('around-error', [['guest', 'guest-error'], ['continuation', 'continuation-error']]),
      resource('continuation', [
        operation('call', [['args', 'value-packet']], 'result<value-packet, continuation-error>'),
      ]),
      variant('waterfall-outcome', [
        ['success', 'value-packet'], ['failure', 'guest-error'], ['panic', 'string'],
      ]),
      resource('waterfall-suspension', [
        operation('resume', [['outcome', 'waterfall-outcome']], 'result<value-packet, error>'),
      ]),
      variant('listener-registration-error', [['already-removed'], ['stale-generation']]),
      resource('listener-registration', [
        operation('remove', [], 'result<_, listener-registration-error>'),
      ]),
      record('waterfall-tail', [['suspension', 'own<waterfall-suspension>'], ['args', 'value-packet']]),
      variant('error', [
        ['contract-mismatch', 'string'], ['stale-generation', 'string'], ['invalid-packet', 'string'],
        ['invocation-failure', 'invocation-failure'], ['codec-failure', 'codec-failure'],
        ['already-used'], ['adapter-error', 'string'],
      ]),
      func('query', [['ctx', 'borrow<context>'], ['contract', 'event-contract'], ['args', 'value-packet']], 'result<query-outcome, error>'),
      func('start-waterfall', [['ctx', 'borrow<context>'], ['contract', 'event-contract'], ['args', 'value-packet']], 'result<waterfall-tail, error>'),
      func('register-query', [['ctx', 'borrow<context>'], ['contract', 'event-contract'], ['callback', 'callback-id']], 'result<own<listener-registration>, error>'),
      func('register-observer', [['ctx', 'borrow<context>'], ['contract', 'event-contract'], ['callback', 'callback-id']], 'result<own<listener-registration>, error>'),
      func('register-mapper', [['ctx', 'borrow<context>'], ['contract', 'event-contract'], ['callback', 'callback-id']], 'result<own<listener-registration>, error>'),
      func('register-around', [['ctx', 'borrow<context>'], ['contract', 'event-contract'], ['callback', 'callback-id']], 'result<own<listener-registration>, error>'),
    ],
  },
}

export const echoContract = {
  service: 'cordis.test.generated.echo', namespace: 'cordis.test', package: 'generated', interface: 'echo', version: '1.0.0',
  request: { text: 'string', suffix: 'bytes' }, response: { text: 'string', bytes: 'bytes' },
  matrixPayload: { variant: { matrix: { record: { text: 'string', bytes: 'bytes' } } } },
  streamControl: {
    service: 'cordis.test.generated.stream-control', namespace: 'cordis.test', package: 'generated', interface: 'stream-control', version: '1.0.0',
    protocol: {
      bootstrap: { owners: 1, borrows: 1, senders: 0, receivers: 0 },
      control: { owners: 0, borrows: 0, senders: 0, receivers: 0 },
      destination: { owners: 1, borrows: 1, senders: 1, receivers: 0 },
      sourceRetains: 'receiver', destinationReceives: 'sender',
    },
  },
  callbackLedger: {
    service: 'cordis.test.generated.callback-ledger', namespace: 'cordis.test', package: 'generated', interface: 'callback-ledger', version: '1.0.0',
    request: { sourceIdentity: 'string' },
    response: { sequence: { record: { sourceIdentity: 'string', endpointRole: 'string', invocationIdentity: 'string', ordinal: 'u64' } } },
  },
  capabilities: {
    owner: { service: 'cordis.fixture.capability.echo', namespace: 'cordis.fixture', package: 'capability', interface: 'echo', version: '1.0.0', abi: 'capability' },
    borrow: { service: 'cordis.fixture.capability.borrow', namespace: 'cordis.fixture', package: 'capability', interface: 'borrow', version: '1.0.0', abi: 'capability' },
    stream: { service: 'cordis.fixture.capability.stream', namespace: 'cordis.fixture', package: 'capability', interface: 'stream', version: '1.0.0', abi: 'capability' },
  },
}

const lookupSide = (interfaceName, forbiddenExact) => ({
  namespace: 'cordis.test', package: 'events', interface: interfaceName, version: '1.0.0',
  schema: { kind: 'text', ...(forbiddenExact ? { forbiddenExact } : {}) },
  errors: {
    shape: { code: interfaceName.endsWith('args') ? 'lookup/invalid-args' : 'lookup/invalid-output', message: interfaceName.endsWith('args') ? 'expected text Event arguments' : 'expected text Event output' },
    ...(forbiddenExact ? { forbiddenExact: { code: 'lookup/invalid-output', message: 'output violates the generated schema' } } : {}),
  },
})

export const lookupEvents = { events: [
  { rustType: 'Lookup', name: 'cordis.test.lookup', args: lookupSide('lookup-args'), output: lookupSide('lookup-output', 'invalid-output') },
  { rustType: 'IncompatibleLookup', name: 'cordis.test.lookup', args: lookupSide('other-args'), output: lookupSide('lookup-output', 'invalid-output') },
] }
