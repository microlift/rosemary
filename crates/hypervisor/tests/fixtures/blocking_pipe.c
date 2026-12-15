#include <assert.h>
#include <pthread.h>
#include <sys/uio.h>
#include <unistd.h>

static void *writer(void *arg) {
    const int fd = *(const int *)arg;
    // Let the reader enter read() while the pipe is still empty.
    usleep(200000);
    char byte = 'x';
    struct iovec iov = { .iov_base = &byte, .iov_len = sizeof(byte) };
    assert(writev(fd, &iov, 1) == sizeof(byte));
    return NULL;
}

int main(void) {
    int pipe_fd[2];
    pthread_t thread;
    char byte;
    assert(pipe(pipe_fd) == 0);
    assert(pthread_create(&thread, NULL, writer, &pipe_fd[1]) == 0);
    assert(read(pipe_fd[0], &byte, sizeof(byte)) == sizeof(byte));
    assert(byte == 'x');
    assert(pthread_join(thread, NULL) == 0);
    return 0;
}
