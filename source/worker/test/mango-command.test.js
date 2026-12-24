'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { buildMangoInvocation } = require('../src/mango-command.js');

test('forwards the five launcher-supported Mango operations unchanged', () => {
  assert.deepEqual(buildMangoInvocation(['download-manifest', '230411', '3355344869077358827']), {
    ok: true,
    args: ['download-manifest', '230411', '3355344869077358827'],
  });
  assert.deepEqual(buildMangoInvocation(['to-json', '230411', '3355344869077358827']), {
    ok: true,
    args: ['to-json', '230411', '3355344869077358827'],
  });
  assert.deepEqual(buildMangoInvocation(['verify-chunks', '230411']), {
    ok: true,
    args: ['verify-chunks', '230411'],
  });
  assert.deepEqual(buildMangoInvocation(['get-depot-key', '230411']), {
    ok: true,
    args: ['get-depot-key', '230411'],
  });
  assert.deepEqual(
    buildMangoInvocation([
      'download-and-install',
      '230411',
      '3355344869077358827',
      'E:\\OpenWFLauncher\\staging\\44.1.4.1',
    ]),
    {
      ok: true,
      args: [
        'download-and-install',
        '230411',
        '3355344869077358827',
        'E:\\OpenWFLauncher\\staging\\44.1.4.1',
      ],
    },
  );
});

test('rejects unknown Mango tools such as the local HTTP cache server', () => {
  for (const command of ['lancache', 'to-torrent', 'to-hashdeep-auditfile', '--help', '']) {
    const result = buildMangoInvocation([command]);
    assert.equal(result.ok, false);
    assert.match(result.error, /Unsupported Mango command/);
  }
});

test('rejects non-numeric identifiers and unexpected extra arguments', () => {
  assert.equal(buildMangoInvocation(['download-manifest', '23o411', '3355344869077358827']).ok, false);
  assert.equal(buildMangoInvocation(['download-manifest', '230411', '3355344869077358827', 'extra']).ok, false);
  assert.equal(buildMangoInvocation(['download-and-install', '230411', '3355344869077358827']).ok, false);
  assert.equal(buildMangoInvocation(['get-depot-key', '23o411']).ok, false);
  assert.equal(buildMangoInvocation(['get-depot-key', '230411', 'extra']).ok, false);
  assert.equal(buildMangoInvocation(['get-depot-key']).ok, false);
  assert.equal(buildMangoInvocation(['download-and-install', '230411', '3355344869077358827', 'E:\\x', '--lancache']).ok, false);
});

test('requires an absolute Windows install directory without parent traversal', () => {
  const base = ['download-and-install', '230411', '3355344869077358827'];
  for (const installDirectory of ['install', '.\\install', 'E:relative', 'E:\\OpenWF\\..\\live', '/tmp/install', '']) {
    const result = buildMangoInvocation([...base, installDirectory]);
    assert.equal(result.ok, false, installDirectory);
    assert.match(result.error, /install directory/i);
  }
});

test('accepts forward slashes in a reviewed absolute Windows path', () => {
  const result = buildMangoInvocation([
    'download-and-install',
    '230411',
    '3355344869077358827',
    'E:/OpenWFLauncher/cache/mango',
  ]);
  assert.equal(result.ok, true);
});

test('get-depot-key uses Mango cache privately and never prints the key', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'openwf-key-smoke-'));
  try {
    const depot = path.join(root, 'depot', '230411');
    const fakeFixtureKey = 'ab'.repeat(32);
    fs.mkdirSync(depot, { recursive: true });
    fs.writeFileSync(path.join(depot, 'key.txt'), fakeFixtureKey);
    const wrapper = path.resolve(__dirname, '..', 'src', 'run-mango.js');
    const result = spawnSync(process.execPath, [wrapper, 'get-depot-key', '230411'], {
      cwd: root,
      encoding: 'utf8',
      timeout: 10000,
    });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stdout, '');
    assert.equal(fs.readFileSync(path.join(depot, 'key.txt'), 'utf8'), fakeFixtureKey);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});
