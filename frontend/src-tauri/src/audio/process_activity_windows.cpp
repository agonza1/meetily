#include <windows.h>
#include <audiopolicy.h>
#include <mmdeviceapi.h>
#include <tlhelp32.h>
#include <wrl/client.h>

#include <cstdint>
#include <string>
#include <unordered_map>

using Microsoft::WRL::ComPtr;

struct Activity {
    std::int32_t family;
    std::uint32_t input;
    std::uint32_t output;
};

struct Process {
    DWORD parent;
    std::wstring executable;
};

using Processes = std::unordered_map<DWORD, Process>;

static bool read_processes(Processes& processes) {
    HANDLE snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
    if (snapshot == INVALID_HANDLE_VALUE) return false;
    PROCESSENTRY32W entry{};
    entry.dwSize = sizeof(entry);
    BOOL ok = Process32FirstW(snapshot, &entry);
    while (ok) {
        processes.emplace(entry.th32ProcessID, Process{entry.th32ParentProcessID, entry.szExeFile});
        ok = Process32NextW(snapshot, &entry);
    }
    const DWORD error = GetLastError();
    CloseHandle(snapshot);
    return error == ERROR_NO_MORE_FILES;
}

static DWORD app_family(const Processes& processes, DWORD pid) {
    const auto original = processes.find(pid);
    if (original == processes.end()) return UINT32_MAX;
    DWORD family = pid;
    const DWORD own = GetCurrentProcessId();
    for (unsigned depth = 0; pid && depth < 64; ++depth) {
        if (pid == own) return 0;
        const auto process = processes.find(pid);
        if (process == processes.end()) break;
        if (_wcsicmp(process->second.executable.c_str(), original->second.executable.c_str()) == 0) {
            family = pid;
        }
        pid = process->second.parent;
    }
    return family <= INT32_MAX ? family : UINT32_MAX;
}

static bool read_direction(
    const ComPtr<IMMDeviceEnumerator>& enumerator, EDataFlow direction,
    const Processes& processes, std::unordered_map<DWORD, Activity>& activity
) {
    ComPtr<IMMDeviceCollection> devices;
    UINT device_count;
    if (FAILED(enumerator->EnumAudioEndpoints(direction, DEVICE_STATE_ACTIVE, &devices)) ||
        FAILED(devices->GetCount(&device_count))) return false;

    for (UINT index = 0; index < device_count; ++index) {
        ComPtr<IMMDevice> device;
        ComPtr<IAudioSessionManager2> manager;
        ComPtr<IAudioSessionEnumerator> sessions;
        int session_count;
        if (FAILED(devices->Item(index, &device)) ||
            FAILED(device->Activate(__uuidof(IAudioSessionManager2), CLSCTX_ALL, nullptr,
                       reinterpret_cast<void**>(manager.GetAddressOf()))) ||
            FAILED(manager->GetSessionEnumerator(&sessions)) ||
            FAILED(sessions->GetCount(&session_count))) return false;

        for (int index = 0; index < session_count; ++index) {
            ComPtr<IAudioSessionControl> session;
            ComPtr<IAudioSessionControl2> session_with_pid;
            AudioSessionState state;
            if (FAILED(sessions->GetSession(index, &session)) ||
                FAILED(session->GetState(&state))) return false;
            if (state != AudioSessionStateActive) continue;

            DWORD pid = 0;
            if (FAILED(session.As(&session_with_pid))) return false;
            const HRESULT identified = session_with_pid->GetProcessId(&pid);
            if (FAILED(identified)) return false;
            if (pid == 0 && session_with_pid->IsSystemSoundsSession() == S_OK) continue;

            const DWORD family = identified == S_OK && pid != 0 ? app_family(processes, pid) : UINT32_MAX;
            if (!family) continue; // Meetily or one of its helpers
            auto& row = activity[family];
            row.family = family == UINT32_MAX ? 0 : static_cast<std::int32_t>(family);
            if (direction == eCapture) row.input = 1;
            else row.output = 1;
        }
    }
    return true;
}

struct ComApartment {
    HRESULT result = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    ~ComApartment() {
        if (SUCCEEDED(result)) CoUninitialize();
    }
};

extern "C" int meetily_windows_process_activity(Activity* rows, unsigned capacity) {
    ComApartment apartment;
    if (FAILED(apartment.result)) return -1;
    ComPtr<IMMDeviceEnumerator> enumerator;
    if (FAILED(CoCreateInstance(__uuidof(MMDeviceEnumerator), nullptr, CLSCTX_ALL,
                   IID_PPV_ARGS(enumerator.GetAddressOf())))) return -1;

    Processes processes;
    std::unordered_map<DWORD, Activity> activity;
    if (!read_processes(processes) ||
        !read_direction(enumerator, eCapture, processes, activity) ||
        !read_direction(enumerator, eRender, processes, activity) ||
        activity.size() > capacity) return -1;

    for (const auto& entry : activity) *rows++ = entry.second;
    return static_cast<int>(activity.size());
}
