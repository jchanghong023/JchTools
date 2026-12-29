#pragma once

#include <windows.h>
#include <string>

struct Options {
    std::wstring source, directory, diagnostic, parent, lease, local, logPath;
    bool silent = false, update = false, desktop = true, quickLaunch = false;
};

enum class Outcome { closed, cancelled, completed, diskFull };

struct Result {
    Outcome outcome = Outcome::closed;
    std::wstring executable, volume;
    bool canLaunch = false;
};

std::wstring localDirectory();
std::wstring parentDirectory(const std::wstring& path);
std::wstring absoluteDirectory(const std::wstring& path);
void prepareLogging(Options& options);
void logFact(const Options& options, const std::wstring& fact);
void publishReceipt(const Options& options, Outcome outcome);
Result runWorker(HINSTANCE instance, const Options& options);
void launchInstalled(const Options& options, const std::wstring& executable);
bool launchBackground(const Options& options, const std::wstring& executable);
