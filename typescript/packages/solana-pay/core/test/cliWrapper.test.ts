import { execFileSync, spawnSync } from 'child_process';
import fs from 'fs';
import { createRequire } from 'module';
import os from 'os';
import path from 'path';
import { fileURLToPath } from 'url';
import { afterEach, describe, expect, it, vi } from 'vitest';

const require = createRequire(import.meta.url);
const coreDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

const tempDirs: string[] = [];

function makeTempDir(prefix: string): string {
    const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), prefix)));
    tempDirs.push(dir);
    return dir;
}

function crc32(buf: Buffer): number {
    let crc = 0xffffffff;
    for (const byte of buf) {
        crc ^= byte;
        for (let i = 0; i < 8; i++) {
            crc = (crc >>> 1) ^ (crc & 1 ? 0xedb88320 : 0);
        }
    }
    return (crc ^ 0xffffffff) >>> 0;
}

/** Build a minimal valid stored (uncompressed) ZIP archive containing one file. */
function buildStoredZip(fileName: string, content: string): Buffer {
    const nameBuf = Buffer.from(fileName, 'utf-8');
    const dataBuf = Buffer.from(content, 'utf-8');
    const crc = crc32(dataBuf);

    const localHeader = Buffer.alloc(30);
    localHeader.writeUInt32LE(0x04034b50, 0); // local file header signature
    localHeader.writeUInt16LE(20, 4); // version needed
    localHeader.writeUInt16LE(0, 6); // flags
    localHeader.writeUInt16LE(0, 8); // compression method: stored
    localHeader.writeUInt16LE(0, 10); // mod time
    localHeader.writeUInt16LE(0, 12); // mod date
    localHeader.writeUInt32LE(crc, 14);
    localHeader.writeUInt32LE(dataBuf.length, 18);
    localHeader.writeUInt32LE(dataBuf.length, 22);
    localHeader.writeUInt16LE(nameBuf.length, 26);
    localHeader.writeUInt16LE(0, 28); // extra field length

    const centralOffset = localHeader.length + nameBuf.length + dataBuf.length;
    const centralHeader = Buffer.alloc(46);
    centralHeader.writeUInt32LE(0x02014b50, 0); // central dir header signature
    centralHeader.writeUInt16LE(20, 4); // version made by
    centralHeader.writeUInt16LE(20, 6); // version needed
    centralHeader.writeUInt16LE(0, 8); // flags
    centralHeader.writeUInt16LE(0, 10); // compression method: stored
    centralHeader.writeUInt16LE(0, 12); // mod time
    centralHeader.writeUInt16LE(0, 14); // mod date
    centralHeader.writeUInt32LE(crc, 16);
    centralHeader.writeUInt32LE(dataBuf.length, 20);
    centralHeader.writeUInt32LE(dataBuf.length, 24);
    centralHeader.writeUInt16LE(nameBuf.length, 28);
    centralHeader.writeUInt16LE(0, 30); // extra length
    centralHeader.writeUInt16LE(0, 32); // comment length
    centralHeader.writeUInt16LE(0, 34); // disk number
    centralHeader.writeUInt16LE(0, 36); // internal attrs
    centralHeader.writeUInt32LE(0, 38); // external attrs
    centralHeader.writeUInt32LE(0, 42); // local header offset

    const centralSize = centralHeader.length + nameBuf.length;
    const eocd = Buffer.alloc(22);
    eocd.writeUInt32LE(0x06054b50, 0); // end of central dir signature
    eocd.writeUInt16LE(0, 4); // disk number
    eocd.writeUInt16LE(0, 6); // central dir start disk
    eocd.writeUInt16LE(1, 8); // entries on this disk
    eocd.writeUInt16LE(1, 10); // total entries
    eocd.writeUInt32LE(centralSize, 12);
    eocd.writeUInt32LE(centralOffset, 16);
    eocd.writeUInt16LE(0, 20); // comment length

    return Buffer.concat([localHeader, nameBuf, dataBuf, centralHeader, nameBuf, eocd]);
}

afterEach(() => {
    while (tempDirs.length > 0) {
        const dir = tempDirs.pop();
        if (dir) {
            fs.rmSync(dir, { force: true, recursive: true });
        }
    }
});

