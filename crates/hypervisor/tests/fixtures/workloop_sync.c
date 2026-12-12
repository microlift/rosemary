// A guest that has threads take turns on serial queues with timers, which libdispatch
// runs on kernel workloops.
// clang -O1 -fblocks workloop_sync.c
// usage: workloop_sync <seconds> <threads>
// Exits 1 if a synchronous call returned before its block ran, or a thread hangs.
#include <dispatch/dispatch.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

enum { QUEUES = 3, TIMER_PERIOD_US = 200, HANDLER_SPINS = 3000, HANG_SECONDS = 10 };

static dispatch_queue_t queues[QUEUES];
static _Atomic long calls, early;
static _Atomic int stop;

static unsigned next(unsigned *state) {
    *state = *state * 1103515245 + 12345;
    return *state >> 16;
}

// Overwrite the stack a waiter used, so a queue that still names it crashes.
static __attribute__((noinline)) void scrub(void) {
    volatile char stack[4096];
    memset((void *)stack, 0xa5, sizeof stack);
}

static void call(unsigned *state) {
    unsigned r = next(state);
    dispatch_queue_t queue = queues[r % QUEUES];
    __block int ran = 0;
    if (r & 0x10)
        dispatch_async(queue, ^{});
    if (r & 0x20)
        dispatch_sync(queue, ^{ ran = 1; });
    else
        dispatch_async_and_wait(queue, ^{ ran = 1; });
    early += !ran;
    calls++;
    scrub();
}

int main(int argc, char **argv) {
    if (argc != 3)
        return 2;
    int seconds = atoi(argv[1]), threads = atoi(argv[2]);
    for (int i = 0; i < QUEUES; i++) {
        queues[i] = dispatch_queue_create("workloop", DISPATCH_QUEUE_SERIAL);
        dispatch_source_t timer =
            dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, queues[i]);
        dispatch_source_set_timer(timer, DISPATCH_TIME_NOW, TIMER_PERIOD_US * NSEC_PER_USEC, 0);
        dispatch_source_set_event_handler(timer, ^{
            for (volatile int spin = 0; spin < HANDLER_SPINS; spin++) {
            }
        });
        dispatch_resume(timer);
    }
    dispatch_time_t end = dispatch_time(DISPATCH_TIME_NOW, seconds * (int64_t)NSEC_PER_SEC);
    dispatch_group_t group = dispatch_group_create();
    for (int i = 0; i < threads; i++)
        dispatch_group_async(group, dispatch_queue_create("caller", DISPATCH_QUEUE_SERIAL), ^{
            unsigned state = i + 1;
            while (!stop)
                call(&state);
        });
    unsigned state = 0;
    while (dispatch_time(DISPATCH_TIME_NOW, 0) < end)
        call(&state);
    stop = 1;
    long hung = dispatch_group_wait(
        group, dispatch_time(DISPATCH_TIME_NOW, HANG_SECONDS * (int64_t)NSEC_PER_SEC));
    printf("%ld calls, %ld returned early%s\n", (long)calls, (long)early, hung ? ", hung" : "");
    return early || hung;
}
