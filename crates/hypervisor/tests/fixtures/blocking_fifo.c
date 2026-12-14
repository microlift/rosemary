#include <assert.h>
#include <fcntl.h>
#include <pthread.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static void *writer(void *unused) {
    usleep(200000);
    int fd = open("fifo", O_WRONLY);
    assert(fd >= 0);
    close(fd);
    return NULL;
}

int main(int argc, char **argv) {
    assert(mkfifo("fifo", 0600) == 0);
    pthread_t thread;
    assert(pthread_create(&thread, NULL, writer, NULL) == 0);
    int fd = !strcmp(argv[1], "openat") ? openat(AT_FDCWD, "fifo", O_RDONLY)
                                        : open("fifo", O_RDONLY);
    assert(fd >= 0);
    assert(pthread_join(thread, NULL) == 0);
    return 0;
}