describe('install.cjs extractArchive', () => {
    it('extracts .zip archives on Windows with built-in tar instead of unzip', () => {
        const { extractArchive } = require('../install.cjs');
        const execFile = vi.fn();

        extractArchive('C:\\Users\\dev user\\bin\\pay-x86_64-pc-windows-msvc.zip', 'C:\\Users\\dev user\\bin', {
            execFile,
            platform: 'win32',
        });

        expect(execFile).toHaveBeenCalledTimes(1);
        expect(execFile).toHaveBeenCalledWith(
            'tar',
            ['-xf', 'C:\\Users\\dev user\\bin\\pay-x86_64-pc-windows-msvc.zip', '-C', 'C:\\Users\\dev user\\bin'],
            { stdio: 'inherit' },
        );
    });

    it('falls back to PowerShell Expand-Archive on Windows if tar fails on a .zip', () => {
        const { extractArchive } = require('../install.cjs');
        const execFile = vi.fn().mockImplementationOnce(() => {
            throw new Error('tar: Error opening archive: Unrecognized archive format');
        });
        const archivePath = 'C:\\Users\\dev user\\bin\\pay-x86_64-pc-windows-msvc.zip';
        const destDir = 'C:\\Users\\dev user\\bin';

        extractArchive(archivePath, destDir, {
            env: { PATH: 'C:\\Windows\\System32' },
            execFile,
            platform: 'win32',
        });

        expect(execFile).toHaveBeenCalledTimes(2);
        expect(execFile).toHaveBeenNthCalledWith(1, 'tar', ['-xf', archivePath, '-C', destDir], {
            stdio: 'inherit',
        });
        expect(execFile).toHaveBeenNthCalledWith(
            2,
            'powershell',
            [
                '-NoProfile',
                '-NonInteractive',
                '-Command',
                'Expand-Archive -LiteralPath $env:SOLANA_PAY_ARCHIVE -DestinationPath $env:SOLANA_PAY_DEST -Force',
            ],
            {
                env: {
                    PATH: 'C:\\Windows\\System32',
                    SOLANA_PAY_ARCHIVE: archivePath,
                    SOLANA_PAY_DEST: destDir,
                },
                stdio: 'inherit',
            },
        );
    });

    it('uses unzip for .zip archives on non-Windows platforms', () => {
        const { extractArchive } = require('../install.cjs');
        const execFile = vi.fn();

        extractArchive('/tmp/pay.zip', '/tmp/bin', { execFile, platform: 'linux' });

        expect(execFile).toHaveBeenCalledTimes(1);
        expect(execFile).toHaveBeenCalledWith('unzip', ['-o', '/tmp/pay.zip', '-d', '/tmp/bin'], {
            stdio: 'inherit',
        });
    });

    it('extracts .tar.gz archives using tar xzf', () => {
        const { extractArchive } = require('../install.cjs');
        const execFile = vi.fn();

        extractArchive('/tmp/pay.tar.gz', '/tmp/bin', { execFile, platform: 'darwin' });

        expect(execFile).toHaveBeenCalledTimes(1);
        expect(execFile).toHaveBeenCalledWith('tar', ['xzf', '/tmp/pay.tar.gz', '-C', '/tmp/bin'], {
            stdio: 'inherit',
        });
    });

    it('throws on unsupported archive extensions', () => {
        const { extractArchive } = require('../install.cjs');
        const execFile = vi.fn();

        expect(() => extractArchive('/tmp/pay.7z', '/tmp/bin', { execFile, platform: 'win32' })).toThrow(
            'Unsupported archive format',
        );
        expect(execFile).not.toHaveBeenCalled();
    });

    it('extracts a real .tar.gz archive on disk (positive control)', () => {
        const { extractArchive } = require('../install.cjs');
        const srcDir = makeTempDir('pay-archive-src-');
        const destDir = makeTempDir('pay-archive-dest-');
        const archivePath = path.join(srcDir, 'pay-test.tar.gz');

        fs.writeFileSync(path.join(srcDir, 'pay'), 'pay-binary-content');
        execFileSync('tar', ['czf', archivePath, '-C', srcDir, 'pay']);

        extractArchive(archivePath, destDir);

        expect(fs.readFileSync(path.join(destDir, 'pay'), 'utf-8')).toBe('pay-binary-content');
    });

    it('extracts a real .zip archive on disk (positive control)', () => {
        const { extractArchive } = require('../install.cjs');
        const srcDir = makeTempDir('pay-zip-src-');
        const destDir = makeTempDir('pay-zip-dest-');
        const archivePath = path.join(srcDir, 'pay-test.zip');

        fs.writeFileSync(archivePath, buildStoredZip('pay.exe', 'pay-zip-content'));

        extractArchive(archivePath, destDir);

        expect(fs.readFileSync(path.join(destDir, 'pay.exe'), 'utf-8')).toBe('pay-zip-content');
    });
});

