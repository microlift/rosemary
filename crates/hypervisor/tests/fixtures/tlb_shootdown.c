// Once mprotect returns, no other thread writes through the page's old
// translation, while more threads change mappings and others are suspended.
#include <assert.h>
#include <mach/mach.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <sys/mman.h>

enum { WRITERS = 2, MAPPERS = 3, ROUNDS = 10000, SETTLE = 200 };

static _Atomic unsigned long *page;
static atomic_bool writable = true, suspended_enough, done;

static void wait_until_writable(int sig) {
    while (!atomic_load(&writable))
        ;
}

static void *write_page(void *arg) {
    while (!atomic_load(&done))
        atomic_fetch_add_explicit(&page[(long)arg], 1, memory_order_relaxed);
    return NULL;
}

// The last frees more pages at once than the kernel leaves for later.
static const int mapped_pages[MAPPERS] = {2, 2, 96};

static void *change_mappings(void *arg) {
    int pages = *(const int *)arg;
    while (!atomic_load(&done)) {
        char *p = mmap(NULL, pages * vm_page_size, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANON, -1, 0);
        assert(p != MAP_FAILED);
        for (int i = 0; i < pages; i++) {
            assert(p[i * vm_page_size] == 0);
            p[i * vm_page_size] = 1;
        }
        assert(munmap(p, pages * vm_page_size) == 0);
    }
    return NULL;
}

static void *suspend(void *arg) {
    thread_t *threads = arg;
    while (!atomic_load(&suspended_enough))
        for (int i = 0; i < WRITERS; i++) {
            assert(thread_suspend(threads[i]) == KERN_SUCCESS);
            assert(thread_resume(threads[i]) == KERN_SUCCESS);
        }
    return NULL;
}

int main(void) {
    struct sigaction sa = {.sa_handler = wait_until_writable};
    assert(sigaction(SIGBUS, &sa, NULL) == 0 && sigaction(SIGSEGV, &sa, NULL) == 0);
    page = mmap(NULL, vm_page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0);
    assert(page != MAP_FAILED);

    pthread_t writers[WRITERS], mappers[MAPPERS], suspender;
    thread_t ports[WRITERS];
    for (long i = 0; i < WRITERS; i++) {
        assert(pthread_create(&writers[i], NULL, write_page, (void *)i) == 0);
        ports[i] = pthread_mach_thread_np(writers[i]);
    }
    for (int i = 0; i < MAPPERS; i++)
        assert(pthread_create(&mappers[i], NULL, change_mappings, (void *)&mapped_pages[i]) == 0);
    assert(pthread_create(&suspender, NULL, suspend, ports) == 0);

    for (int round = 0; round < ROUNDS; round++) {
        atomic_store(&writable, false);
        assert(mprotect(page, vm_page_size, PROT_READ) == 0);
        unsigned long seen[WRITERS];
        for (int i = 0; i < WRITERS; i++)
            seen[i] = atomic_load(&page[i]);
        for (int spin = 0; spin < SETTLE; spin++)
            for (int i = 0; i < WRITERS; i++)
                assert(atomic_load(&page[i]) == seen[i]);
        assert(mprotect(page, vm_page_size, PROT_READ | PROT_WRITE) == 0);
        atomic_store(&writable, true);
    }
    // The threads it suspends must outlive it.
    atomic_store(&suspended_enough, true);
    assert(pthread_join(suspender, NULL) == 0);
    atomic_store(&done, true);
    for (int i = 0; i < WRITERS; i++)
        assert(pthread_join(writers[i], NULL) == 0);
    for (int i = 0; i < MAPPERS; i++)
        assert(pthread_join(mappers[i], NULL) == 0);
    return 0;
}
