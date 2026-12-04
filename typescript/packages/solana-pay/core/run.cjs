#!/usr/bin/env node
// @ts-check
'use strict';

const path = require('path');
const fs = require('fs');
const { spawnSync } = require('child_process');
const { getPlatform } = require('./platform.cjs');

/**
 * Format an actionable error message when spawning the native `pay` binary fails.
 *
 * @param {string} binPath
 * @param {NodeJS.ErrnoException} error
 * @param {NodeJS.Platform} [platform]
 * @returns {string}
 */
function formatSpawnError(binPath, error, platform = process.platform) {
    const detail = error && error.message ? error.message : String(error);
    const lines = [`Failed to execute ${binPath}: ${detail}`];

    if (platform === 'win32' && (error.code === 'EACCES' || error.code === 'EPERM' || error.code === 'UNKNOWN')) {
        lines.push(
            'On Windows, Smart App Control or an Application Control policy may be blocking this unsigned binary.',
            `Verify signature status with: Get-AuthenticodeSignature "${binPath}"`,
        );
    }

    return lines.join('\n');
}

/**
 * Forward arguments to the native binary and return its exit code.
 *
 * @param {string} binPath
 * @param {string[]} args
 * @param {{
 *   spawn?: typeof spawnSync;
 *   platform?: NodeJS.Platform;
 *   logError?: (message: string) => void;
 * }} [options]
 * @returns {number}
 */
function runBinary(binPath, args, options = {}) {
    const spawn = options.spawn ?? spawnSync;
    const platform = options.platform ?? process.platform;
    const logError = options.logError ?? console.error;

    const result = spawn(binPath, args, {
        stdio: 'inherit',
    });

    if (result.error) {
        logError(formatSpawnError(binPath, result.error, platform));
        return 1;
    }

    return result.status ?? 1;
}

function main() {
    const pkg = require('./package.json');
    const platform = getPlatform();
    const meta = pkg.supportedPlatforms[platform];

    if (!meta) {
        console.error(`Unsupported platform: ${platform}`);
        process.exit(1);
    }

    const binPath = path.join(__dirname, 'bin', meta.binary);

    // Auto-install if binary is missing
    if (!fs.existsSync(binPath)) {
        console.error('pay binary not found. Running install...');
        const install = spawnSync(process.execPath, [path.join(__dirname, 'install.cjs')], {
            stdio: 'inherit',
        });
        if (install.error) {
            console.error(`Installation failed: ${install.error.message}`);
            process.exit(1);
        }
        if (install.status !== 0) {
            console.error('Installation failed.');
            process.exit(install.status || 1);
        }
    }

    // Forward all arguments to the native binary
    process.exit(runBinary(binPath, process.argv.slice(2)));
}

if (require.main === module) {
    main();
}

module.exports = { formatSpawnError, runBinary };
