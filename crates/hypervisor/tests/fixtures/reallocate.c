// cc -O1 reallocate.c -o reallocate
// mach_vm_reallocate (libmalloc's huge realloc): grow in place, move pages,
// keep their protection and copy-on-write, and refuse what xnu refuses.
#include <mach/mach.h>
#include <mach/mach_vm.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#define PAGE 16384ull
#define FLAGS_TAG VM_MAKE_TAG(VM_MEMORY_MALLOC_LARGE)

static mach_port_t task;
static int failures;

static void expect(int ok, const char *what) {
    if (!ok) {
        fprintf(stderr, "%s\n", what);
        failures++;
    }
}

static void fill(mach_vm_address_t at, mach_vm_size_t size, uint64_t seed) {
    for (mach_vm_size_t i = 0; i < size; i += 8) *(uint64_t *)(at + i) = seed + i;
}

// Whether [at, at + size) holds `fill(seed)`, then zeros up to `total`.
static int holds(mach_vm_address_t at, mach_vm_size_t size, mach_vm_size_t total, uint64_t seed) {
    for (mach_vm_size_t i = 0; i < total; i += 8)
        if (*(uint64_t *)(at + i) != (i < size ? seed + i : 0)) return 0;
    return 1;
}

// The protection of the mapping at `at`, or -1 if unmapped.
static int region(mach_vm_address_t at) {
    mach_vm_address_t start = at;
    mach_vm_size_t size;
    vm_region_basic_info_data_64_t info;
    mach_msg_type_number_t count = VM_REGION_BASIC_INFO_COUNT_64;
    mach_port_t object;
    if (mach_vm_region(task, &start, &size, VM_REGION_BASIC_INFO_64, (vm_region_info_t)&info,
                       &count, &object) != KERN_SUCCESS ||
        start > at)
        return -1;
    return info.protection;
}

// `size` bytes of filled memory, followed by free space or, if `blocked`, a
// mapping.
static mach_vm_address_t allocation(mach_vm_size_t size, int blocked) {
    mach_vm_address_t at = 0;
    mach_vm_allocate(task, &at, size * 4, VM_FLAGS_ANYWHERE);
    mach_vm_deallocate(task, at + size, size * 3);
    if (blocked) {
        mach_vm_address_t after = at + size;
        mach_vm_allocate(task, &after, PAGE, VM_FLAGS_FIXED);
    }
    fill(at, size, at);
    return at;
}

static kern_return_t reallocate(mach_vm_address_t src, mach_vm_size_t src_size,
                                mach_vm_address_t *dst, mach_vm_size_t dst_size,
                                mach_vm_offset_t mask, int options, int flags) {
    return mach_vm_reallocate(task, src, src_size, dst, dst_size, mask, options, flags);
}

static void in_place(void) {
    mach_vm_address_t a = allocation(4 * PAGE, 0), d = a;
    mach_vm_protect(task, a, PAGE, 0, VM_PROT_READ);
    mach_vm_inherit(task, a, 4 * PAGE, VM_INHERIT_NONE);
    expect(reallocate(a, 4 * PAGE, &d, 8 * PAGE, 0, 0, VM_FLAGS_ANYWHERE | FLAGS_TAG) == 0 && d == a,
           "did not grow in place into free space");
    expect(holds(d, 4 * PAGE, 8 * PAGE, a), "growing in place lost the contents");
    expect(region(d + 6 * PAGE) == VM_PROT_READ,
           "the growth does not take the first mapping's protection");
    fflush(stderr);
    pid_t pid = fork();
    if (pid == 0) _exit(region(d + 6 * PAGE) != -1);
    int status;
    expect(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0,
           "the growth does not take the first mapping's inheritance");
}

static void move(void) {
    mach_vm_address_t a = allocation(4 * PAGE, 1), d = 0;
    mach_vm_protect(task, a + 2 * PAGE, PAGE, 0, VM_PROT_READ);
    expect(reallocate(a, 4 * PAGE, &d, 8 * PAGE, 0, 0, VM_FLAGS_ANYWHERE | FLAGS_TAG) == 0 && d != a,
           "did not move a blocked allocation");
    expect(holds(d, 4 * PAGE, 8 * PAGE, a), "moving lost the contents");
    expect(region(d + 2 * PAGE) == VM_PROT_READ && region(d + 3 * PAGE) == VM_PROT_DEFAULT,
           "moved pages lost their protection");
    expect(region(a) == -1, "the source is still mapped");

    a = allocation(4 * PAGE, 1);
    d = 0;
    expect(reallocate(a, 4 * PAGE, &d, 8 * PAGE, 0x3fffff, VM_REALLOCATE_ZERO_FILL_SOURCE,
                      VM_FLAGS_ANYWHERE) == 0 &&
               (d & 0x3fffff) == 0,
           "a move ignored the alignment mask");
    expect(holds(d, 4 * PAGE, 8 * PAGE, a), "moving with a mask lost the contents");
    expect(region(a) == VM_PROT_DEFAULT && holds(a, 0, 4 * PAGE, 0),
           "the source was not zero-filled");
}

