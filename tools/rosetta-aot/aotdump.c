// Injected into an x86-64 process running under Rosetta 2 with
// DYLD_INSERT_LIBRARIES; dumps the .aot files mapped into it. See README.md.
//
//   cc -arch x86_64 -O2 -dynamiclib -o aotdump.dylib aotdump.c
//
// AOTDUMP_DIR  where to write; nothing happens without it
// AOTDUMP_ANON also dump anonymous executable regions (Rosetta's JIT cache)
//
// Writes map-start.txt and start_<addr>.bin at load, then map<N>.txt and
// <N>_<addr>.bin each time $AOTDUMP_DIR/trigger appears (it is deleted).
#include <fcntl.h>
#include <libproc.h>
#include <mach/mach.h>
#include <mach/mach_vm.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/param.h>
#include <sys/stat.h>
#include <unistd.h>

static const char *dir;

static int wanted(const char *path, const vm_region_submap_info_data_64_t *info) {
    if (!(info->protection & VM_PROT_READ))
        return 0;
    if (strstr(path, ".aot"))
        return 1;
    return !path[0] && (info->protection & VM_PROT_EXECUTE) && getenv("AOTDUMP_ANON");
}

static void dump_region(const char *tag, mach_vm_address_t addr, mach_vm_size_t size, FILE *map) {
    char out[MAXPATHLEN];
    snprintf(out, sizeof out, "%s/%s_%016llx.bin", dir, tag, addr);
    void *buf = malloc(size);
    mach_vm_size_t got = 0;
    // A read that faults would take the process down; this one fails instead.
    if (buf && mach_vm_read_overwrite(mach_task_self(), addr, size, (mach_vm_address_t)buf, &got) == KERN_SUCCESS) {
        int fd = open(out, O_CREAT | O_WRONLY | O_TRUNC, 0644);
        write(fd, buf, got);
        close(fd);
    } else {
        fprintf(map, "  read failed\n");
    }
    free(buf);
}

static void dump(const char *tag) {
    char out[MAXPATHLEN];
    snprintf(out, sizeof out, "%s/map%s.txt", dir, strcmp(tag, "start") ? tag : "-start");
    FILE *map = fopen(out, "w");
    if (!map)
        return;
    mach_vm_address_t addr = 0;
    for (;;) {
        mach_vm_size_t size;
        natural_t depth = 0;
        vm_region_submap_info_data_64_t info;
        mach_msg_type_number_t count = VM_REGION_SUBMAP_INFO_COUNT_64;
        if (mach_vm_region_recurse(mach_task_self(), &addr, &size, &depth, (vm_region_recurse_info_t)&info, &count)
            != KERN_SUCCESS)
            break;
        char path[MAXPATHLEN] = "";
        proc_regionfilename(getpid(), addr, path, sizeof path);
        fprintf(map, "%016llx %016llx prot=%d/%d tag=%u share=%d off=%llx %s\n", addr, addr + size, info.protection,
                info.max_protection, info.user_tag, info.share_mode, info.offset, path);
        if (wanted(path, &info))
            dump_region(tag, addr, size, map);
        addr += size;
    }
    fclose(map);
    fprintf(stderr, "aotdump: wrote %s\n", out);
}

static void *watch(void *unused) {
    char trigger[MAXPATHLEN], tag[16];
    snprintf(trigger, sizeof trigger, "%s/trigger", dir);
    for (int n = 0;; sleep(1)) {
        struct stat st;
        if (stat(trigger, &st) == 0) {
            unlink(trigger);
            snprintf(tag, sizeof tag, "%d", n++);
            dump(tag);
        }
    }
    return unused;
}

__attribute__((constructor)) static void init(void) {
    dir = getenv("AOTDUMP_DIR");
    if (!dir)
        return;
    mkdir(dir, 0755);
    dump("start");
    pthread_t thread;
    pthread_create(&thread, NULL, watch, NULL);
    pthread_detach(thread);
}
