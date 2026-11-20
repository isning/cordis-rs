if (Object.hasOwn(process.env, 'R5_SCENARIO')) {
  throw new Error('R5_SCENARIO must be unset for the exact package suite')
}
