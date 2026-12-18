// cc -O1 thread_name.c -o thread_name
// A thread names itself in the first process and in a forked child, and the
// kernel refuses to set controls on another process.
#include <errno.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

// From xnu's sys/proc_info.h.
#define PROC_INFO_CALL_SETCONTROL 5
#define PROC_SELFSET_THREADNAME 2

int __proc_info(int callnum, int pid, int flavor, uint64_t arg, void *buffer, int buffersize);

static int names_itself(const char *name) {
    char back[64];
    if (pthread_setname_np(name) != 0) {
        fprintf(stderr, "pthread_setname_np(%s) failed\n", name);
        return 0;
    }
    pthread_getname_np(pthread_self(), back, sizeof(back));
    return strcmp(back, name) == 0;
}

static int refuses_another_pid(pid_t other) {
    char name[] = "elsewhere";
    errno = 0;
    int r = __proc_info(PROC_INFO_CALL_SETCONTROL, other, PROC_SELFSET_THREADNAME, 0, name,
                        sizeof(name));
    return r == -1 && errno == EINVAL;
}

int main(void) {
    if (!names_itself("first process")) return 1;
    pid_t pid = fork();
    if (pid == 0) {
        int bad = !names_itself("forked child");
        bad |= !refuses_another_pid(getppid()) << 1;
        _exit(bad);
    }
    int status = -1;
    waitpid(pid, &status, 0);
    if (status != 0) {
        fprintf(stderr, "child failed: status %d\n", status);
        return 1;
    }
    return refuses_another_pid(pid) ? 0 : 2;
}
