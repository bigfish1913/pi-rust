#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <fcntl.h>
#include <grp.h>
#include <string.h>

int main(int argc, char **argv) {
    // Usage: cg_launch <cgroup.procs path> <uid> <gid> <prog> [args...]
    if (argc < 5) {
        fprintf(stderr, "usage: cg_launch <procs_path> <uid> <gid> <prog> [args...]\n");
        return 2;
    }
    if (strncmp(argv[1], "/sys/fs/cgroup/rpi-eval/", 24) != 0) {
        fprintf(stderr, "refused: procs path outside /sys/fs/cgroup/rpi-eval/\n");
        return 9;
    }
    size_t plen = strlen(argv[1]);
    if (plen < 13 || strcmp(argv[1] + plen - 13, "/cgroup.procs") != 0) {
        fprintf(stderr, "refused: not a cgroup.procs file\n");
        return 10;
    }
    int fd = open(argv[1], O_WRONLY | O_CLOEXEC | O_NOFOLLOW);
    if (fd < 0) { perror("open cgroup.procs"); return 3; }
    char buf[32];
    int n = snprintf(buf, sizeof(buf), "%d\n", (int)getpid());
    if (write(fd, buf, n) != n) { perror("write cgroup.procs"); return 4; }
    close(fd);
    uid_t uid = (uid_t)atoi(argv[2]);
    gid_t gid = (gid_t)atoi(argv[3]);
    if (setgroups(0, NULL) != 0) { perror("setgroups"); return 5; }
    if (setgid(gid) != 0) { perror("setgid"); return 6; }
    if (setuid(uid) != 0) { perror("setuid"); return 7; }
    execvp(argv[4], &argv[4]);
    perror("execvp");
    return 127;
}
