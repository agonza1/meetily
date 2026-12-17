#include <CoreAudio/CoreAudio.h>
#include <CoreFoundation/CoreFoundation.h>
#include <libproc.h>
#include <stdlib.h>
#include <string.h>
#include <sys/sysctl.h>
#include <unistd.h>

// Only merge helpers inside the same outer app bundle and parent chain.
static int bundle(pid_t pid, char *path) {
    if (proc_pidpath(pid, path, PROC_PIDPATHINFO_MAXSIZE) <= 0) return -1;
    char *end = strstr(path, ".app/");
    if (!end) return 0;
    end[4] = 0;
    return 1;
}

static int is_krisp_bridge(const char *outer_app) {
    CFURLRef url = CFURLCreateFromFileSystemRepresentation(NULL, (const UInt8 *)outer_app, strlen(outer_app), true);
    if (!url) return 0;
    CFDictionaryRef info = CFBundleCopyInfoDictionaryForURL(url);
    CFRelease(url);
    if (!info) return 0;
    CFTypeRef identifier = CFDictionaryGetValue(info, kCFBundleIdentifierKey);
    int match = identifier && CFEqual(identifier, CFSTR("ai.krisp.krispMac"));
    CFRelease(info);
    return match;
}

static int system_executable(const char *path, const char *executable) {
    if (!strcmp(path, executable)) return 1;
    // System updates may place the same executable in a mounted cryptex.
    const char preboot[] = "/System/Volumes/Preboot/Cryptexes/";
    const char mounted[] = "/System/Cryptexes/";
    if (strncmp(path, preboot, sizeof(preboot) - 1) &&
        strncmp(path, mounted, sizeof(mounted) - 1)) return 0;
    size_t path_len = strlen(path), executable_len = strlen(executable);
    return path_len > executable_len &&
        !strcmp(path + path_len - executable_len, executable);
}

static uint64_t resource_coalition(pid_t pid) {
    // XNU's PROC_PIDCOALITIONINFO returns the resource and jetsam IDs,
    // followed by three reserved words. Older systems can decline the query.
    const int coalition_info_flavor = 20;
    uint64_t info[5] = {0};
    return proc_pidinfo(pid, coalition_info_flavor, 0, info, sizeof(info)) == sizeof(info)
        ? info[0] : 0;
}

// Safari's GPU service is launched by launchd, outside Safari.app. Only join
// it to an actual Safari process with the same resource coalition. Other
// WKWebViews use the same executable in their own coalitions.
static pid_t safari_owner(pid_t helper) {
    if (!resource_coalition(getpid())) return 0;
    uint64_t coalition = resource_coalition(helper);
    if (!coalition) return -1;

    int query[] = {CTL_KERN, KERN_PROC, KERN_PROC_UID, (int)geteuid()};
    size_t bytes = 0;
    if (sysctl(query, 4, NULL, &bytes, NULL, 0) || !bytes) return -1;
    struct kinfo_proc *processes = malloc(bytes);
    if (!processes) return -1;
    if (sysctl(query, 4, processes, &bytes, NULL, 0) || bytes % sizeof(*processes)) {
        free(processes);
        return -1;
    }

    pid_t owner = 0;
    for (size_t i = 0; i < bytes / sizeof(*processes); i++) {
        struct extern_proc *process = &processes[i].kp_proc;
        if (strcmp(process->p_comm, "Safari")) continue;
        char path[PROC_PIDPATHINFO_MAXSIZE];
        if (proc_pidpath(process->p_pid, path, sizeof(path)) <= 0) {
            owner = -1;
            break;
        }
        if (!system_executable(path, "/System/Applications/Safari.app/Contents/MacOS/Safari")) continue;
        uint64_t resource = resource_coalition(process->p_pid);
        if (!resource || (resource == coalition && owner)) {
            owner = -1;
            break;
        }
        if (resource == coalition) owner = process->p_pid;
    }
    free(processes);
    return owner;
}