describe('run.cjs spawn error reporting', () => {
    it('returns the child exit code without extra error output on normal execution', () => {
        const { runBinary } = require('../run.cjs');
        const logError = vi.fn();
        const spawn = vi.fn().mockReturnValue({ status: 0 });

        const code = runBinary('/tmp/bin/pay', ['--version'], { logError, platform: 'linux', spawn });

        expect(code).toBe(0);
        expect(logError).not.toHaveBeenCalled();
    });

    it('forwards non-zero child exit codes without logging a spawn error', () => {
        const { runBinary } = require('../run.cjs');
        const logError = vi.fn();
        const spawn = vi.fn().mockReturnValue({ status: 2 });

        const code = runBinary('/tmp/bin/pay', ['--bad-flag'], { logError, platform: 'win32', spawn });

        expect(code).toBe(2);
        expect(logError).not.toHaveBeenCalled();
    });

    it('reports spawn errors on Windows with Smart App Control guidance for policy-blocked binaries', () => {
        const { runBinary } = require('../run.cjs');
        const logError = vi.fn();
        const err = Object.assign(new Error('spawnSync C:\\bin\\pay.exe UNKNOWN'), { code: 'UNKNOWN' });
        const spawn = vi.fn().mockReturnValue({ error: err, status: null });

        const code = runBinary('C:\\bin\\pay.exe', ['--version'], {
            logError,
            platform: 'win32',
            spawn,
        });

        expect(code).toBe(1);
        expect(logError).toHaveBeenCalledTimes(1);
        const msg = logError.mock.calls[0][0] as string;
        expect(msg).toContain('Failed to execute C:\\bin\\pay.exe');
        expect(msg).toContain('Smart App Control');
        expect(msg).toContain('Get-AuthenticodeSignature');
    });

    it('reports spawn errors on non-Windows without Windows-specific policy hints', () => {
        const { runBinary } = require('../run.cjs');
        const logError = vi.fn();
        const err = Object.assign(new Error('spawnSync /tmp/bin/pay EACCES'), { code: 'EACCES' });
        const spawn = vi.fn().mockReturnValue({ error: err, status: null });

        const code = runBinary('/tmp/bin/pay', ['--version'], {
            logError,
            platform: 'linux',
            spawn,
        });

        expect(code).toBe(1);
        expect(logError).toHaveBeenCalledTimes(1);
        const msg = logError.mock.calls[0][0] as string;
        expect(msg).toContain('Failed to execute /tmp/bin/pay');
        expect(msg).not.toContain('Smart App Control');
    });

    it('omits Smart App Control hint on Windows for ENOENT', () => {
        const { formatSpawnError } = require('../run.cjs');
        const err = Object.assign(new Error('spawnSync C:\\bin\\pay.exe ENOENT'), { code: 'ENOENT' });

        const msg = formatSpawnError('C:\\bin\\pay.exe', err, 'win32') as string;

        expect(msg).toContain('Failed to execute C:\\bin\\pay.exe');
        expect(msg).not.toContain('Smart App Control');
    });

    it.skipIf(process.platform === 'win32')(
        'prints an error to stderr instead of failing silently when the binary cannot be executed',
        () => {
            const tmp = makeTempDir('pay-run-e2e-');
            fs.copyFileSync(path.join(coreDir, 'run.cjs'), path.join(tmp, 'run.cjs'));
            fs.copyFileSync(path.join(coreDir, 'platform.cjs'), path.join(tmp, 'platform.cjs'));
            fs.copyFileSync(path.join(coreDir, 'package.json'), path.join(tmp, 'package.json'));
            fs.mkdirSync(path.join(tmp, 'bin'));

            const { getPlatform } = require('../platform.cjs');
            const pkg = require('../package.json');
            const binName = pkg.supportedPlatforms[getPlatform()].binary;
            const binPath = path.join(tmp, 'bin', binName);

            // Positive control: executable binary runs and prints output.
            fs.writeFileSync(binPath, '#!/bin/sh\necho "pay-ok $1"\n');
            fs.chmodSync(binPath, 0o755);

            const ok = spawnSync(process.execPath, [path.join(tmp, 'run.cjs'), '--version'], {
                encoding: 'utf-8',
            });
            expect(ok.status).toBe(0);
            expect(ok.stdout.trim()).toBe('pay-ok --version');

            // Regression test: non-executable binary triggers EACCES spawn error and must surface diagnostics.
            fs.chmodSync(binPath, 0o644);

            const failed = spawnSync(process.execPath, [path.join(tmp, 'run.cjs'), '--version'], {
                encoding: 'utf-8',
            });
            expect(failed.status).toBe(1);
            expect(failed.stderr).toContain(`Failed to execute ${binPath}`);
        },
    );
});
