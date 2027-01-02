import { readFile, writeFile } from 'node:fs/promises'
import { setTimeout } from 'node:timers/promises'

const data = new URL('./idle-data.txt', import.meta.url)
const server = Bun.serve({
  hostname: '127.0.0.1',
  port: 0,
  async fetch() {
    await setTimeout(20)
    return new Response(await readFile(data))
  },
})
await writeFile(new URL('./idle.port', import.meta.url), String(server.port))
