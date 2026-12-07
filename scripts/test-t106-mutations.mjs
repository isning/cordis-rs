import fs from 'node:fs'
import {spawnSync} from 'node:child_process'
const source = fs.readFileSync('crates/cordis-core/tests/event_occurrences.rs', 'utf8')
const fixture = 'crates/cordis-core/tests/t106_negative_generated.rs'
const ownerFile = `${fixture}.owner`
const owner = process.env.T106_MUTATION_OWNER
if (!owner || fs.readFileSync(ownerFile, 'utf8') !== owner) {
  throw new Error('T106 mutation target is not owned by this verifier')
}
const run = async (text, args) => {
  if (fs.readFileSync(ownerFile, 'utf8') !== owner) {
    throw new Error('T106 mutation target ownership changed')
  }
  fs.writeFileSync(fixture, text)
  if (process.env.T106_MUTATION_HOLD_READY_FILE) {
    // Dedicated child only: the surviving verifier owns cleanup after group drain.
    fs.writeFileSync(process.env.T106_MUTATION_HOLD_READY_FILE, String(process.pid))
    await new Promise(() => { setInterval(() => {}, 1000) })
  }
  return spawnSync('cargo', ['test', '--offline', '--locked', '-p', 'cordis-core', '--features', 'internal-api', '--test', 't106_negative_generated', ...args], {encoding: 'utf8', timeout: 120000})
}
try {
  for (const [role, counter] of [['responder', 'responder_hits'], ['mapper', 'mapper_hits'], ['around', 'around_hits']]) {
    const start = source.indexOf('async fn concurrent_once_losses')
    const end = source.indexOf('#[tokio::test]', start)
    let body = source.slice(start, end)
    const options = [...body.matchAll(/ListenerOptions::default\(\).once\(\)/g)]
    const index = ['responder', 'mapper', 'around'].indexOf(role)
    const at = options[index].index
    body = body.slice(0, at) + 'ListenerOptions::default()' + body.slice(at + options[index][0].length)
    body = body.replace(`assert_eq!(${counter}.load(Ordering::SeqCst), 1);`, `assert_eq!(${counter}.load(Ordering::SeqCst), 1, "T106 once ${role}");`)
    body = body.replace('"T106 once arbitration"', '"T106 once responder"')
    const result = await run(source.slice(0, start) + body + source.slice(end), ['concurrent_once_losses_are_neutral_for_responder_mapper_and_around', '--', '--exact', '--nocapture'])
    if (result.status !== 101 || !(result.stdout + result.stderr).includes('panicked at') || !(result.stdout + result.stderr).includes(`T106 once ${role}`)) throw new Error(`missing ${role} negative control: ${result.stdout}${result.stderr}`)
    console.log(`T106 mutation rejected: once ${role}`)
  }
  const result = await run(source + `
async fn duplicate_next(next: cordis_core::event::Next<Flow>) {
    let _ = next.call(1).await;
    let _ = next.call(2).await;
}
`, ['--no-run'])
  const diagnostic = result.stdout + result.stderr
  if (result.status !== 101 || !diagnostic.includes('E0382') || !diagnostic.includes('next')) throw new Error(`second Next consumption was not rejected: ${diagnostic}`)
  console.log('T106 mutation rejected: second Next consumption E0382')
  console.log('T106 mutations rejected=4')
} finally {
  fs.unlinkSync(fixture)
}
