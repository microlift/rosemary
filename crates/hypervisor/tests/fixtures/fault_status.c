#include <assert.h>
#include <signal.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

static void check_fault(volatile char *address, int signo) {
    pid_t child = fork();
    assert(child >= 0);
    if (!child)
        _exit(*address);
    int status;
    assert(waitpid(child, &status, 0) == child);
    assert(WIFSIGNALED(status) && WTERMSIG(status) == signo);
}

int main(void) {
    size_t size = getpagesize();
    void *p = mmap(NULL, size, PROT_NONE, MAP_ANON | MAP_PRIVATE, -1, 0);
    assert(p != MAP_FAILED);
    check_fault(p, SIGBUS);
    assert(munmap(p, size) == 0);
    check_fault(p, SIGSEGV);
    return 0;
}
