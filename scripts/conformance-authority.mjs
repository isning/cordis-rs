import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { readFile } from 'node:fs/promises'
import { resolve } from 'node:path'
import { isDeepStrictEqual } from 'node:util'

const sha256 = bytes => createHash('sha256').update(bytes).digest('hex')
const git = (root, ...args) => execFileSync('git', args, { cwd: root, encoding: 'utf8' }).trim()

// A staged integration and its eventual commit share the same tree identity.
export function assertEvidenceTree(root, expected) {
  const tree = git(root, 'write-tree')
  if ((expected && expected !== tree)
      || git(root, 'diff-files', '--name-only', '--ignore-submodules=none')
      || /^[a-zS] /m.test(git(root, 'ls-files', '-v'))
      || git(root, 'ls-files', '--others', '--exclude-standard')) {
    throw new Error('conformance worktree differs from the evidence tree')
  }
  return tree
}

export async function assertAuditedCases(root, semantic) {
  const bytes = await readFile(resolve(root, 'conformance/semantic-cases.json'))
  if (sha256(bytes) !== auditedCasesSha256
      || (semantic && !isDeepStrictEqual(semantic, JSON.parse(bytes)))) {
    throw new Error('audited semantic case definitions drift')
  }
  return auditedCasesSha256
}

const auditedCasesSha256 = '2a425439890818e0ebe062ea077e318ea4c24594372d1b0da1411a27014f63b0'
