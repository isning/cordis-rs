import fs from 'node:fs'
import {execFileSync} from 'node:child_process'
import {createHash} from 'node:crypto'
import {installSupervisorSignalHandlers, runSupervised, verifyProcessGroupSupervisor} from './fault-process-supervisor.mjs'
import {assertionOwners, validateEvidence, validateSupervisorEvidence, ids, facts, requiredInputPaths, supervisorFacts} from './fault-stage-evidence.mjs'
const dir = process.env.CORDIS_FAULT_EVIDENCE_DIR ?? 'target/conformance/fault-isolation'
fs.mkdirSync(dir, {recursive:true})
const receiptPath = `${dir}/receipt.json`
// Invalidate success before parsing any startup inputs.
if (fs.existsSync(receiptPath)) fs.unlinkSync(receiptPath)
const logPath = `${dir}/focused.log`
const logFd = fs.openSync(logPath, 'w')
const digest = data => createHash('sha256').update(data).digest('hex')
let phase = 'startup', sourceRevision = 'unresolved', inputs = {}, observedOwnerTests = [], observedSupervisorFacts = [], supervisorEvidence = null
function write(status, terminal, diagnostic) {
  fs.fsyncSync(logFd)
  const logSha256 = digest(fs.readFileSync(logPath))
  const owners = status === 'pass' ? assertionOwners(observedOwnerTests) : null
  fs.writeFileSync(receiptPath, JSON.stringify({schemaVersion:1,ticket:'T107',status,sourceRevision,
    inputs,logPath,logSha256,observedOwnerTests,
    terminalFacts:status === 'pass' ? facts : [], observedSupervisorFacts, supervisorEvidence, terminal,
    assertions:ids.map(id => ({
      id,status,ownerTests:owners?.[id] ?? [],
      ...(owners ? {ownerTest:owners[id].join(', '),logPath,logSha256} : {}),
    })),
    ...(status === 'fail' ? {failure:{phase,terminal,diagnostic}} : {}),
  },null,2)+'\n')
}
installSupervisorSignalHandlers(({signal,terminal}) => write('fail',terminal,`runner received ${signal}`))
try {
  sourceRevision = execFileSync('git',['rev-parse','HEAD'],{encoding:'utf8',timeout:5000}).trim()
  const inventory = JSON.parse(fs.readFileSync('scripts/fault-owner-tests.json'))
  for (const path of requiredInputPaths) inputs[path] = digest(fs.readFileSync(path))
  if (process.env.T107_INJECT_FAILURE) throw new Error('injected startup failure')
  phase = 'supervisor-self-test'
  const supervisorLog = await verifyProcessGroupSupervisor()
  supervisorEvidence = {logPath:supervisorLog,logSha256:digest(fs.readFileSync(supervisorLog))}
  validateSupervisorEvidence(supervisorEvidence)
  observedSupervisorFacts = [...supervisorFacts]
  phase = 'focused-and-adjacent'
  await runSupervised(process.env.T107_COMMAND ?? 'cargo', process.env.T107_COMMAND ? JSON.parse(process.env.T107_ARGS ?? '[]') : ['test','--offline','--locked','-p','cordis-core','--features','internal-api experimental-foreign',...Object.keys(inventory).flatMap(t => ['--test',t]),'--','--show-output','--test-threads=1'], {logFd,timeoutMs:Number(process.env.T107_TIMEOUT_MS ?? 180000),terminationGraceMs:1000,killWaitMs:5000})
  phase = 'evidence-validation'
  observedOwnerTests = validateEvidence(fs.readFileSync(logPath,'utf8'))
  write('pass','completed-descendants-drained')
} catch (error) {
  write('fail',error.terminal ?? (phase === 'evidence-validation' ? 'completed-with-invalid-evidence' : 'runner-error-no-child-process'),error.message)
  process.exitCode = 1
} finally { fs.closeSync(logFd) }
