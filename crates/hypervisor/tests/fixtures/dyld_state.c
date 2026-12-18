// What the kernel tells a process about its own dynamic linker.
#include <assert.h>
#include <mach-o/dyld_images.h>
#include <mach-o/loader.h>
#include <mach/mach.h>
#include <stdint.h>
#include <string.h>

int amfi_check_dyld_policy_self(uint64_t input, uint64_t *output);

// dyld's AMFI_DYLD_OUTPUT_ALLOW_AT_PATH.
#define ALLOW_AT_PATH 1

int main(int argc, char **argv) {
    if (!strcmp(argv[1], "images")) {
        // The image list is the guest's own dyld's, not the companion's.
        struct task_dyld_info info;
        mach_msg_type_number_t count = TASK_DYLD_INFO_COUNT;
        assert(task_info(mach_task_self(), TASK_DYLD_INFO, (task_info_t)&info, &count) ==
               KERN_SUCCESS);
        assert(count == TASK_DYLD_INFO_COUNT);
        assert(info.all_image_info_format == TASK_DYLD_ALL_IMAGE_INFO_64);
        const struct dyld_all_image_infos *infos = (void *)info.all_image_info_addr;
        assert(info.all_image_info_size >= sizeof *infos);
        assert(infos->libSystemInitialized);
        assert(infos->dyldImageLoadAddress->magic == MH_MAGIC_64);
    } else {
        // A linker-signed program with no restrictions may use @rpath.
        uint64_t allowed = 0;
        assert(amfi_check_dyld_policy_self(0, &allowed) == 0);
        assert(allowed & ALLOW_AT_PATH);
    }
    return 0;
}
