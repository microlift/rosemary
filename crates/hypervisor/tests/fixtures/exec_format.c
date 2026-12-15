#include <assert.h>
#include <errno.h>
#include <unistd.h>

int main(void) {
    execl("/usr/lib/dyld", "dyld", NULL);
    assert(errno == ENOEXEC);
    return 0;
}
