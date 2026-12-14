// A guest that checks what processes and threads owe each other: record locks, scripts
// run by execve, and a thread created suspended.
// cc -O1 processes.c -o processes
// Exits 1 if a check fails. Run it on the host too: it passes there.
#include <errno.h>
#include <fcntl.h>
#include <mach/mach.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

int pthread_create_suspended_np(pthread_t *, const pthread_attr_t *, void *(*)(void *), void *);

static int failures;

static void check(int ok, const char *what) {
    printf("%s: %s\n", ok ? "ok" : "FAILED", what);
    fflush(stdout);
    failures += !ok;
}

static int lock(int fd, int cmd, short type) {
    struct flock l = {.l_type = type, .l_whence = SEEK_SET, .l_len = 1};
    return fcntl(fd, cmd, &l);
}

static int status_of(pid_t pid) {
    int status = -1;
    waitpid(pid, &status, 0);
    return status;
}

static void locks(void) {
    char path[] = "/tmp/processes.XXXXXX";
    int fd = mkstemp(path), ready[2];
    pipe(ready);
    check(lock(fd, F_SETLK, F_WRLCK) == 0, "the parent takes a lock");
    pid_t pid = fork();
    if (pid == 0) {
        struct flock l = {.l_type = F_WRLCK, .l_whence = SEEK_SET, .l_len = 1};
        int bad = lock(fd, F_SETLK, F_WRLCK) == 0 || errno != EAGAIN;
        bad |= (fcntl(fd, F_GETLK, &l) != 0 || l.l_type != F_WRLCK || l.l_pid != getppid()) << 1;
        write(ready[1], "", 1);
        bad |= (lock(fd, F_SETLKW, F_WRLCK) != 0) << 2;
        _exit(bad);
    }
    char byte;
    read(ready[0], &byte, 1);
    usleep(50000);
    int status;
    check(waitpid(pid, &status, WNOHANG) == 0, "a child waits for it");
    lock(fd, F_SETLK, F_UNLCK);
    check(status_of(pid) == 0, "and gets it when the parent lets go");
    check(lock(fd, F_SETLK, F_WRLCK) == 0, "which the child's exit frees");
    unlink(path);
}

static int run(const char *path) {
    pid_t pid = fork();
    if (pid == 0) {
        execl(path, path, "7", NULL);
        _exit(errno == ENOEXEC ? 99 : 98);
    }
    return status_of(pid);
}

static void scripts(void) {
    char path[] = "/tmp/processes.XXXXXX";
    int fd = mkstemp(path);
    dprintf(fd, "#!/bin/sh\nexit $1\n");
    fchmod(fd, 0755);
    close(fd);
    check(run(path) == 7 << 8, "a script runs");
    fd = open(path, O_WRONLY | O_TRUNC);
    dprintf(fd, "exit $1\n");
    close(fd);
    check(run(path) == 99 << 8, "a file of no known format fails with ENOEXEC");
    unlink(path);
}

static _Atomic int ran;

static void *thread(void *arg) {
    ran = 1;
    return arg;
}

static void suspended(void) {
    pthread_t t;
    check(pthread_create_suspended_np(&t, NULL, thread, NULL) == 0, "a thread is made suspended");
    usleep(50000);
    check(!ran, "it does not run");
    check(thread_resume(pthread_mach_thread_np(t)) == KERN_SUCCESS, "it is resumed");
    alarm(10);
    pthread_join(t, NULL);
    alarm(0);
    check(ran, "and runs");
}

int main(void) {
    locks();
    scripts();
    suspended();
    return failures != 0;
}
