#include <pthread.h>

// pthread_cleanup_push/pop are macros and must surround the call in one frame.
void rosemary_with_cleanup(void (*body)(void), void (*cleanup)(void *), void *arg) {
    pthread_cleanup_push(cleanup, arg);
    body();
    pthread_cleanup_pop(0);
}
