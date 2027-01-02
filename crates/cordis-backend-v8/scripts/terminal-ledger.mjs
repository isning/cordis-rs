import { readFileSync as __readJsonSync } from 'node:fs'
const ledgerNames = JSON.parse(__readJsonSync(new URL('./terminal-ledger.json', import.meta.url), 'utf8'))

export { ledgerNames }
