#!/usr/bin/env node
'use strict';

const fs = require('node:fs');
const path = require('node:path');
const { buildMangoInvocation } = require('./mango-command.js');

// The Rust application starts this script with cwd set to the operation's
// working directory and passes validated paths. Mango stores its manifest,
// download chunk cache, and depot key under that working directory.
const invocation = buildMangoInvocation(process.argv.slice(2));
if (!invocation.ok) {
  console.error(`openwf-worker: ${invocation.error}`);
  process.exit(2);
}

const packageJson = require.resolve('steam-manifest-tools/package.json');
const mangoPath = path.join(path.dirname(packageJson), 'mango.js');

if (invocation.args[0] === 'get-depot-key') {
  // Mango's download-manifest only fetches metadata and to-json only asks for
  // the key when filenames are encrypted. Use Mango's own provider to cache
  // depot/<id>/key.txt. Never print the key: Rust reads that official cache
  // file privately and stdout/stderr are mirrored into the support log.
  const depotId = invocation.args[1];
  const keyPath = path.join(process.cwd(), 'depot', depotId, 'key.txt');

  async function flushCachedKey() {
    const deadline = Date.now() + 5000;
    let lastError = new Error('depot key cache was not written completely');
    while (Date.now() < deadline) {
      try {
        const contents = fs.readFileSync(keyPath, 'utf8').trim();
        if (/^[0-9a-fA-F]{64}$/.test(contents)) {
          // Upstream starts writeFile without awaiting it. Wait until the
          // complete key is visible, then fsync the cache file before exit.
          const handle = await fs.promises.open(keyPath, 'r+');
          try {
            await handle.sync();
          } finally {
            await handle.close();
          }
          return;
        }
        lastError = new Error('depot key cache is not a 64-character hexadecimal key');
      } catch (error) {
        lastError = error;
      }
      await new Promise((resolve) => setTimeout(resolve, 25));
    }
    throw lastError;
  }

  (async () => {
    try {
      const { fetchDepotKey } = require('steam-manifest-tools/lib.js');
      await fetchDepotKey(depotId);
      await flushCachedKey();
    } catch (error) {
      console.error(`openwf-worker: depot key lookup failed: ${error instanceof Error ? error.message : String(error)}`);
      process.exit(1);
    }
  })();
} else {
  // Run the official entry point in this same process, not as a grandchild.
  // Stopping the launcher's worker process therefore also stops Mango; there is
  // no detached Node child left behind if a download is cancelled.
  process.argv = [process.execPath, mangoPath, ...invocation.args];
  require(mangoPath);
}
