#include <assert.h>
#include <pthread.h>
#include <signal.h>
#include <unistd.h>

static volatile sig_atomic_t caught;

static void handler(int signo) {
    caught = signo;
}

static void *unblock(void *set) {
    assert(pthread_sigmask(SIG_UNBLOCK, set, NULL) == 0);
    assert(caught == SIGUSR1);
    return NULL;
}

int main(int argc, char **argv) {
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    assert(sigprocmask(SIG_BLOCK, &set, NULL) == 0);
    assert(kill(getpid(), SIGUSR1) == 0);
    assert(signal(SIGUSR1, handler) == SIG_DFL);
    assert(!caught);
    if (argc > 1) {
        pthread_t thread;
        assert(pthread_create(&thread, NULL, unblock, &set) == 0);
        assert(pthread_join(thread, NULL) == 0);
    } else {
        unblock(&set);
    }
    return 0;
}
