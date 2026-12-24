'use strict';

// The launcher exposes only Mango operations it uses itself. In particular,
// this avoids passing arbitrary argv through to the upstream CLI or enabling
// its local-cache HTTP server. Mango itself is loaded from the pinned package.
const numericId = /^[0-9]+$/;

const usage = [
  'openwf-worker download-manifest <depot-id> <manifest-id>',
  'openwf-worker to-json <depot-id> <manifest-id>',
  'openwf-worker get-depot-key <depot-id>',
  'openwf-worker download-and-install <depot-id> <manifest-id> <absolute-install-dir>',
  'openwf-worker verify-chunks <depot-id>',
].join('\n');

function requireNumericId(value, name) {
  if (typeof value !== 'string' || !numericId.test(value)) {
    throw new Error(`${name} must contain digits only.`);
  }
  return value;
}

function requireAbsoluteWindowsDirectory(value) {
  if (typeof value !== 'string' || value.length === 0 || value.includes('\0')) {
    throw new Error('The install directory is required.');
  }
  // The launcher targets Windows x64. Mango resolves a relative install path
  // against its working directory, so accepting one would make staging escape
  // easy to miss. Require an absolute drive path such as E:\OpenWF\staging\x.
  if (!/^[A-Za-z]:[\\/]/.test(value) || value.split(/[\\/]/).includes('..')) {
    throw new Error('The install directory must be an absolute Windows path without parent traversal.');
  }
  return value;
}

/**
 * Validate and translate the launcher's narrow worker request into argv for
 * the official Mango CLI. Pure function so it can be tested without network,
 * filesystem, or spawning Node.
 */
function buildMangoInvocation(argv) {
  if (!Array.isArray(argv) || argv.length === 0) {
    return { ok: false, error: `Missing command.\n${usage}` };
  }

  const [command, ...args] = argv;
  try {
    switch (command) {
      case 'download-manifest':
      case 'to-json': {
        if (args.length !== 2) {
          throw new Error(`${command} expects a depot ID and manifest ID.`);
        }
        return {
          ok: true,
          args: [command, requireNumericId(args[0], 'depot ID'), requireNumericId(args[1], 'manifest ID')],
        };
      }
      case 'verify-chunks': {
        if (args.length !== 1) {
          throw new Error('verify-chunks expects a depot ID.');
        }
        return { ok: true, args: [command, requireNumericId(args[0], 'depot ID')] };
      }
      case 'get-depot-key': {
        if (args.length !== 1) {
          throw new Error('get-depot-key expects a depot ID.');
        }
        return { ok: true, args: [command, requireNumericId(args[0], 'depot ID')] };
      }
      case 'download-and-install': {
        if (args.length !== 3) {
          throw new Error('download-and-install expects a depot ID, manifest ID, and absolute install directory.');
        }
        return {
          ok: true,
          args: [
            command,
            requireNumericId(args[0], 'depot ID'),
            requireNumericId(args[1], 'manifest ID'),
            requireAbsoluteWindowsDirectory(args[2]),
          ],
        };
      }
      default:
        throw new Error(`Unsupported Mango command: ${String(command)}`);
    }
  } catch (error) {
    return { ok: false, error: error instanceof Error ? error.message : String(error) };
  }
}

module.exports = { buildMangoInvocation, usage };
