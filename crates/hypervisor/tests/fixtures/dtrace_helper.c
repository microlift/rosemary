// cc -O1 dtrace_helper.c -o dtrace_helper
// DOF registration on /dev/dtracehelper, as dyld does it: generations, the
// per-process limit, removal, and what fork and exec do with the table.
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#define DTRACEHIOC_ADDDOF _IOW('h', 4, uint64_t)
#define DTRACEHIOC_REMOVE _IO('h', 2)
#define MAX_DOFS 1024

typedef struct {
    char mod[64];
    uint64_t addr;
    uint64_t dof;
} helper_t;

typedef struct {
    uint64_t count;
    helper_t helpers[];
} dofs_t;

static int helper_fd;
static int failures;

static void expect(int ok, const char *what) {
    if (!ok) {
        fprintf(stderr, "%s\n", what);
        failures++;
    }
}

// Register `count` DOF, returning 0 or errno; the first generation in *gen.
static int add(dofs_t *dofs, uint64_t count, uint64_t *gen) {
    dofs->count = count;
    uint64_t at = (uint64_t)dofs;
    if (ioctl(helper_fd, DTRACEHIOC_ADDDOF, &at) == -1) return errno;
    if (gen) *gen = dofs->helpers[0].dof;
    return 0;
}

static int remove_gen(uint64_t gen) {
    return ioctl(helper_fd, DTRACEHIOC_REMOVE, (int)gen) == -1 ? errno : 0;
}

int main(int argc, char **argv) {
    helper_fd = open("/dev/dtracehelper", O_RDWR);
    if (helper_fd == -1) {
        perror("open /dev/dtracehelper");
        return 1;
    }
    dofs_t *dofs = calloc(1, sizeof(dofs_t) + (MAX_DOFS + 1) * sizeof(helper_t));
    uint64_t first, gen;

    if (argc == 2) {
        // After exec: only dyld's registrations of this image came before.
        expect(add(dofs, 1, &first) == 0 && first == strtoull(argv[1], NULL, 0),
               "exec kept the old image's DOF");
        return failures != 0;
    }

    // dyld registered generations 1 to first - 1 before main.
    expect(add(dofs, 1, &first) == 0, "ADDDOF failed");
    uint64_t held = first;
    expect(add(dofs, 2, &gen) == 0 && gen == first + 1 && dofs->helpers[1].dof == first + 2,
           "each DOF in a call gets the next generation");
    held += 2;
    expect(remove_gen(first + 2) == 0, "REMOVE of a live generation failed");
    held--;
    expect(remove_gen(first + 2) == EINVAL, "REMOVE of a removed generation succeeded");
    expect(add(dofs, 1, &gen) == 0 && gen == first + 2, "generations follow the newest DOF held");
    held++;

    expect(add(dofs, 0, NULL) == EINVAL, "ADDDOF of no DOF succeeded");
    expect(add(dofs, MAX_DOFS + 1, NULL) == EINVAL, "ADDDOF past the limit succeeded");
    uint64_t bad = 8;
    expect(ioctl(helper_fd, DTRACEHIOC_ADDDOF, &bad) == -1 && errno == EFAULT,
           "ADDDOF of an unmapped list did not fault");
    expect(ioctl(helper_fd, DTRACEHIOC_ADDDOF, (void *)8) == -1 && errno == EFAULT,
           "ADDDOF with an unmapped argument did not fault");

    // A list that cannot be written back is still registered.
    dofs_t *ro = mmap(NULL, 16384, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
    ro->count = 1;
    mprotect(ro, 16384, PROT_READ);
    uint64_t at = (uint64_t)ro;
    expect(ioctl(helper_fd, DTRACEHIOC_ADDDOF, &at) == -1 && errno == EFAULT,
           "ADDDOF wrote back to a read-only list");
    held++;
    expect(add(dofs, 1, &gen) == 0 && gen == first + 4, "a list that faulted was not registered");
    held++;

    fflush(stderr);
    pid_t pid = fork();
    if (pid == 0) {
        expect(add(dofs, 1, &gen) == 0 && gen == first + 5, "fork did not copy the DOF table");
        held++;
        expect(add(dofs, MAX_DOFS - held, NULL) == 0, "ADDDOF up to the limit failed");
        expect(add(dofs, 1, NULL) == EINVAL, "ADDDOF past the process limit succeeded");
        _exit(failures != 0);
    }
    int status;
    expect(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0,
           "child failed");
    expect(add(dofs, 1, &gen) == 0 && gen == first + 5, "the child's DOF reached the parent");

    char expected[32];
    snprintf(expected, sizeof(expected), "%llu", (unsigned long long)first);
    pid = fork();
    if (pid == 0) {
        execl(argv[0], argv[0], expected, (char *)NULL);
        _exit(1);
    }
    expect(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0,
           "exec'd child failed");
    return failures != 0;
}
