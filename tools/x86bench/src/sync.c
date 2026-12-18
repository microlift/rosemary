// Atomics, fences and threads.
//
// `sync_spsc_tso` doubles as a correctness test: its producer publishes with plain
// stores, which is only correct because x86 keeps stores in order. A translator
// that loses TSO makes its checksum differ (or hangs it, which the runner times out).
#include <pthread.h>
#include <stdatomic.h>

#include "harness.h"

KERNEL(atomic_xadd, "sync", 20000000, 0, "uncontended lock xadd") {
    _Atomic uint64_t c = 0;
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) a += atomic_fetch_add_explicit(&c, i, memory_order_seq_cst);
    return a ^ c;
}

KERNEL(atomic_cas, "sync", 20000000, 0, "uncontended lock cmpxchg loop") {
    _Atomic uint64_t c = 1;
    for (uint64_t i = 0; i < n; i++) {
        uint64_t old = atomic_load_explicit(&c, memory_order_relaxed);
        while (!atomic_compare_exchange_weak(&c, &old, old * 3 + i)) {}
    }
    return c;
}

KERNEL(atomic_spinlock, "sync", 50000000, 0, "uncontended xchg spinlock around a counter") {
    static _Atomic int lock;
    static uint64_t counter;
    for (uint64_t i = 0; i < n; i++) {
        while (atomic_exchange_explicit(&lock, 1, memory_order_acquire)) {}
        counter += i;
        atomic_store_explicit(&lock, 0, memory_order_release);
    }
    uint64_t r = counter;
    counter = 0;
    return r;
}

KERNEL(fence_mfence, "sync", 20000000, 0, "seq_cst store (xchg) plus mfence") {
    static _Atomic uint64_t x;
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        atomic_store_explicit(&x, i, memory_order_seq_cst);
        atomic_thread_fence(memory_order_seq_cst);
        a += atomic_load_explicit(&x, memory_order_relaxed);
    }
    return a;
}

struct contended { _Atomic uint64_t counter; uint64_t n; };
static void *contend(void *arg) {
    struct contended *c = arg;
    for (uint64_t i = 0; i < c->n; i++) atomic_fetch_add_explicit(&c->counter, 1, memory_order_relaxed);
    return NULL;
}

KERNEL(atomic_contended4, "sync", 2000000, 0, "4 threads incrementing one counter with lock add") {
    struct contended c = {0, n};
    pthread_t t[4];
    for (int i = 0; i < 4; i++) pthread_create(&t[i], NULL, contend, &c);
    for (int i = 0; i < 4; i++) pthread_join(t[i], NULL);
    return c.counter;
}

// Single-producer single-consumer ring. On x86 the acquire/release orderings are
// plain movs; payload written before the index must be visible when it is.
enum { RING = 1024 };
struct spsc {
    _Alignas(64) _Atomic uint64_t head;
    _Alignas(64) _Atomic uint64_t tail;
    _Alignas(64) uint64_t slots[RING][4];
    uint64_t n;
};

static void *produce(void *arg) {
    struct spsc *q = arg;
    for (uint64_t i = 0; i < q->n; i++) {
        uint64_t h = atomic_load_explicit(&q->head, memory_order_relaxed);
        while (h - atomic_load_explicit(&q->tail, memory_order_acquire) == RING) {}
        uint64_t *slot = q->slots[h & (RING - 1)];
        slot[0] = i; slot[1] = i * 3; slot[2] = i ^ 0x5555; slot[3] = ~i;
        atomic_store_explicit(&q->head, h + 1, memory_order_release);
    }
    return NULL;
}

KERNEL(sync_spsc_tso, "sync", 10000000, 0, "SPSC queue between 2 threads relying on TSO (checks it)") {
    struct spsc *q = aligned_alloc(64, sizeof *q);
    atomic_init(&q->head, 0);
    atomic_init(&q->tail, 0);
    q->n = n;
    pthread_t t;
    pthread_create(&t, NULL, produce, q);
    uint64_t sum = 0, bad = 0;
    for (uint64_t i = 0; i < n; i++) {
        uint64_t tl = atomic_load_explicit(&q->tail, memory_order_relaxed);
        while (atomic_load_explicit(&q->head, memory_order_acquire) == tl) {}
        uint64_t *slot = q->slots[tl & (RING - 1)];
        uint64_t v = slot[0];
        bad += (slot[1] != v * 3) + (slot[2] != (v ^ 0x5555)) + (slot[3] != ~v) + (v != i);
        sum += v;
        atomic_store_explicit(&q->tail, tl + 1, memory_order_release);
    }
    pthread_join(t, NULL);
    free(q);
    // `bad` stays in the checksum so a torn read cannot go unnoticed.
    return mix(sum, bad);
}

struct pingpong { pthread_mutex_t m; pthread_cond_t cv; uint64_t turn, n; };
static void *pong(void *arg) {
    struct pingpong *p = arg;
    pthread_mutex_lock(&p->m);
    for (uint64_t i = 0; i < p->n; i++) {
        while (!(p->turn & 1)) pthread_cond_wait(&p->cv, &p->m);
        p->turn++;
        pthread_cond_signal(&p->cv);
    }
    pthread_mutex_unlock(&p->m);
    return NULL;
}

KERNEL(sync_condvar_pingpong, "sync", 30000, 0, "mutex + condvar ping-pong between 2 threads") {
    struct pingpong p = {PTHREAD_MUTEX_INITIALIZER, PTHREAD_COND_INITIALIZER, 0, n};
    pthread_t t;
    pthread_create(&t, NULL, pong, &p);
    pthread_mutex_lock(&p.m);
    for (uint64_t i = 0; i < n; i++) {
        while (p.turn & 1) pthread_cond_wait(&p.cv, &p.m);
        p.turn++;
        pthread_cond_signal(&p.cv);
    }
    while (p.turn != 2 * n) pthread_cond_wait(&p.cv, &p.m);
    pthread_mutex_unlock(&p.m);
    pthread_join(t, NULL);
    return p.turn;
}

KERNEL(sync_mutex_uncontended, "sync", 10000000, 0, "pthread_mutex lock/unlock, one thread") {
    static pthread_mutex_t m = PTHREAD_MUTEX_INITIALIZER;
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        pthread_mutex_lock(&m);
        a += i;
        pthread_mutex_unlock(&m);
    }
    return a;
}

static void *thread_body(void *arg) { return (void *)((uintptr_t)arg * 2 + 1); }

KERNEL(sync_thread_spawn, "sync", 2000, 0, "pthread_create + pthread_join") {
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        pthread_t t;
        void *r;
        pthread_create(&t, NULL, thread_body, (void *)(uintptr_t)i);
        pthread_join(t, &r);
        a += (uintptr_t)r;
    }
    return a;
}
