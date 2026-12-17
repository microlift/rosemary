// cc -O1 reclaim_ring.c -o reclaim_ring
// Deferred reclamation through libsystem's ring client, on the ring
// libmalloc allocated at startup: what flush and resize do to entered
// regions, and what fork and exec do with the ring.
#include <mach/mach.h>
#include <mach/mach_time.h>
#include <mach/mach_vm.h>
#include <stdbool.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

// From xnu's mach/vm_reclaim.h and vm_reclaim_private.h, which the SDK lacks.
typedef struct mach_vm_reclaim_ring_s *mach_vm_reclaim_ring_t;
typedef uint32_t mach_vm_reclaim_count_t;
typedef uint64_t mach_vm_reclaim_id_t;
typedef uint8_t mach_vm_reclaim_action_t;
typedef uint32_t mach_vm_reclaim_state_t;
struct mach_vm_reclaim_ring_ref_s {
    mach_vm_address_t addr;
    mach_vm_size_t size;
};
#define VM_RECLAIM_FREE 1
#define VM_RECLAIM_DEALLOCATE 2
#define VM_RECLAIM_UNRECLAIMED 1
#define VM_RECLAIM_FREED 2
#define VM_RECLAIM_DEALLOCATED 3
#define VM_RECLAIM_RESOURCE_SHORTAGE 0x20004006
#define VM_RECLAIM_ID_NULL UINT64_MAX
// The ring's fields before its 16-byte entries.
#define RING_ENTRIES 0x80
#define ENTRY_SIZE 16

kern_return_t mach_vm_reclaim_get_rings_for_task(task_t, struct mach_vm_reclaim_ring_ref_s *,
                                                 mach_vm_reclaim_count_t *);
kern_return_t mach_vm_reclaim_ring_allocate(mach_vm_reclaim_ring_t *, mach_vm_reclaim_count_t,
                                            mach_vm_reclaim_count_t);
kern_return_t mach_vm_reclaim_ring_capacity(mach_vm_reclaim_ring_t, mach_vm_reclaim_count_t *);
kern_return_t mach_vm_reclaim_ring_flush(mach_vm_reclaim_ring_t, mach_vm_reclaim_count_t);
kern_return_t mach_vm_reclaim_ring_resize(mach_vm_reclaim_ring_t, mach_vm_reclaim_count_t);
kern_return_t mach_vm_reclaim_try_enter(mach_vm_reclaim_ring_t, mach_vm_address_t, mach_vm_size_t,
                                        mach_vm_reclaim_action_t, mach_vm_reclaim_id_t *, bool *);
kern_return_t mach_vm_reclaim_try_cancel(mach_vm_reclaim_ring_t, mach_vm_reclaim_id_t,
                                         mach_vm_address_t, mach_vm_size_t,
                                         mach_vm_reclaim_action_t, mach_vm_reclaim_state_t *,
                                         bool *);
kern_return_t mach_vm_reclaim_query_state(mach_vm_reclaim_ring_t, mach_vm_reclaim_id_t,
                                          mach_vm_reclaim_action_t, mach_vm_reclaim_state_t *);
kern_return_t mach_vm_deferred_reclamation_buffer_resize(task_t, uint32_t, uint64_t *, uint64_t *);
kern_return_t mach_vm_reclaim_update_kernel_accounting_trap(task_t, uint64_t *, uint64_t *);

static int failures;

static void expect(int ok, const char *what) {
    if (!ok) {
        fprintf(stderr, "%s\n", what);
        failures++;
    }
}

static mach_vm_reclaim_ring_t own_ring(mach_vm_size_t *size) {
    struct mach_vm_reclaim_ring_ref_s ref = {0};
    mach_vm_reclaim_count_t count = 1;
    kern_return_t kr = mach_vm_reclaim_get_rings_for_task(mach_task_self(), &ref, &count);
    if (kr != KERN_SUCCESS || count != 1 || ref.addr == 0) {
        fprintf(stderr, "no ring: kr %#x, count %u\n", kr, count);
        _exit(1);
    }
    if (size) *size = ref.size;
    return (mach_vm_reclaim_ring_t)ref.addr;
}

