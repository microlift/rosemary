// An x86-64 C++ guest for Rosemary under rosemary-hv: libc++ containers, streams,
// exceptions and threads, a timed memory loop, and a message-passing litmus test.
// clang++ -std=c++20 -O1 -fno-vectorize -fno-slp-vectorize -arch x86_64 tso_litmus.cpp
// Exits 1 if any reordering x86 forbids was seen.
#include <algorithm>
#include <atomic>
#include <chrono>
#include <iostream>
#include <map>
#include <memory>
#include <numeric>
#include <sstream>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

#include <sys/sysctl.h>

// Separate lines, so the reordering comes from the memory model, not one line.
struct alignas(64) Line {
    volatile int v;
};
static Line data, flag;

// The writer stores data, then flag. On x86 a reader that sees the new flag must
// see the new data; on a weakly ordered host without fences or TSO it may not.
static long message_passing(int rounds) {
    std::atomic<int> go{0};
    long reordered = 0;
    std::thread writer([&] {
        for (int i = 1; i <= rounds; i++) {
            while (go.load(std::memory_order_relaxed) != i) {
            }
            data.v = i;
            flag.v = i;
        }
    });
    for (int i = 1; i <= rounds; i++) {
        go.store(i, std::memory_order_relaxed);
        int f, d;
        do {
            f = flag.v;
            d = data.v;
        } while (f != i);
        if (d < i) reordered++;
    }
    writer.join();
    return reordered;
}

int main(int argc, char** argv) {
    std::vector<std::string> words{"rosemary", "hypervisor", "tso", "libc++"};
    std::sort(words.begin(), words.end());
    std::map<std::string, size_t> lengths;
    for (auto& w : words) lengths[w] = w.size();
    std::ostringstream os;
    for (auto& [w, n] : lengths) os << w << '=' << n << ' ';
    std::cout << "map: " << os.str() << std::endl;

    try {
        throw std::runtime_error("caught across frames");
    } catch (const std::exception& e) {
        std::cout << "exception: " << e.what() << std::endl;
    }

    auto shared = std::make_shared<std::vector<int>>(1000, 1);
    std::atomic<long> sum{0};
    std::vector<std::thread> pool;
    for (int t = 0; t < 4; t++)
        pool.emplace_back([&, t] {
            long s = 0;
            for (int x : *shared) s += x * (t + 1);
            sum += s;
        });
    for (auto& th : pool) th.join();
    std::cout << "threads: sum=" << sum.load() << std::endl;

    int translated = 0;
    size_t len = sizeof translated;
    sysctlbyname("sysctl.proc_translated", &translated, &len, nullptr, 0);
    std::cout << "proc_translated=" << translated << std::endl;

    // Every load and store here is fenced unless the host keeps TSO in hardware.
    std::vector<unsigned> v(1 << 20);
    auto start = std::chrono::steady_clock::now();
    unsigned long checksum = 0;
    for (int pass = 0; pass < 400; pass++) {
        for (size_t i = 0; i < v.size(); i++) v[i] = v[i] * 1664525u + unsigned(i) + pass;
        checksum += std::accumulate(v.begin(), v.end(), 0ul);
    }
    auto ms = std::chrono::duration_cast<std::chrono::milliseconds>(
                  std::chrono::steady_clock::now() - start)
                  .count();
    std::cout << "memory loop: " << ms << " ms (checksum " << checksum << ")" << std::endl;

    int rounds = argc > 1 ? std::stoi(argv[1]) : 200000;
    long reordered = message_passing(rounds);
    std::cout << "message passing: " << reordered << " reorderings in " << rounds << " rounds"
              << std::endl;
    return sum.load() == 10000 && reordered == 0 ? 0 : 1;
}
