// cc -O1 ioctl_cloexec.c -o ioctl_cloexec
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc == 3) {
        int read_open = fcntl(atoi(argv[1]), F_GETFD) == 0;
        int write_closed = fcntl(atoi(argv[2]), F_GETFD) == -1 && errno == EBADF;
        if (!read_open) fputs("FIONCLEX: read end did not survive exec\n", stderr);
        if (!write_closed) fputs("FIOCLEX: write end survived exec\n", stderr);
        return !(read_open && write_closed);
    }

    int pipefd[2];
    if (pipe(pipefd) == -1 || ioctl(pipefd[1], FIOCLEX) == -1 ||
        fcntl(pipefd[0], F_SETFD, FD_CLOEXEC) == -1 || ioctl(pipefd[0], FIONCLEX) == -1) {
        perror("configure pipe");
        return 1;
    }

    char read_fd[16], write_fd[16];
    snprintf(read_fd, sizeof(read_fd), "%d", pipefd[0]);
    snprintf(write_fd, sizeof(write_fd), "%d", pipefd[1]);
    pid_t pid = fork();
    if (pid == 0) {
        execl(argv[0], argv[0], read_fd, write_fd, NULL);
        perror("exec");
        _exit(1);
    }
    int status;
    if (pid == -1 || waitpid(pid, &status, 0) == -1) {
        perror("fork/waitpid");
        return 1;
    }
    return status != 0;
}