static mach_vm_address_t region(size_t pages, int fill) {
    mach_vm_address_t at = 0;
    if (mach_vm_allocate(mach_task_self(), &at, pages * vm_page_size, VM_FLAGS_ANYWHERE) != 0) {
        fprintf(stderr, "mach_vm_allocate failed\n");
        _exit(1);
    }
    memset((void *)at, fill, pages * vm_page_size);
    return at;
}

static mach_vm_reclaim_id_t enter(mach_vm_reclaim_ring_t ring, mach_vm_address_t at, size_t pages,
                                  mach_vm_reclaim_action_t action) {
    mach_vm_reclaim_id_t id = VM_RECLAIM_ID_NULL;
    bool update;
    expect(mach_vm_reclaim_try_enter(ring, at, pages * vm_page_size, action, &id, &update) == 0 &&
               id != VM_RECLAIM_ID_NULL,
           "try_enter failed");
    return id;
}

static mach_vm_reclaim_state_t state_of(mach_vm_reclaim_ring_t ring, mach_vm_reclaim_id_t id,
                                        mach_vm_reclaim_action_t action) {
    mach_vm_reclaim_state_t state = 0;
    expect(mach_vm_reclaim_query_state(ring, id, action, &state) == 0, "query_state failed");
    return state;
}

static bool mapped(mach_vm_address_t at) {
    return mach_vm_protect(mach_task_self(), at, vm_page_size, 0, VM_PROT_READ | VM_PROT_WRITE) ==
           KERN_SUCCESS;
}

static void flush_all(mach_vm_reclaim_ring_t ring) {
    mach_vm_reclaim_count_t capacity = 0;
    expect(mach_vm_reclaim_ring_capacity(ring, &capacity) == 0 &&
               mach_vm_reclaim_ring_flush(ring, capacity) == 0,
           "flush failed");
}

static void flush(void) {
    mach_vm_reclaim_ring_t ring = own_ring(NULL), other;
    expect(mach_vm_reclaim_ring_allocate(&other, 1, 1) == VM_RECLAIM_RESOURCE_SHORTAGE,
           "a second ring was allocated");

    mach_vm_address_t gone = region(3, 0), freed = region(2, 0xaa), kept = region(1, 0);
    mach_vm_reclaim_id_t gone_id = enter(ring, gone, 3, VM_RECLAIM_DEALLOCATE);
    mach_vm_reclaim_id_t freed_id = enter(ring, freed, 2, VM_RECLAIM_FREE);
    mach_vm_reclaim_id_t kept_id = enter(ring, kept, 1, VM_RECLAIM_DEALLOCATE);
    mach_vm_reclaim_state_t state = 0;
    bool update;
    expect(mach_vm_reclaim_try_cancel(ring, kept_id, kept, vm_page_size, VM_RECLAIM_DEALLOCATE,
                                      &state, &update) == 0 &&
               state == VM_RECLAIM_UNRECLAIMED,
           "cancel before a flush failed");
    expect(state_of(ring, gone_id, VM_RECLAIM_DEALLOCATE) == VM_RECLAIM_UNRECLAIMED,
           "an entry was reclaimed before a flush");

    flush_all(ring);
    expect(state_of(ring, gone_id, VM_RECLAIM_DEALLOCATE) == VM_RECLAIM_DEALLOCATED,
           "flush left a deallocate entry");
    expect(state_of(ring, freed_id, VM_RECLAIM_FREE) == VM_RECLAIM_FREED,
           "flush left a free entry");
    expect(!mapped(gone), "a deallocate entry's region is still mapped");
    expect(mapped(freed), "a free entry's region was unmapped");
    expect(mapped(kept), "a cancelled entry's region was reclaimed");

    uint64_t bytes = 1, next = 0;
    expect(mach_vm_reclaim_update_kernel_accounting_trap(mach_task_self(), &bytes, &next) == 0 &&
               bytes == 0 && next > mach_absolute_time(),
           "accounting update failed");
    expect(mach_vm_reclaim_update_kernel_accounting_trap(mach_task_self(), &bytes, NULL) ==
               KERN_INVALID_ARGUMENT,
           "accounting update took no sample time pointer");
}

