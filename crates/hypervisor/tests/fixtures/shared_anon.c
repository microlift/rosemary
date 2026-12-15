#include <assert.h>
#include <mach/mach.h>
#include <mach/mach_vm.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

int main(int argc, char **argv) {
    size_t page = getpagesize();
    volatile char *p = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
                            MAP_SHARED | MAP_ANON, -1, 0);
    assert(p != MAP_FAILED);
    p[0] = 1;
    pid_t child = fork();
    assert(child >= 0);
    if (!child) {
        p[0] = 2;
        p[page] = 42;
        _exit(0);
    }
    int status;
    assert(waitpid(child, &status, 0) == child && status == 0);
    assert(p[0] == 2);
    if (argc == 1) {
        assert(p[page] == 42);
        return 0;
    }

    // Only the first child has touched this page when the next fork copies it.
    assert(mach_vm_inherit(mach_task_self(), (mach_vm_address_t)p + page,
                           page, VM_INHERIT_COPY) == KERN_SUCCESS);
    child = fork();
    assert(child >= 0);
    if (!child) {
        assert(p[page] == 42);
        p[page] = 3;
        _exit(0);
    }
    assert(waitpid(child, &status, 0) == child && status == 0);
    assert(p[page] == 42);
    return 0;
}
