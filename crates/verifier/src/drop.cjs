'use strict';
// Loaded into every Vitest test worker with --require, before any test code runs. The
// runner stays root and writes the report to a directory only root can open; each test
// worker gives up root for the worker's uid here, so the candidate's tests and code
// cannot rewrite the report, signal the runner or write to its output.
const { isMainThread } = require('node:worker_threads');
// A thread shares its process's uid. A thread in a test worker that already gave up root
// (a test that starts a Worker) is fine; a thread in the root runner (the threads pool)
// would run tests as root, so it is refused.
if (!isMainThread) {
  if (process.getuid() === 0 || process.geteuid() === 0) {
    throw new Error('factory: tests must run in the forks pool, not in threads');
  }
  return;
}
if (process.getuid() === 0) {
  process.setgroups([]);
  process.setgid(__WORKER_UID__);
  process.setuid(__WORKER_UID__);
}
if (process.getuid() === 0 || process.geteuid() === 0 || process.getgid() === 0) {
  throw new Error('factory: a test worker still runs as root');
}