static void resize(void) {
    mach_vm_size_t size;
    mach_vm_reclaim_ring_t ring = own_ring(&size);
    mach_vm_reclaim_count_t capacity = 0;
    expect(mach_vm_reclaim_ring_capacity(ring, &capacity) == 0, "capacity failed");

    mach_vm_address_t gone = region(1, 0);
    mach_vm_reclaim_id_t id = enter(ring, gone, 1, VM_RECLAIM_DEALLOCATE);
    expect(mach_vm_reclaim_ring_resize(ring, capacity * 2) == 0, "growing the ring failed");
    expect(state_of(ring, id, VM_RECLAIM_DEALLOCATE) == VM_RECLAIM_DEALLOCATED && !mapped(gone),
           "resize left an entry");
    mach_vm_reclaim_count_t grown = 0;
    expect(mach_vm_reclaim_ring_capacity(ring, &grown) == 0 && grown == capacity * 2,
           "resize did not change the capacity");

    uint64_t bytes, next;
    uint32_t past = (uint32_t)((size - RING_ENTRIES) / ENTRY_SIZE) + 1;
    expect(mach_vm_deferred_reclamation_buffer_resize(mach_task_self(), past, &bytes, &next) ==
               KERN_NO_SPACE,
           "resize past the reservation succeeded");
    expect(mach_vm_deferred_reclamation_buffer_resize(mach_task_self(), 0, &bytes, &next) ==
               KERN_INVALID_ARGUMENT,
           "resize to no entries succeeded");

    // Ids wrap at the new capacity.
    gone = region(1, 0);
    id = enter(ring, gone, 1, VM_RECLAIM_DEALLOCATE);
    flush_all(ring);
    expect(state_of(ring, id, VM_RECLAIM_DEALLOCATE) == VM_RECLAIM_DEALLOCATED && !mapped(gone),
           "flush after resize left an entry");
}

static void forked(void) {
    mach_vm_reclaim_ring_t ring = own_ring(NULL);
    mach_vm_address_t gone = region(1, 0x5a);
    fflush(stderr);
    pid_t pid = fork();
    if (pid == 0) {
        expect(own_ring(NULL) == ring, "fork moved the ring");
        enter(ring, gone, 1, VM_RECLAIM_DEALLOCATE);
        flush_all(ring);
        expect(!mapped(gone), "the child's flush left its region");
        _exit(failures != 0);
    }
    int status;
    expect(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0,
           "child failed");
    expect(mapped(gone) && *(volatile uint8_t *)gone == 0x5a, "the child's flush reached the parent");
}

// The ring the new image's libmalloc allocated, not the old image's.
static void execed(void) {
    mach_vm_size_t size;
    mach_vm_reclaim_ring_t ring = own_ring(&size);
    // Its capacity and largest capacity, which libmalloc set.
    const uint32_t *lens = (const uint32_t *)((const char *)ring + 0x10);
    uint64_t wanted = RING_ENTRIES + (uint64_t)lens[1] * ENTRY_SIZE;
    wanted = (wanted + vm_page_size - 1) & ~(uint64_t)(vm_page_size - 1);
    expect(lens[0] != 0 && lens[1] >= lens[0] && size == wanted, "exec kept the old image's ring");
}

int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "";
    if (!strcmp(mode, "flush")) {
        flush();
    } else if (!strcmp(mode, "resize")) {
        resize();
    } else if (!strcmp(mode, "fork")) {
        forked();
    } else if (!strcmp(mode, "exec")) {
        fflush(stderr);
        pid_t pid = fork();
        if (pid == 0) {
            execl(argv[0], argv[0], "execed", (char *)NULL);
            _exit(1);
        }
        int status;
        expect(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0,
               "exec'd child failed");
    } else if (!strcmp(mode, "execed")) {
        execed();
    } else {
        fprintf(stderr, "unknown mode %s\n", mode);
        return 1;
    }
    return failures != 0;
}
