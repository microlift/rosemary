// cc -O1 kern_control.c -o kern_control
// CTLIOCGINFO resolves a kernel control's name to its id.
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/kern_control.h>
#include <sys/socket.h>
#include <sys/sys_domain.h>

int main(void) {
    int fd = socket(PF_SYSTEM, SOCK_DGRAM, SYSPROTO_CONTROL);
    if (fd == -1) {
        perror("socket");
        return 1;
    }
    struct ctl_info info = {0};
    strlcpy(info.ctl_name, "com.apple.network.statistics", sizeof(info.ctl_name));
    if (ioctl(fd, CTLIOCGINFO, &info) == -1 || info.ctl_id == 0) {
        perror("CTLIOCGINFO of a registered control");
        return 1;
    }
    struct ctl_info missing = {0};
    strlcpy(missing.ctl_name, "org.rosemary.no-such-control", sizeof(missing.ctl_name));
    if (ioctl(fd, CTLIOCGINFO, &missing) != -1 || errno != ENOENT) {
        fputs("CTLIOCGINFO of an unregistered control did not fail with ENOENT\n", stderr);
        return 1;
    }
    return 0;
}
