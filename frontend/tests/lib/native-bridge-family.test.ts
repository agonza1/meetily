import { expect, test } from 'bun:test';
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

test.skipIf(process.platform !== 'darwin')('only helpers inside the Krisp bundle identity are excluded', () => {
  const dir = mkdtempSync(join(tmpdir(), 'audio-family-'));
  try {
    // Run inside each nested helper to resolve its actual outer bundle, without opening audio.
    const probe = join(dir, 'check-family');
    const compile = Bun.spawnSync(['clang', '-Wall', '-Werror', '-x', 'c', '-', '-o', probe,
      '-I', resolve(import.meta.dir, '../../src-tauri/src/audio'), '-framework', 'CoreAudio', '-framework', 'CoreFoundation'], {
      stdin: Buffer.from('#include "process_activity.c"\nint main(void) { char app[PROC_PIDPATHINFO_MAXSIZE]; if (!bundle(getpid(), app)) return 2; return is_krisp_bridge(app); }'),
    });
    if (compile.exitCode !== 0) throw new Error(compile.stderr.toString());
    for (const [name, identifier, expected] of [
      ['Renamed', 'ai.krisp.krispMac', 1],
      ['Krisp', 'ai.krisp.krispMac.other', 0],
    ] as const) {
      const contents = join(dir, `${name}.app`, 'Contents');
      const helper = join(contents, 'Frameworks', 'Helper.app', 'Contents', 'MacOS', 'helper');
      mkdirSync(join(helper, '..'), { recursive: true });
      writeFileSync(join(contents, 'Info.plist'), `<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>${identifier}</string></dict></plist>`);
      copyFileSync(probe, helper);
      expect(Bun.spawnSync([helper]).exitCode).toBe(expected);
    }
  } finally { rmSync(dir, { recursive: true, force: true }); }
});

test.skipIf(process.platform !== 'darwin')('only the WebKit worker in Safari’s resource coalition owns the call', () => {
  const dir = mkdtempSync(join(tmpdir(), 'safari-audio-family-'));
  try {
    const probe = join(dir, 'check-safari-owner');
    // Exercise the production resolver with deterministic kernel snapshots.
    const compile = Bun.spawnSync(['clang', '-Wall', '-Werror', '-x', 'c', '-', '-o', probe,
      '-I', resolve(import.meta.dir, '../../src-tauri/src/audio'), '-framework', 'CoreAudio', '-framework', 'CoreFoundation'], {
      stdin: Buffer.from(String.raw`
#include <assert.h>
#include <stdio.h>
#define proc_pidinfo fixture_pidinfo
#define proc_pidpath fixture_pidpath
#define sysctl fixture_sysctl
#include "process_activity.c"

static int supports_coalitions = 1;
static int safari_count = 1;
static const char safari_path[] = "/System/Volumes/Preboot/Cryptexes/App/System/Applications/Safari.app/Contents/MacOS/Safari";
static const char gpu_path[] = "/System/Library/Frameworks/WebKit.framework/Versions/A/XPCServices/com.apple.WebKit.GPU.xpc/Contents/MacOS/com.apple.WebKit.GPU";

int fixture_pidinfo(int pid, int flavor, uint64_t arg, void *buffer, int size) {
    if (!supports_coalitions || flavor != 20 || size != 40 || pid == 103) return 0;
    uint64_t *info = buffer;
    info[0] = pid == 102 ? 8 : 7;
    return size;
}

int fixture_pidpath(int pid, void *buffer, uint32_t capacity) {
    const char *path = pid >= 101 && pid <= 103 ? gpu_path : safari_path;
    return snprintf(buffer, capacity, "%s", path);
}

int fixture_sysctl(int *query, u_int length, void *output, size_t *size, void *input, size_t input_size) {
    assert(length == 4 && query[2] == KERN_PROC_UID);
    *size = safari_count * sizeof(struct kinfo_proc);
    if (output) {
        struct kinfo_proc *processes = output;
        memset(processes, 0, *size);
        for (int index = 0; index < safari_count; index++) {
            processes[index].kp_proc.p_pid = 201 + index;
            strcpy(processes[index].kp_proc.p_comm, "Safari");
        }
    }
    return 0;
}

int main(void) {
    int webkit = 0;
    assert(family(101, "", &webkit) == 0 && webkit);
    assert(safari_owner(101) == 201);
    assert(safari_owner(102) == 0);
    assert(safari_owner(103) == -1);
    safari_count = 2;
    assert(safari_owner(101) == -1);
    supports_coalitions = 0;
    assert(safari_owner(101) == 0);
    assert(!system_executable("/Users/test/System/Applications/Safari.app/Contents/MacOS/Safari",
        "/System/Applications/Safari.app/Contents/MacOS/Safari"));
}
`),
    });
    if (compile.exitCode !== 0) throw new Error(compile.stderr.toString());
    expect(Bun.spawnSync([probe]).exitCode).toBe(0);
  } finally { rmSync(dir, { recursive: true, force: true }); }
});