static pid_t family(pid_t pid, const char *own, int *webkit) {
    *webkit = 0;
    char app[PROC_PIDPATHINFO_MAXSIZE], parent[PROC_PIDPATHINFO_MAXSIZE];
    if (pid <= 1 || pid == getpid()) return 0;
    int bundled = bundle(pid, app);
    if (bundled < 0) return -1;
    if (!bundled) {
        *webkit = system_executable(app,
            "/System/Library/Frameworks/WebKit.framework/Versions/A/XPCServices/"
            "com.apple.WebKit.GPU.xpc/Contents/MacOS/com.apple.WebKit.GPU");
        return 0;
    }
    if (!strcmp(app, own) || is_krisp_bridge(app)) return 0;
    pid_t root = pid;
    for (unsigned depth = 0; pid > 1 && depth < 64; depth++) {
        if (pid == getpid()) return 0;
        struct proc_bsdinfo info;
        if (proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, sizeof(info)) != sizeof(info)) return -1;
        pid = info.pbi_ppid;
        if (pid > 1 && bundle(pid, parent) > 0 && !strcmp(app, parent)) root = pid;
    }
    return pid <= 1 ? root : -1;
}

static int scalar(AudioObjectID obj, UInt32 selector, UInt32 *out) {
    AudioObjectPropertyAddress addr = {selector, kAudioObjectPropertyScopeGlobal, 0};
    UInt32 size = sizeof(*out);
    return AudioObjectHasProperty(obj, &addr) &&
        !AudioObjectGetPropertyData(obj, &addr, 0, NULL, &size, out) && size == sizeof(*out);
}

struct activity { int32_t family; uint32_t input, output; };

int meetily_process_activity(struct activity *rows, unsigned capacity) {
    AudioObjectPropertyAddress list = {kAudioHardwarePropertyProcessObjectList, kAudioObjectPropertyScopeGlobal, 0};
    AudioObjectID ids[512];
    UInt32 size = sizeof(ids);
    if (!AudioObjectHasProperty(kAudioObjectSystemObject, &list)) return -1;
    if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &list, 0, NULL, &size) || size > sizeof(ids)) return -2;
    if (!size) return 0;
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &list, 0, NULL, &size, ids) || size > sizeof(ids)) return -2;
    char own[PROC_PIDPATHINFO_MAXSIZE] = {0};
    bundle(getpid(), own);
    unsigned count = 0;
    for (unsigned i = 0; i < size / sizeof(*ids); i++) {
        UInt32 pid, input, output;
        if (!scalar(ids[i], kAudioProcessPropertyPID, &pid)) return -2;
        int webkit;
        pid_t root = family((pid_t)pid, own, &webkit);
        if (!root && !webkit) continue;
        if (!scalar(ids[i], kAudioProcessPropertyIsRunningInput, &input) ||
            !scalar(ids[i], kAudioProcessPropertyIsRunningOutput, &output)) return -2;
        if (!(input || output)) continue;
        if (webkit) {
            root = safari_owner((pid_t)pid);
            if (!root) continue;
        }
        if (count >= capacity) return -2;
        // Unattributed active streams are not evidence of a hang-up.
        rows[count++] = (struct activity){root < 0 ? 0 : root, input, output};
    }
    return (int)count;
}

// Optional read-only acceptance probe. Print directions for the selected app
// family only; never print other process identities or executable paths.
#ifdef MEETILY_ACTIVITY_PROBE
#include <stdio.h>
int main(int argc, char **argv) {
    if (argc != 2 || atoi(argv[1]) <= 0) return 2;
    struct activity rows[512];
    int n = meetily_process_activity(rows, 512);
    if (n < 0) { fprintf(stderr, "HAL unavailable (%d)\n", n); return 1; }
    unsigned in = 0, out = 0, matched = 0;
    for (int i = 0; i < n; ++i) if (rows[i].family == atoi(argv[1])) {
        in |= rows[i].input; out |= rows[i].output; ++matched;
        printf("active process: input=%u output=%u\n", rows[i].input, rows[i].output);
    }
    printf("family: active processes=%u input=%u output=%u\n", matched, in, out);
    return 0;
}
#endif
