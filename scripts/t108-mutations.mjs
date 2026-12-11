import fs from 'node:fs'
import path from 'node:path'
import {spawn} from 'node:child_process'

export const controls = ['skip-after-failure', 'drop-failure', 'early-terminal']
const replace = (s, a, b) => {
  if (s.split(a).length !== 2) throw Error(`mutation anchor is not unique: ${a}`)
  return s.replace(a, b)
}
// Each invocation owns one exclusive directory and process group. Never clean
// another invocation's artifacts, including abandoned directories after SIGKILL.
export async function mutations(dir) {
  const owner = fs.mkdtempSync(path.resolve('target/t108-mutation-'))
  let child
  let interrupted = false
  const drain = () => {
    if (child?.pid) {
      try { process.kill(-child.pid, 'SIGKILL') } catch (e) { if (e.code !== 'ESRCH') throw e }
    }
  }
  const interrupt = () => {
    interrupted = true
    drain()
  }
  process.on('SIGINT', interrupt)
  process.on('SIGTERM', interrupt)
  const waitForDrain = async () => {
    drain()
    if (!child?.pid) return
    for (let attempt = 0; attempt < 500; attempt++) {
      try { process.kill(-child.pid, 0) } catch (e) { if (e.code === 'ESRCH') return; throw e }
      await new Promise(resolve => setTimeout(resolve, 10))
    }
    throw Error('process group did not drain; preserving owned artifacts')
  }
  const facts = []
  try {
    for (const name of controls) {
      const root = `${owner}/${name}`
      fs.cpSync('.', root, {recursive:true, filter: p => !['.git', 'target', '.codegraph'].includes(path.relative('.', p).split(path.sep)[0])})
      const source = `${root}/crates/cordis-core/src/effect_group.rs`
      let s = fs.readFileSync(source, 'utf8')
      const anchor = 'let completed = join_all(work.map(execute_cleanup)).await;'
      let assertion
      let fixture = fs.readFileSync('crates/cordis-core/tests/t108_cleanup_failures.rs', 'utf8')
      if (name === 'skip-after-failure') {
        // Reverse order is parked, success, panic, error. Stop after panic,
        // deliberately omitting the later returned-error child.
        s = replace(s, anchor, 'let completed = join_all(work.take(3).map(execute_cleanup)).await;')
        fixture = replace(fixture, 'for _ in 0..4 {', 'for _ in 0..3 {')
        assertion = 'T108 attempt-all'
      } else if (name === 'drop-failure') {
        s = replace(s, 'self.state.lock().report = Some(EffectGroupReport { failures });', 'failures.pop();\n        self.state.lock().report = Some(EffectGroupReport { failures });')
        assertion = 'T108 retained failures'
      } else {
        s = replace(s, anchor, 'tokio::spawn(async move { join_all(work.map(execute_cleanup)).await; });\n                let completed: Vec<crate::effect::ExecutedCleanup> = Vec::new();')
        assertion = 'T108 terminal barrier'
      }
      fs.writeFileSync(source, s)
      fs.writeFileSync(`${root}/crates/cordis-core/tests/t108_mutation.rs`, fixture)
      let log = ''
      const status = await new Promise((resolve, reject) => {
        child = spawn('cargo', ['test','--offline','--locked','-p','cordis-core','--all-features','--test','t108_mutation','--','--nocapture'], {cwd:root, detached:true, env:{...process.env,CARGO_TARGET_DIR:path.resolve('target/t108-mutation-build')}})
        child.stdout.on('data', b => { log += b })
        child.stderr.on('data', b => { log += b })
        const timer = setTimeout(() => { drain() }, 180000)
        child.once('error', error => {
          clearTimeout(timer)
          reject(error)
        })
        child.once('close', code => {
          clearTimeout(timer)
          resolve(code)
        })
      })
      await waitForDrain()
      fs.writeFileSync(`${dir}/${name}.log`, log)
      if (interrupted) throw Error('T108 mutation replay interrupted')
      if (status !== 101 || !log.includes(assertion) || !log.includes('test result: FAILED')) throw Error(`${name} missed intended assertion`)
      facts.push({name, assertion, status})
    }
    return facts
  } finally {
    try {
      await waitForDrain()
      fs.rmSync(owner, {recursive:true})
    } finally {
      process.removeListener('SIGINT', interrupt)
      process.removeListener('SIGTERM', interrupt)
    }
  }
}

if (process.argv[1]?.endsWith('/t108-mutations.mjs')) {
  const dir = process.argv[2] ?? 'target/production/T108/mutations'
  fs.mkdirSync(dir, {recursive:true})
  console.log(JSON.stringify(await mutations(dir), null, 2))
}
