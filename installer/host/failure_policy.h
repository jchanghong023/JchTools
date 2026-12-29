#pragma once

namespace install_policy {
enum class SpaceSite { none, temporary, destination };

struct Failures {
    unsigned tried = 0;
    bool other = false;

    constexpr void record(bool diskFull) {
        ++tried;
        other |= !diskFull;
    }

    constexpr bool onlyDiskFull() const { return tried != 0 && !other; }
};

// 只在没有候选可继续尝试时调用。临时位置已足以验证某个目标时，不能再拿先前的临时满盘作为最终解释。
constexpr SpaceSite necessarySpace(const Failures& temporary, const Failures& destination,
    bool destinationsExhausted) {
    if (destinationsExhausted && destination.onlyDiskFull()) return SpaceSite::destination;
    if (destination.tried == 0 && temporary.onlyDiskFull()) return SpaceSite::temporary;
    return SpaceSite::none;
}
} // namespace install_policy
