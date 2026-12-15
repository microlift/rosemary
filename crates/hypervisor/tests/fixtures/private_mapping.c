#include <assert.h>
#include <mach/mach.h>
#include <mach/mach_vm.h>
#include <string.h>

int main(int argc, char **argv) {
    mach_vm_size_t size = 2 * vm_page_size;
    mach_port_t task = mach_task_self(), entry;
    mach_vm_address_t src = 0, dst = 0;
    vm_prot_t rw = VM_PROT_READ | VM_PROT_WRITE;
    assert(mach_make_memory_entry_64(task, &size, 0, rw | MAP_MEM_NAMED_CREATE,
                                     &entry, MACH_PORT_NULL) == KERN_SUCCESS);
    assert(mach_vm_map(task, &src, size, 0, VM_FLAGS_ANYWHERE, entry, 0, FALSE,
                       rw, rw, VM_INHERIT_NONE) == KERN_SUCCESS);
    *(volatile int *)src = 41;
    *(volatile int *)(src + vm_page_size) = 73;
    if (strcmp(argv[1], "map")) {
        int overwrite = !strcmp(argv[1], "overwrite");
        vm_prot_t cur, max;
        int flags = overwrite ? VM_FLAGS_OVERWRITE : VM_FLAGS_ANYWHERE;
        if (overwrite)
            dst = src;
        assert(mach_vm_remap(task, &dst, size, 0, flags, task, src,
                             TRUE, &cur, &max, VM_INHERIT_NONE) == KERN_SUCCESS);
        if (overwrite) {
            src = 0;
            assert(mach_vm_map(task, &src, size, 0, VM_FLAGS_ANYWHERE, entry, 0,
                               FALSE, rw, rw, VM_INHERIT_NONE) == KERN_SUCCESS);
        }
    } else {
        assert(mach_vm_map(task, &dst, size, 0, VM_FLAGS_ANYWHERE, entry, 0, TRUE,
                           rw, rw, VM_INHERIT_NONE) == KERN_SUCCESS);
    }
    assert(*(volatile int *)dst == 41);
    assert(*(volatile int *)(dst + vm_page_size) == 73);
    *(volatile int *)dst = 42;
    assert(*(volatile int *)src == 41);
    return 0;
}
