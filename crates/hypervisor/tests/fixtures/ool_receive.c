// Threads that receive out-of-line memory at the same time each get a region
// of their own: its contents stay theirs until they deallocate it.
#include <assert.h>
#include <mach/mach.h>
#include <pthread.h>
#include <stdlib.h>
#include <string.h>

enum { RECEIVERS = 4, MESSAGES = 2000, PAGES = 2 };

struct message {
    mach_msg_header_t header;
    mach_msg_body_t body;
    mach_msg_ool_descriptor_t data;
    unsigned tag;
};

struct received {
    struct message m;
    mach_msg_trailer_t trailer;
};

static mach_port_t ports[RECEIVERS];

static int holds(const unsigned *words, size_t count, unsigned tag) {
    for (size_t i = 0; i < count; i++)
        if (words[i] != tag)
            return 0;
    return 1;
}

static void *receive(void *arg) {
    mach_port_t port = ports[(long)arg];
    for (int n = 0; n < MESSAGES; n++) {
        struct received r;
        assert(mach_msg(&r.m.header, MACH_RCV_MSG, 0, sizeof r, port,
                        MACH_MSG_TIMEOUT_NONE, MACH_PORT_NULL) == KERN_SUCCESS);
        const unsigned *words = r.m.data.address;
        size_t count = r.m.data.size / sizeof *words;
        assert(holds(words, count, r.m.tag));
        // Another receiver's region would change or vanish under this one.
        for (int spin = 0; spin < 100; spin++)
            assert(holds(words, count, r.m.tag));
        assert(vm_deallocate(mach_task_self(), (vm_address_t)words, r.m.data.size) ==
               KERN_SUCCESS);
    }
    return NULL;
}

int main(void) {
    size_t size = PAGES * vm_page_size;
    unsigned *buf = malloc(size);
    pthread_t threads[RECEIVERS];
    for (long i = 0; i < RECEIVERS; i++) {
        assert(mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &ports[i]) ==
               KERN_SUCCESS);
        assert(mach_port_insert_right(mach_task_self(), ports[i], ports[i],
                                      MACH_MSG_TYPE_MAKE_SEND) == KERN_SUCCESS);
        assert(pthread_create(&threads[i], NULL, receive, (void *)i) == 0);
    }
    for (unsigned n = 0; n < MESSAGES; n++) {
        for (int i = 0; i < RECEIVERS; i++) {
            unsigned tag = n * RECEIVERS + i + 1;
            for (size_t w = 0; w < size / sizeof *buf; w++)
                buf[w] = tag;
            struct message m = {
                .header = {
                    .msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0) |
                                 MACH_MSGH_BITS_COMPLEX,
                    .msgh_size = sizeof m,
                    .msgh_remote_port = ports[i],
                },
                .body = {.msgh_descriptor_count = 1},
                .data = {
                    .address = buf,
                    .size = (mach_msg_size_t)size,
                    .deallocate = FALSE,
                    .copy = MACH_MSG_VIRTUAL_COPY,
                    .type = MACH_MSG_OOL_DESCRIPTOR,
                },
                .tag = tag,
            };
            assert(mach_msg(&m.header, MACH_SEND_MSG, sizeof m, 0, MACH_PORT_NULL,
                            MACH_MSG_TIMEOUT_NONE, MACH_PORT_NULL) == KERN_SUCCESS);
        }
    }
    for (int i = 0; i < RECEIVERS; i++)
        assert(pthread_join(threads[i], NULL) == 0);
    return 0;
}