static void fixed(void) {
    mach_vm_address_t a = allocation(4 * PAGE, 1), free_at = allocation(8 * PAGE, 0);
    mach_vm_deallocate(task, free_at, 8 * PAGE);
    mach_vm_address_t d = free_at;
    expect(reallocate(a, 4 * PAGE, &d, 8 * PAGE, 0, 0, VM_FLAGS_FIXED) == 0 && d == free_at &&
               holds(d, 4 * PAGE, 8 * PAGE, a),
           "did not move to a free fixed address");

    mach_vm_address_t taken = allocation(8 * PAGE, 0);
    a = allocation(4 * PAGE, 1);
    d = taken;
    expect(reallocate(a, 4 * PAGE, &d, 8 * PAGE, 0, 0, VM_FLAGS_FIXED) == KERN_NO_SPACE,
           "moved over a mapping without VM_FLAGS_OVERWRITE");
    expect(reallocate(a, 4 * PAGE, &d, 8 * PAGE, 0, 0, VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE) == 0 &&
               holds(taken, 4 * PAGE, 8 * PAGE, a),
           "did not move over a mapping with VM_FLAGS_OVERWRITE");
    a = taken;
    d = a + 2 * PAGE;
    expect(reallocate(a, 4 * PAGE, &d, 8 * PAGE, 0, 0, VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE) ==
               KERN_INVALID_ADDRESS,
           "overwrote the source itself");
    d = ((free_at + 0xffff) & ~0xffffull) + PAGE;
    expect(reallocate(a, 4 * PAGE, &d, 8 * PAGE, 0xffff, 0, VM_FLAGS_FIXED) == KERN_INVALID_ADDRESS,
           "took a fixed address the mask forbids");
}

static void errors(void) {
    mach_vm_address_t a = allocation(8 * PAGE, 0), d = a;
    expect(reallocate(a, 8 * PAGE, &d, 4 * PAGE, 0, 0, VM_FLAGS_ANYWHERE) == KERN_INVALID_ARGUMENT,
           "shrank");
    expect(reallocate(a, 4 * PAGE - 8, &d, 8 * PAGE, 0, 0, VM_FLAGS_ANYWHERE) == KERN_INVALID_ARGUMENT,
           "took an unaligned size");
    expect(reallocate(a, 0, &d, 8 * PAGE, 0, 0, VM_FLAGS_ANYWHERE) == KERN_INVALID_ARGUMENT,
           "took an empty source");
    expect(reallocate(a, 4 * PAGE, &d, 8 * PAGE, 0, 2, VM_FLAGS_ANYWHERE) == KERN_INVALID_ARGUMENT,
           "took an unknown option");
    expect(reallocate(a, 4 * PAGE, &d, 8 * PAGE, 0, 0, VM_FLAGS_ANYWHERE | VM_FLAGS_PURGABLE) ==
               KERN_INVALID_ARGUMENT,
           "took VM_FLAGS_PURGABLE");
    mach_vm_deallocate(task, a + PAGE, PAGE);
    expect(reallocate(a, 4 * PAGE, &d, 8 * PAGE, 0, 0, VM_FLAGS_ANYWHERE) == KERN_INVALID_ADDRESS,
           "moved a source with a hole");
}

// Moved pages still shared copy-on-write with a child stay the child's too.
static void after_fork(void) {
    mach_vm_address_t a = allocation(4 * PAGE, 1), d = 0;
    int ready[2], done[2];
    pipe(ready);
    pipe(done);
    pid_t pid = fork();
    if (pid == 0) {
        char c;
        read(done[0], &c, 1);
        _exit(!holds(a, 4 * PAGE, 4 * PAGE, a));
    }
    expect(reallocate(a, 4 * PAGE, &d, 8 * PAGE, 0, 0, VM_FLAGS_ANYWHERE) == 0 && d != a,
           "did not move memory shared with a child");
    expect(holds(d, 4 * PAGE, 8 * PAGE, a), "moving copy-on-write pages lost the contents");
    fill(d, 4 * PAGE, 1);
    write(done[1], "", 1);
    int status;
    expect(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0,
           "the child saw a write to the moved pages");
}

// What libmalloc does with a huge allocation.
static void huge_realloc(void) {
    size_t size = 64 << 20;
    uint64_t *p = malloc(size);
    for (size_t i = 0; i < size / 8; i += 512) p[i] = i;
    p = realloc(p, 2 * size);
    int ok = p != NULL;
    for (size_t i = 0; ok && i < size / 8; i += 512) ok = p[i] == i;
    expect(ok, "realloc of a huge allocation lost its contents");
    free(p);
}

int main(int argc, char **argv) {
    task = mach_task_self();
    const char *mode = argc > 1 ? argv[1] : "";
    if (!strcmp(mode, "in-place")) in_place();
    else if (!strcmp(mode, "move")) move();
    else if (!strcmp(mode, "fixed")) fixed();
    else if (!strcmp(mode, "errors")) errors();
    else if (!strcmp(mode, "fork")) after_fork();
    else if (!strcmp(mode, "malloc")) huge_realloc();
    else {
        fprintf(stderr, "unknown mode %s\n", mode);
        return 2;
    }
    return failures != 0;
}
