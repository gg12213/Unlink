#pragma once
// Owns the shared mapping and the overlay process. Header only; Windows.
#include <windows.h>

#include <string>

#include "stats/shared_stats.h"

namespace ulnk::stats {

class Publisher {
public:
    ~Publisher() { stop(); }

    bool start() {
        map_ = CreateFileMappingW(INVALID_HANDLE_VALUE, nullptr, PAGE_READWRITE, 0, sizeof(Shared), kMappingName);
        if (!map_) return false;
        data_ = static_cast<Shared*>(MapViewOfFile(map_, FILE_MAP_ALL_ACCESS, 0, 0, sizeof(Shared)));
        if (!data_) return false;
        *data_ = Shared{};
        data_->magic = kMagic;
        data_->version = kVersion;
        return true;
    }

    Shared* data() { return data_; }

    // Starts unlink_overlay.exe from the folder `module` was loaded from. The process lives in a
    // job that dies with this one, so it never outlives SteamVR.
    void launch_overlay(HMODULE module) {
        if (!data_ || process_) return;
        wchar_t path[MAX_PATH];
        const DWORD n = GetModuleFileNameW(module, path, MAX_PATH);
        if (n == 0 || n >= MAX_PATH) return;
        std::wstring exe(path, n);
        exe.resize(exe.find_last_of(L'\\') + 1);
        exe += L"unlink_overlay.exe";
        if (GetFileAttributesW(exe.c_str()) == INVALID_FILE_ATTRIBUTES) return;
        job_ = CreateJobObjectW(nullptr, nullptr);
        if (job_) {
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION info{};
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(job_, JobObjectExtendedLimitInformation, &info, sizeof(info));
        }
        STARTUPINFOW si{};
        si.cb = sizeof(si);
        PROCESS_INFORMATION pi{};
        std::wstring cmd = L"\"" + exe + L"\"";
        if (CreateProcessW(nullptr, cmd.data(), nullptr, nullptr, FALSE, CREATE_NO_WINDOW, nullptr, nullptr, &si, &pi)) {
            if (job_) AssignProcessToJobObject(job_, pi.hProcess);
            process_ = pi.hProcess;
            CloseHandle(pi.hThread);
        }
    }

    void stop() {
        if (job_) CloseHandle(job_);  // kills the overlay
        job_ = nullptr;
        if (process_) CloseHandle(process_);
        process_ = nullptr;
        if (data_) UnmapViewOfFile(data_);
        data_ = nullptr;
        if (map_) CloseHandle(map_);
        map_ = nullptr;
    }

private:
    HANDLE map_ = nullptr, job_ = nullptr, process_ = nullptr;
    Shared* data_ = nullptr;
};

}  // namespace ulnk::stats
