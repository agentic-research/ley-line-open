#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#include <arpa/inet.h>
#include <net/if.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#if __FreeBSD__
#include <kenv.h>
#include <libutil.h>
#include <sys/param.h>
#else
#include <sys/statfs.h>
#endif
#include <sys/time.h>
#include <sys/types.h>
#include <sys/wait.h>

#include <grp.h>

#if __linux__
#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/reboot.h>
#include <linux/seccomp.h>
#include <linux/vm_sockets.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <stddef.h>
#include <sys/prctl.h>
#include <sys/reboot.h>
#include <sys/syscall.h>
#endif

#include "dhcp.h"
#include "jsmn.h"

#ifdef SEV
#include "tee/snp_attest.h"
#endif

#define KRUN_EXIT_CODE_IOCTL 0x7602

#define KRUN_MAGIC "KRUN"
#define KRUN_FOOTER_LEN 12
#define CMDLINE_SECRET_PATH "/sfs/secrets/coco/cmdline"
#define CONFIG_FILE_PATH "/.krun_config.json"
#define MAX_PASS_SIZE 512
#define MAX_TOKENS 16384

static int jsoneq(const char *, jsmntok_t *, const char *);

#ifdef SEV
static char *sev_get_luks_passphrase(int *);
static char *snp_get_luks_passphrase(char *, char *, char *, int *);
#endif

char DEFAULT_KRUN_INIT[] = "/bin/sh";

#if __FreeBSD__
static char *get_kenv(const char *name)
{
    static char kenv_value[KENV_MVALLEN + 1];
    if (kenv(KENV_GET, name, kenv_value, KENV_MVALLEN + 1) < 0) {
        return NULL;
    }
    return kenv_value;
}

#define getenv get_kenv

#define _PATH_CONSOLE "/dev/console"
#define _PATH_DEVNULL "/dev/null"
#define _PATH_INITLOG "/init.log"
/*
 * Start a session and allocate a controlling terminal.
 * Only called by children of init after forking.
 */
static void open_console(void)
{
    int fd;

    /*
     * Try to open /dev/console.  Open the device with O_NONBLOCK to
     * prevent potential blocking on a carrier.
     */
    revoke(_PATH_CONSOLE);
    if ((fd = open(_PATH_CONSOLE, O_RDWR | O_NONBLOCK)) != -1) {
        (void)fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) & ~O_NONBLOCK);
        if (login_tty(fd) == 0)
            return;
        close(fd);
    }

    /* No luck.  Log output to file if possible. */
    if ((fd = open(_PATH_DEVNULL, O_RDWR)) == -1) {
        _exit(1);
    }
    if (fd != STDIN_FILENO) {
        dup2(fd, STDIN_FILENO);
        close(fd);
    }
    fd = open(_PATH_INITLOG, O_WRONLY | O_APPEND | O_CREAT, 0644);
    if (fd == -1)
        dup2(STDIN_FILENO, STDOUT_FILENO);
    else if (fd != STDOUT_FILENO) {
        dup2(fd, STDOUT_FILENO);
        close(fd);
    }
    dup2(STDOUT_FILENO, STDERR_FILENO);
}

#define KRUN_CONFIG_ISO_DEV "/dev/iso9660/KRUN_CONFIG"
#define ISO_CONFIG_FILE_PATH "/mnt/krun_config.json"

bool config_file_from_iso(const char **path)
{
    const char *iov_args[] = {"fstype", "cd9660", "fspath",
                              "/mnt",   "from",   KRUN_CONFIG_ISO_DEV};

    const int iovlen = sizeof(iov_args) / sizeof(iov_args[0]);
    struct iovec iov[iovlen];
    int i;

    struct stat st;
    // mkdir can fail with read-only fs error,
    // so we rather check if /mnt exists first
    if (stat("/mnt", &st) != 0) {
        if (errno != ENOENT) {
            perror("stat(/mnt)");
            exit(-1);
        }
        if (mkdir("/mnt", 0755) < 0) {
            perror("mkdir(/mnt)");
            exit(-1);
        }
    }

    for (i = 0; i < iovlen; i++) {
        iov[i].iov_base = (void *)iov_args[i];
        iov[i].iov_len = strlen(iov_args[i]) + 1;
    }

    if (nmount(iov, iovlen, MNT_RDONLY) < 0) {
        *path = NULL;
        return false;
    }
    *path = ISO_CONFIG_FILE_PATH;
    return true;
}

int unmount_config_iso()
{
    return unmount("/mnt", 0);
}
#endif

static void setgid_wrapper(const char *gid)
{
    char *endptr;
    errno = 0;
    unsigned long val = strtoul(gid, &endptr, 10);
    if (errno != 0 || *endptr != '\0' || val > (gid_t)-1) {
        printf("Can't parse GID\n");
        exit(125);
    }
    if (setgroups(0, NULL) != 0 || setgid((gid_t)val) != 0) {
        printf("Can't set GID\n");
        exit(125);
    }
}

static void setuid_wrapper(const char *uid)
{
    char *endptr;
    errno = 0;
    unsigned long val = strtoul(uid, &endptr, 10);
    if (errno != 0 || *endptr != '\0' || val > (uid_t)-1) {
        printf("Can't parse UID\n");
        exit(125);
    }
    if (setuid((uid_t)val) != 0) {
        printf("Can't set UID\n");
        exit(125);
    }
}

static void set_rlimits(const char *rlimits)
{
    unsigned long long int lim_id, lim_cur, lim_max;
    struct rlimit rlim;
    char *item = (char *)rlimits;

    while (1) {
        lim_id = lim_cur = lim_max = ULLONG_MAX;

        lim_id = strtoull(item, &item, 10);
        if (lim_id == ULLONG_MAX) {
            printf("Invalid rlimit ID\n");
            break;
        }

        item++;
        lim_cur = strtoull(item, &item, 10);
        item++;
        lim_max = strtoull(item, &item, 10);

        rlim.rlim_cur = lim_cur;
        rlim.rlim_max = lim_max;
        if (setrlimit(lim_id, &rlim) != 0) {
            printf("Error setting rlimit for ID=%lld\n", lim_id);
        }

        if (*item != '\0') {
            item++;
        } else {
            break;
        }
    }
}

#ifdef SEV
/*
 * The LUKS passphrase is obtained from a KBS attestation server, complete an
 * SNP attestation to get the passphrase.
 */
static char *get_luks_passphrase(int *pass_len)
{
    int fd, ret, num_tokens, wid_found, url_found, tee_found, tee_data_found;
    uint64_t dev_size, tc_size;
    char wid[256], url[256], *tc_json, *tok_start, *tok_end;
    char footer[KRUN_FOOTER_LEN], tee[256], tee_data[256], *return_str;
    jsmn_parser parser;
    jsmntok_t *tokens;
    size_t tok_size;

    return_str = NULL;

    /*
     * If a user registered the TEE config data disk with
     * krun_set_data_disk(), it would appear as /dev/vdb in the guest.
     * Mount this device and read the config.
     */
    if (mkdir("/dev", 0755) < 0 && errno != EEXIST) {
        perror("mkdir(/dev)");
        goto finish;
    }

    if (mount("devtmpfs", "/dev", "devtmpfs", MS_RELATIME, NULL) < 0 &&
        errno != EBUSY) {
        perror("mount(devtmpfs)");

        goto rmdir_dev;
    }

    fd = open("/dev/vda", O_RDONLY);
    if (fd < 0) {
        perror("open(/dev/vda)");

        goto umount_dev;
    }

    ret = ioctl(fd, BLKGETSIZE64, &dev_size);
    if (ret != 0) {
        perror("ioctl(BLKGETSIZE64)");

        goto close_dev;
    }

    if (lseek(fd, dev_size - KRUN_FOOTER_LEN, SEEK_SET) == -1) {
        perror("lseek(END - KRUN_FOOTER_LEN)");

        goto close_dev;
    }

    ret = read(fd, &footer[0], KRUN_FOOTER_LEN);
    if (ret != KRUN_FOOTER_LEN) {
        perror("read(KRUN_FOOTER_LEN)");

        goto close_dev;
    }

    if (memcmp(&footer[0], KRUN_MAGIC, 4) != 0) {
        printf("Couldn't find KRUN footer signature, falling back to SEV\n");
        return_str = sev_get_luks_passphrase(pass_len);

        goto close_dev;
    }

    tc_size = *(uint64_t *)&footer[4];

    if (lseek(fd, dev_size - tc_size - KRUN_FOOTER_LEN, SEEK_SET) == -1) {
        perror("lseek(END - tc_size - KRUN_FOOTER_LEN)");

        goto close_dev;
    }

    tc_json = malloc(tc_size + 1);
    if (tc_json == NULL) {
        perror("malloc(tc_size)");

        goto close_dev;
    }

    ret = read(fd, tc_json, tc_size);
    if (ret != tc_size) {
        perror("read(tc_size)");

        goto free_mem;
    }
    tc_json[tc_size] = '\0';

    /*
     * Parse the TEE config's workload_id and attestation_url field.
     */
    jsmn_init(&parser);

    tokens = (jsmntok_t *)malloc(sizeof(jsmntok_t) * MAX_TOKENS);
    if (tokens == NULL) {
        perror("malloc(jsmntok_t)");

        goto free_mem;
    }

    num_tokens =
        jsmn_parse(&parser, tc_json, strlen(tc_json), tokens, MAX_TOKENS);
    if (num_tokens < 0) {
        printf("Unable to allocate JSON tokens\n");

        goto free_mem;
    } else if (num_tokens < 1 || tokens[0].type != JSMN_OBJECT) {
        printf("Unable to find object in TEE configuration file\n");

        goto free_mem;
    }

    wid_found = url_found = tee_found = tee_data_found = 0;

    for (int i = 1; i < num_tokens - 1; ++i) {
        tok_start = tc_json + tokens[i + 1].start;
        tok_end = tc_json + tokens[i + 1].end;
        tok_size = tok_end - tok_start;
        if (!jsoneq(tc_json, &tokens[i], "workload_id")) {
            strncpy(wid, tok_start, tok_size);
            wid_found = 1;
        } else if (!jsoneq(tc_json, &tokens[i], "attestation_url")) {
            strncpy(url, tok_start, tok_size);
            url_found = 1;
        } else if (!jsoneq(tc_json, &tokens[i], "tee")) {
            strncpy(tee, tok_start, tok_size);
            tee_found = 1;
        } else if (!jsoneq(tc_json, &tokens[i], "tee_data")) {
            strncpy(tee_data, tok_start, tok_size);
            tee_data_found = 1;
        }
    }

    if (!wid_found) {
        printf("Unable to find attestation workload ID\n");

        goto free_mem;
    } else if (!url_found) {
        printf("Unable to find attestation server URL\n");

        goto free_mem;
    } else if (!tee_found) {
        printf("Unable to find TEE generation server URL\n");

        goto free_mem;
    }

    if (strcmp(tee, "snp") == 0) {
        if (tee_data_found == 0) {
            printf("Unable to find SNP generation\n");
            goto free_mem;
        }

        return_str = snp_get_luks_passphrase(url, wid, tee_data, pass_len);
    } else if (strcmp(tee, "sev") == 0) {
        return_str = sev_get_luks_passphrase(pass_len);
    }

free_mem:
    free(tc_json);

close_dev:
    close(fd);

umount_dev:
    umount("/dev");

rmdir_dev:
    rmdir("/dev");

finish:
    return return_str;
}

static char *snp_get_luks_passphrase(char *url, char *wid, char *tee_data,
                                     int *pass_len)
{
    char *pass;

    pass = (char *)malloc(MAX_PASS_SIZE);
    if (pass == NULL) {
        return NULL;
    }

    if (snp_attest(pass, url, wid, tee_data) == 0) {
        *pass_len = strlen(pass);
        return pass;
    }

    free(pass);

    return NULL;
}

static char *sev_get_luks_passphrase(int *pass_len)
{
    char *pass = NULL;
    int len;
    int fd;

    pass = getenv("KRUN_PASS");
    if (pass) {
        *pass_len = strnlen(pass, MAX_PASS_SIZE);
        return pass;
    }
    if (mkdir("/sfs", 0755) < 0 && errno != EEXIST) {
        perror("mkdir(/sfs)");
        return NULL;
    }

    if (mount("securityfs", "/sfs", "securityfs",
              MS_NODEV | MS_NOEXEC | MS_NOSUID | MS_RELATIME, NULL) < 0) {
        perror("mount(/sfs)");
        goto cleanup_dir;
    }

    fd = open(CMDLINE_SECRET_PATH, O_RDONLY);
    if (fd < 0) {
        goto cleanup_sfs;
    }

    pass = malloc(MAX_PASS_SIZE);
    if (!pass) {
        goto cleanup_fd;
    }

    if ((len = read(fd, pass, MAX_PASS_SIZE)) < 0) {
        free(pass);
        pass = NULL;
    } else {
        *pass_len = len;
        unlink(CMDLINE_SECRET_PATH);
    }

cleanup_fd:
    close(fd);
cleanup_sfs:
    umount("/sfs");
cleanup_dir:
    rmdir("/sfs");

    return pass;
}

static int chroot_luks()
{
    char *pass;
    int pass_len;
    int pid;
    int pipefd[2];
    int wstatus;

    pass = get_luks_passphrase(&pass_len);
    if (!pass) {
        printf("Couldn't find LUKS passphrase\n");
        return -1;
    }

    printf("Unlocking LUKS root filesystem\n");

    if (mount("proc", "/proc", "proc",
              MS_NODEV | MS_NOEXEC | MS_NOSUID | MS_RELATIME, NULL) < 0) {
        perror("mount(/proc)");
        return -1;
    }

    pipe(pipefd);

    pid = fork();
    if (pid == 0) {
        close(pipefd[1]);
        dup2(pipefd[0], 0);
        close(pipefd[0]);

        if (execl("/sbin/cryptsetup", "cryptsetup", "open", "/dev/vda",
                  "luksroot", "-", NULL) < 0) {
            perror("execl");
            return -1;
        }
    } else {
        write(pipefd[1], pass, strnlen(pass, pass_len));
        close(pipefd[1]);
        waitpid(pid, &wstatus, 0);
    }

    memset(pass, 0, pass_len);

    printf("Mounting LUKS root filesystem\n");

    if (mount("/dev/mapper/luksroot", "/luksroot", "ext4", 0, NULL) < 0) {
        perror("mount(/luksroot)");
        return -1;
    }

    chdir("/luksroot");

    if (mount(".", "/", NULL, MS_MOVE, NULL)) {
        perror("remount root");
        return -1;
    }
    chroot(".");

    return 0;
}
#endif

/*
 * Why init is stopping the guest, kept until stop_guest() can say it where
 * the host will read it: the console init inherits from the kernel need
 * not reach the host, the krun console ports do, and those exist only
 * once /sys and /dev are mounted.
 */
static char stop_reason[512];

static void record_stop_reason(const char *format, ...)
    __attribute__((format(printf, 1, 2)));

static void record_stop_reason(const char *format, ...)
{
    va_list args;

    va_start(args, format);
    vsnprintf(stop_reason, sizeof(stop_reason), format, args);
    va_end(args);
}

#if __linux__
/*
 * Whether every component of the absolute `path` is a real directory, not
 * a link or anything else, examined without following links (lstat). With
 * `include_last` false the last component is left out, for a target that
 * is about to be created. A path that is relative, too long to examine, or
 * holds an empty component (`//`, a trailing `/`, on which lstat would
 * follow a link) or a `.` or `..` component (each prefix would be a real
 * directory, yet the path would name another) is not one.
 *
 * mount(2) and mkdir(2) follow a link anywhere in their path, so a rootfs
 * that holds `work -> usr/bin` would get the mount over usr/bin, covering
 * the very executable the run verified (ley-line-open-10b516). Nothing in
 * the guest but init runs yet, and the host side of the root and of each
 * share is the embedder's, which is trusted, so no one can swap a
 * component between this walk and the mount.
 */
static bool has_dot_component(const char *path)
{
    const char *c = path;

    while ((c = strchr(c, '/')) != NULL) {
        c++;
        if (c[0] == '.' && (c[1] == '/' || c[1] == '\0')) {
            return true;
        }
        if (c[0] == '.' && c[1] == '.' && (c[2] == '/' || c[2] == '\0')) {
            return true;
        }
    }
    return false;
}

static bool real_directory_path(const char *path, bool include_last)
{
    char prefix[PATH_MAX];
    size_t length = strlen(path);
    size_t end = length;
    size_t i;
    struct stat existing;

    if (path[0] != '/' || length >= sizeof(prefix) || strstr(path, "//") ||
        (length > 1 && path[length - 1] == '/') || has_dot_component(path)) {
        return false;
    }
    if (!include_last) {
        /* The parent: up to, not including, the last '/' ("" for "/x"). */
        end = (size_t)(strrchr(path, '/') - path);
    }
    for (i = 1; i <= end; i++) {
        if (i < end && path[i] != '/') {
            continue;
        }
        memcpy(prefix, path, i);
        prefix[i] = '\0';
        if (lstat(prefix, &existing) < 0 || !S_ISDIR(existing.st_mode)) {
            return false;
        }
    }
    return true;
}

/* Refuse, by name, to mount over `path` unless it is a real directory. */
static int refuse_unless_real_directory(const char *path)
{
    if (!real_directory_path(path, true)) {
        record_stop_reason("%s is not a directory, refusing to mount over it",
                           path);
        return -1;
    }
    return 0;
}
#endif

#if __linux__ && !defined(TDX)
/*
 * A writable /tmp for the workload, which POSIX programs assume and which a
 * rootfs need not carry (an image's empty tmp/ holds no file, so a rootfs
 * built from it has none): a tmpfs, mode 1777 like any /tmp, nosuid and
 * nodev, mounted before the workload starts. It is memory-backed and
 * per-boot, so nothing written there outlives the guest or reaches the
 * host, and it adds no reach. Whatever the rootfs holds under tmp/ is
 * hidden beneath it.
 *
 * Its size is bounded at TMP_SIZE_PERCENT of the guest's RAM. tmpfs pages
 * count against the guest's memory, which the hypervisor bounds; the
 * kernel's default of half of RAM would let /tmp alone take half of what
 * the workload was granted. A quarter gives a database or a build room for
 * its scratch files. A write past the bound fails with ENOSPC. /dev/shm
 * keeps the kernel default, so the two together can pin three quarters of
 * the guest's RAM; either way the guest cannot exceed what its grant sized
 * the VM at, and the bound is a usability limit inside the guest, which
 * the workload can remount, not a security boundary.
 *
 * TDX builds use /tmp for their root volume and keep upstream's handling.
 */
#define TMP_SIZE_PERCENT 25

static int mount_tmp(void)
{
    char options[32];
    struct stat existing;

    if (mkdir("/tmp", 01777) < 0 && errno != EEXIST) {
        perror("mkdir(/tmp)");
        return -1;
    }
    /*
     * mount(2) follows a symbolic link in its target, so a rootfs whose
     * tmp is a link would get the tmpfs wherever the link points. Only a
     * real directory is mounted over; anything else stops the guest.
     */
    if (lstat("/tmp", &existing) < 0 || !S_ISDIR(existing.st_mode)) {
        record_stop_reason("/tmp is not a directory, refusing to mount over it");
        return -1;
    }
    snprintf(options, sizeof(options), "mode=1777,size=%d%%", TMP_SIZE_PERCENT);
    if (mount("tmpfs", "/tmp", "tmpfs", MS_NODEV | MS_NOSUID | MS_RELATIME,
              options) < 0) {
        perror("mount(/tmp)");
        return -1;
    }
    return 0;
}
#endif

static int mount_filesystems()
{
#if __linux__
    char *const DIRS_LEVEL1[] = {"/dev", "/proc", "/sys"};
    char *const DIRS_LEVEL2[] = {"/dev/pts", "/dev/shm"};
    int i;

    for (i = 0; i < 3; ++i) {
        if (mkdir(DIRS_LEVEL1[i], 0755) < 0 && errno != EEXIST) {
            printf("Error creating directory (%s)\n", DIRS_LEVEL1[i]);
            return -1;
        }
        /*
         * mkdir leaves an existing link in place, and mount(2) would follow
         * it. /dev/pts, /dev/shm and /sys/fs/cgroup sit inside the kernel's
         * own filesystems mounted here, which an image cannot populate.
         */
        if (refuse_unless_real_directory(DIRS_LEVEL1[i]) < 0) {
            return -1;
        }
    }

    if (mount("devtmpfs", "/dev", "devtmpfs", MS_RELATIME, NULL) < 0 &&
        errno != EBUSY) {
        perror("mount(/dev)");
        return -1;
    }

    /*
     * Best effort loosen /dev/kvm permissions to allow nested virtualization by
     * unprivileged processes inside the microVM (usually a single purpose
     * environment). Log errors but don't log ENOENT since the guest kernel may
     * not support KVM or nested virtualization might not be enabled.
     */
    if (chmod("/dev/kvm", 0666) < 0 && errno != ENOENT) {
        perror("chmod(/dev/kvm)");
    }

    if (mount("proc", "/proc", "proc",
              MS_NODEV | MS_NOEXEC | MS_NOSUID | MS_RELATIME, NULL) < 0 &&
        errno != EBUSY) {
        perror("mount(/proc)");
        return -1;
    }

    if (mount("sysfs", "/sys", "sysfs",
              MS_NODEV | MS_NOEXEC | MS_NOSUID | MS_RELATIME, NULL) < 0 &&
        errno != EBUSY) {
        perror("mount(/sys)");
        return -1;
    }

    if (mount("cgroup2", "/sys/fs/cgroup", "cgroup2",
              MS_NODEV | MS_NOEXEC | MS_NOSUID | MS_RELATIME, NULL) < 0 &&
        errno != EBUSY) {
        perror("mount(/sys/fs/cgroup)");
        return -1;
    }

    for (i = 0; i < 2; ++i) {
        if (mkdir(DIRS_LEVEL2[i], 0755) < 0 && errno != EEXIST) {
            printf("Error creating directory (%s)\n", DIRS_LEVEL2[i]);
            return -1;
        }
    }

    if (mount("devpts", "/dev/pts", "devpts",
              MS_NOEXEC | MS_NOSUID | MS_RELATIME, NULL) < 0 &&
        errno != EBUSY) {
        perror("mount(/dev/pts)");
        return -1;
    }

    if (mount("tmpfs", "/dev/shm", "tmpfs", MS_NOEXEC | MS_NOSUID | MS_RELATIME,
              NULL) < 0 &&
        errno != EBUSY) {
        perror("mount(/dev/shm)");
        return -1;
    }

#ifndef TDX
    if (mount_tmp() < 0) {
        return -1;
    }
#endif

    /* May fail if already exists and that's fine. */
    symlink("/proc/self/fd", "/dev/fd");
#endif
    return 0;
}

/*
 * Parts of unescape_string are taken from libyajl:
 *
 * Copyright (c) 2007-2014, Lloyd Hilaiel <me@lloyd.io>
 *
 * Permission to use, copy, modify, and/or distribute this software for any
 * purpose with or without fee is hereby granted, provided that the above
 * copyright notice and this permission notice appear in all copies.
 *
 * THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
 * WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
 * MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
 * ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
 * WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
 * ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF
 * OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
 */
/* Do not worry about invalid JSON, it was already parsed by jsmn.  */
static void unescape_string(char *string, int len)
{
    unsigned char *val = (unsigned char *)string;
    unsigned char *end;
    int i = 0;

    end = val + len;
    while (val < end) {
        if (*val != '\\') {
            string[i++] = *val++;
            continue;
        }
        switch (*++val) {
        case 'n':
            string[i++] = '\n';
            val++;
            break;
        case 't':
            string[i++] = '\t';
            val++;
            break;
        case 'r':
            string[i++] = '\r';
            val++;
            break;
        case 'b':
            string[i++] = '\b';
            val++;
            break;
        case 'f':
            string[i++] = '\f';
            val++;
            break;
        case '\\':
            string[i++] = '\\';
            val++;
            break;
        case '\"':
            string[i++] = '\"';
            val++;
            break;
        case '/':
            string[i++] = '/';
            val++;
            break;
        case 'u':
            /*
             * jsmn (jsmn_parse_string) has already decoded this escape in
             * place: it admits only \u0000-\u007F and stores the byte where
             * the fourth hex digit was, at val[4], so the hex is no longer
             * there to read. Take that byte and step past the escape. The
             * upstream decoder re-read the hex from the 'u' and wrote nothing
             * useful; its output came right only because the main loop then
             * copied val[4] over it.
             */
            if (end - val < 5) {
                val = end;
                break;
            }
            string[i++] = val[4];
            val += 5;
            break;
        default:
            /* jsmn admits no other escape; copy it rather than loop. */
            string[i++] = '\\';
            break;
        }
    }
    string[i] = '\0';
}

static void config_parse_env(char *data, jsmntok_t *token)
{
    jsmntok_t *tenv;
    char *env, *env_val;
    int len;
    int i;

    for (i = 0; i < token->size; i++) {
        tenv = &token[i + 1];

        env = data + tenv->start;
        len = tenv->end - tenv->start;

        unescape_string(env, len);

        env_val = strstr(env, "=");
        if (!env_val) {
            continue;
        }

        env[len] = '\0';
        *env_val = '\0';
        env_val++;

        if ((strcmp(env, "HOME") == 0) || (strcmp(env, "TERM") == 0)) {
            setenv(env, env_val, 1);
        } else {
            setenv(env, env_val, 0);
        }
    }
}

static char **config_parse_args(char *data, jsmntok_t *token)
{
    jsmntok_t *targ;
    char *arg, *value;
    char **argv;
    int len;
    int i;
    const int n_args = token->size;

    argv = malloc((n_args + 1) * sizeof(char *));
    if (!argv) {
        perror("malloc(config_parse_args)");
        return NULL;
    }

    for (i = 0; i < n_args; i++) {
        targ = &token[i + 1];

        value = data + targ->start;
        len = targ->end - targ->start;

        arg = malloc(len + 1);
        if (!arg) {
            perror("malloc(config_parse_args arg)");
            while (--i >= 0)
                free(argv[i]);
            free(argv);
            return NULL;
        }
        memcpy(arg, value, len);
        arg[len] = '\0';

        unescape_string(arg, len);

        argv[i] = arg;
    }

    if (i == 0) {
        free(argv);
        argv = NULL;
    } else {
        argv[i] = NULL;
    }

    return argv;
}

static char *config_parse_string(char *data, jsmntok_t *token)
{
    char *string;
    char *val;
    int len;

    val = data + token->start;
    len = token->end - token->start;
    if (!len) {
        return NULL;
    }

    string = malloc(len + 1);

    if (!string) {
        return NULL;
    }
    memcpy(string, val, len);
    string[len] = '\0';

    unescape_string(string, len);

    return string;
}

static int jsoneq(const char *json, jsmntok_t *tok, const char *s)
{
    if (tok->type == JSMN_STRING && (int)strlen(s) == tok->end - tok->start &&
        strncasecmp(json + tok->start, s, tok->end - tok->start) == 0) {
        return 0;
    }
    return -1;
}

char **concat_entrypoint_argv(char **entrypoint, char **config_argv)
{
    char **argv;
    int i, j;
    int n_args = 0;

    for (i = 0; entrypoint[i]; i++)
        n_args++;
    for (j = 0; config_argv[j]; j++)
        n_args++;

    argv = malloc((n_args + 1) * sizeof(char *));
    if (!argv) {
        perror("malloc(concat_entrypoint_argv)");
        return NULL;
    }

    for (i = 0; entrypoint[i]; i++) {
        argv[i] = entrypoint[i];
    }

    for (j = 0; config_argv[j]; i++, j++) {
        argv[i] = config_argv[j];
    }

    argv[i] = NULL;

    return argv;
}

static int config_parse_file(char ***argv, char **workdir, char **uid,
                             char **gid, const char *config_file)
{
    jsmn_parser parser;
    jsmntok_t *tokens;
    struct stat stat;
    char *data;
    off_t data_len;
    char **config_argv;
    char **entrypoint;
    int parsed_env, parsed_workdir, parsed_args, parsed_entrypoint, parsed_uid,
        parsed_gid;
    int num_tokens;
    int ret = -1;
    int fd;
    int i;

    fd = open(config_file, O_RDONLY);
    if (fd < 0) {
        return ret;
    }

    if (fstat(fd, &stat) != 0) {
        perror("Couldn't stat config file");
        goto cleanup_fd;
    }

    data_len = stat.st_size;
    data = malloc(data_len);
    if (!data) {
        perror("Couldn't allocate memory");
        goto cleanup_fd;
    }

    if (read(fd, data, data_len) < 0) {
        perror("Error reading config file");
        goto cleanup_data;
    }

    tokens = malloc(MAX_TOKENS * sizeof(jsmntok_t));
    if (!tokens) {
        perror("Couldn't allocate memory");
        goto cleanup_data;
    }

    jsmn_init(&parser);
    num_tokens = jsmn_parse(&parser, data, data_len, tokens, MAX_TOKENS);
    if (num_tokens < 0) {
        printf("Error parsing config file\n");
        goto cleanup_tokens;
    }

    if (num_tokens < 1 || tokens[0].type != JSMN_OBJECT) {
        printf("Couldn't find object in config file\n");
        goto cleanup_tokens;
    }

    config_argv = NULL;
    entrypoint = NULL;
    parsed_env = parsed_workdir = parsed_args = parsed_entrypoint = parsed_uid =
        parsed_gid = 0;

    for (i = 1;
         i < num_tokens && (!parsed_env || !parsed_args || !parsed_workdir ||
                            !parsed_entrypoint || !parsed_uid || !parsed_gid);
         i++) {
        if (!parsed_env && jsoneq(data, &tokens[i], "Env") == 0 &&
            (i + 1) < num_tokens && tokens[i + 1].type == JSMN_ARRAY) {
            config_parse_env(data, &tokens[i + 1]);
            parsed_env = 1;
        }

        if (!parsed_args && jsoneq(data, &tokens[i], "args") == 0 &&
            (i + 1) < num_tokens) {
            config_argv = config_parse_args(data, &tokens[i + 1]);
            parsed_args = 1;
        }

        if (!parsed_args && jsoneq(data, &tokens[i], "Cmd") == 0 &&
            (i + 1) < num_tokens) {
            config_argv = config_parse_args(data, &tokens[i + 1]);
            parsed_args = 1;
        }

        if (!parsed_workdir && jsoneq(data, &tokens[i], "WorkingDir") == 0 &&
            (i + 1) < num_tokens) {
            *workdir = config_parse_string(data, &tokens[i + 1]);
            parsed_workdir = 1;
        }

        if (!parsed_workdir && jsoneq(data, &tokens[i], "Cwd") == 0 &&
            (i + 1) < num_tokens) {
            *workdir = config_parse_string(data, &tokens[i + 1]);
            parsed_workdir = 1;
        }

        if (!parsed_entrypoint && jsoneq(data, &tokens[i], "Entrypoint") == 0 &&
            (i + 1) < num_tokens) {
            entrypoint = config_parse_args(data, &tokens[i + 1]);
            parsed_entrypoint = 1;
        }

        if (!parsed_gid && jsoneq(data, &tokens[i], "gid") == 0 &&
            (i + 1) < num_tokens) {
            *gid = config_parse_string(data, &tokens[i + 1]);
            parsed_gid = 1;
        }

        if (!parsed_uid && jsoneq(data, &tokens[i], "uid") == 0 &&
            (i + 1) < num_tokens) {
            *uid = config_parse_string(data, &tokens[i + 1]);
            parsed_uid = 1;
        }
    }

    if (config_argv && entrypoint) {
        *argv = concat_entrypoint_argv(entrypoint, config_argv);
    } else {
        *argv = config_argv;
    }

    ret = 0;

cleanup_tokens:
    free(tokens);
cleanup_data:
    free(data);
cleanup_fd:
    close(fd);

    return ret;
}

/* Whether `tok` is the JSON string `s`, byte for byte (no escapes). */
static int json_key_is(const char *json, const jsmntok_t *tok, const char *s)
{
    size_t len = strlen(s);
    return tok->type == JSMN_STRING && (size_t)(tok->end - tok->start) == len &&
           memcmp(json + tok->start, s, len) == 0;
}

/*
 * The exec config LLO's worker writes for KRUN_CONFIG_ARGV=1: one JSON
 * object whose only keys are "Cmd" (the workload's argv) and "Env"
 * ("KEY=VALUE" entries), each an array of strings, matched exactly and each
 * at most once. Only the object's own keys are keys: walking the top level
 * pair by pair, an argv element such as "uid" or "entrypoint" stays data.
 * Any other key, a value of another type, or a missing or empty Cmd refuses
 * the file. The file is read until all of it is in, since one read(2) on a
 * virtio-fs root may return fewer bytes than asked. On success *argv holds
 * Cmd and Env has been applied; returns 0, or -1.
 */
static int config_parse_exec(char ***argv, const char *config_file)
{
    jsmn_parser parser;
    jsmntok_t *tokens = NULL;
    jsmntok_t *cmd = NULL, *env = NULL;
    struct stat stat;
    char *data = NULL;
    off_t got = 0;
    int num_tokens, idx, pair, element;
    int ret = -1;
    int fd;

    fd = open(config_file, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    if (fd < 0) {
        perror("open exec config");
        return -1;
    }
    if (fstat(fd, &stat) != 0 || !S_ISREG(stat.st_mode) || stat.st_size <= 0) {
        printf("exec config is not a non-empty regular file\n");
        goto out;
    }
    data = malloc(stat.st_size);
    if (!data) {
        perror("malloc exec config");
        goto out;
    }
    while (got < stat.st_size) {
        ssize_t n = read(fd, data + got, stat.st_size - got);
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n <= 0) {
            perror("read exec config");
            goto out;
        }
        got += n;
    }

    tokens = malloc(MAX_TOKENS * sizeof(jsmntok_t));
    if (!tokens) {
        perror("malloc exec config tokens");
        goto out;
    }
    jsmn_init(&parser);
    num_tokens = jsmn_parse(&parser, data, stat.st_size, tokens, MAX_TOKENS);
    if (num_tokens < 1 || tokens[0].type != JSMN_OBJECT) {
        printf("exec config is not one JSON object\n");
        goto out;
    }

    idx = 1;
    for (pair = 0; pair < tokens[0].size; pair++) {
        jsmntok_t *key, *value;
        if (idx + 1 >= num_tokens) {
            goto refused;
        }
        key = &tokens[idx];
        value = &tokens[idx + 1];
        if (value->type != JSMN_ARRAY || idx + 2 + value->size > num_tokens) {
            goto refused;
        }
        for (element = 0; element < value->size; element++) {
            if (tokens[idx + 2 + element].type != JSMN_STRING) {
                goto refused;
            }
        }
        if (json_key_is(data, key, "Cmd") && !cmd) {
            cmd = value;
        } else if (json_key_is(data, key, "Env") && !env) {
            env = value;
        } else {
            goto refused;
        }
        idx += 2 + value->size;
    }
    if (idx != num_tokens || !cmd || cmd->size == 0) {
        goto refused;
    }

    if (env) {
        config_parse_env(data, env);
    }
    *argv = config_parse_args(data, cmd);
    ret = *argv ? 0 : -1;
    goto out;

refused:
    printf("exec config holds something other than a Cmd and an Env array of "
           "strings\n");
out:
    free(tokens);
    free(data);
    close(fd);
    return ret;
}

#ifdef __TIMESYNC__

#define TSYNC_PORT 123
#define BUFSIZE 8
#define NANOS_IN_SECOND 1000000000
/* Set clock if delta is bigger than 100ms */
#define DELTA_SYNC 100000000

void clock_worker()
{
    int sockfd, n;
    struct sockaddr_vm serveraddr;
    char buf[BUFSIZE];
    struct timespec gtime;
    struct timespec htime;
    uint64_t gtime_ns;
    uint64_t htime_ns;

    sockfd = socket(AF_VSOCK, SOCK_DGRAM, 0);
    if (sockfd < 0) {
        perror("Couldn't create timesync socket");
        return;
    }

    bzero((char *)&serveraddr, sizeof(serveraddr));
    serveraddr.svm_family = AF_VSOCK;
    serveraddr.svm_port = TSYNC_PORT;
    serveraddr.svm_cid = 3;

    bzero(buf, BUFSIZE);

    n = bind(sockfd, (struct sockaddr *)&serveraddr, sizeof(serveraddr));
    if (n < 0) {
        printf("Couldn't bind timesync socket\n");
        return;
    }

    while (1) {
        n = recv(sockfd, buf, BUFSIZE, 0);
        if (n < 0) {
            perror("Error in timesync recv");
            return;
        } else if (n != 8) {
            printf("Ignoring bogus timesync packet\n");
            continue;
        }

        htime_ns = *(uint64_t *)&buf[0];
        clock_gettime(CLOCK_REALTIME, &gtime);
        gtime_ns = gtime.tv_sec * NANOS_IN_SECOND;
        gtime_ns += gtime.tv_nsec;

        if (llabs(htime_ns - gtime_ns) > DELTA_SYNC) {
            htime.tv_sec = htime_ns / NANOS_IN_SECOND;
            htime.tv_nsec = htime_ns % NANOS_IN_SECOND;
            clock_settime(CLOCK_REALTIME, &htime);
        }
    }
}
#endif

int reopen_fd(int fd, char *path, int flags)
{
    int newfd = open(path, flags);
    if (newfd < 0) {
        printf("Failed to open '%s': %s\n", path, strerror(errno));
        return -1;
    }

    close(fd);
    if (dup2(newfd, fd) < 0) {
        perror("dup2");
        close(newfd);
        return -1;
    }
    close(newfd);
    return 0;
}

int setup_redirects()
{
    DIR *ports_dir = opendir("/sys/class/virtio-ports");
    if (ports_dir == NULL) {
        printf("Unable to open ports directory!\n");
        return -4;
    }

    char path[2048];
    char name_buf[1024];

    struct dirent *entry = NULL;
    while ((entry = readdir(ports_dir))) {
        char *port_identifier = entry->d_name;
        int result_len =
            snprintf(path, sizeof(path), "/sys/class/virtio-ports/%s/name",
                     port_identifier);

        // result was truncated
        if (result_len > sizeof(name_buf) - 1) {
            printf("Path buffer too small");
            return -1;
        }

        FILE *port_name_file = fopen(path, "r");
        if (port_name_file == NULL) {
            continue;
        }

        char *port_name = fgets(name_buf, sizeof(name_buf), port_name_file);
        fclose(port_name_file);

        if (port_name != NULL && strcmp(port_name, "krun-stdin\n") == 0) {
            // if previous snprintf didn't fail, this one cannot fail either
            snprintf(path, sizeof(path), "/dev/%s", port_identifier);
            reopen_fd(STDIN_FILENO, path, O_RDONLY);
        } else if (port_name != NULL &&
                   strcmp(port_name, "krun-stdout\n") == 0) {
            snprintf(path, sizeof(path), "/dev/%s", port_identifier);
            reopen_fd(STDOUT_FILENO, path, O_WRONLY);
        } else if (port_name != NULL &&
                   strcmp(port_name, "krun-stderr\n") == 0) {
            snprintf(path, sizeof(path), "/dev/%s", port_identifier);
            reopen_fd(STDERR_FILENO, path, O_WRONLY);
        }
    }

    closedir(ports_dir);
    return 0;
}

int is_virtiofs(const char *path)
{
    struct statfs fs;

    if (statfs(path, &fs) != 0) {
        perror("statfs");
        return -1;
    }

    // virtiofs magic number: 0x65735546
    return (fs.f_type == 0x65735546) ? 1 : 0;
}

void set_exit_code(int code)
{
    int fd;
    int ret;
    int virtiofs_check;

    // Only use the ioctl if virtiofs is used for root filesystem
    virtiofs_check = is_virtiofs("/");
    if (virtiofs_check < 0) {
        printf("Warning: Could not determine filesystem type for root\n");
    }

    if (virtiofs_check == 0) {
        // Root filesystem is not virtiofs, skip the ioctl
        return;
    }

    fd = open("/", O_RDONLY);
    if (fd < 0) {
        perror("Couldn't open root filesystem to report exit code");
        return;
    }

    ret = ioctl(fd, KRUN_EXIT_CODE_IOCTL, code);
    if (ret < 0) {
        perror("Error using the ioctl to set the exit code");
    }

    close(fd);
}

#if __linux__
/*
 * The exit status a guest reports when init stops it before the workload
 * runs: podman's and crun's code for a failure of the runtime itself, not
 * of the workload.
 */
#define STOP_EXIT_CODE 125

/*
 * Stop the guest before the workload runs, as a failure the host sees.
 *
 * Upstream init bailed out with exit(): PID 1 exiting panics the kernel,
 * and libkrun then reports exit status 0, so a refusal read on the host as
 * a run that succeeded, and its message, printed to the console init
 * inherits from the kernel, did not reach the host either. Instead: point
 * stdout and stderr at the krun console ports when they exist, say why,
 * record STOP_EXIT_CODE through the root filesystem as a workload's exit
 * status is recorded, and restart, which ends the VM.
 *
 * The ports exist once the kernel's own sysfs is on /sys and devtmpfs on
 * /dev. Before that, /sys and /dev are whatever the rootfs holds, so the
 * port names and nodes would be the image's, and the reason would be
 * written into the rootfs rather than to the host: the status alone then
 * reaches the host.
 */
static bool kernel_fs_at(const char *path, unsigned long magic)
{
    struct statfs fs;

    return statfs(path, &fs) == 0 && (unsigned long)fs.f_type == magic;
}

#define SYSFS_FS_MAGIC 0x62656572UL
#define DEVTMPFS_FS_MAGIC 0x01021994UL

static void __attribute__((noreturn)) stop_guest(const char *fallback)
{
    if (kernel_fs_at("/sys", SYSFS_FS_MAGIC) &&
        kernel_fs_at("/dev", DEVTMPFS_FS_MAGIC)) {
        setup_redirects();
    }
    printf("%s\n", stop_reason[0] ? stop_reason : fallback);
    fflush(stdout);
    set_exit_code(STOP_EXIT_CODE);
    sync();
    reboot(LINUX_REBOOT_CMD_RESTART);
    _exit(STOP_EXIT_CODE);
}

#define STOP_GUEST(message, code) stop_guest(message)
#else
#define STOP_GUEST(message, code)                                              \
    do {                                                                       \
        printf("%s\n", message);                                               \
        exit(code);                                                            \
    } while (0)
#endif

#if __linux__
int try_mount(const char *source, const char *target, const char *fstype,
              unsigned long mountflags, const void *data)
{
    FILE *f;
    char line[129];
    int mount_status = -1;

    if (fstype) {
        return mount(source, target, fstype, mountflags, data);
    }

    f = fopen("/proc/filesystems", "r");
    if (f == NULL) {
        perror("fopen(/proc/filesystems)");
        return -1;
    }
    while (fgets(line, sizeof(line), f)) {
        char fstype[sizeof(line)];
        if (!strncmp(line, "nodev", 5)) {
            continue;
        }
        if (sscanf(line, "%128s\n", fstype) != 1) {
            continue;
        }

        mount_status = mount(source, target, fstype, mountflags, data);
        if (mount_status == 0) {
            break;
        }
    }
    fclose(f);

    return mount_status;
}
#endif

char *clone_str(const char *str)
{
    if (str == NULL) {
        return NULL;
    }
    return strdup(str);
}

#if __linux__
/*
 * Mount each virtio-fs device listed in KRUN_VIRTIOFS_MOUNTS, a
 * comma-separated list of "tag:/directory" pairs, creating each directory.
 * An entry that is malformed or does not mount stops the guest before the
 * workload runs: a workload must not start without a filesystem its
 * embedder attached for it. The variable is removed from the environment
 * the workload inherits.
 */
static int mount_virtiofs_list()
{
    char *list, *pair, *dir, *save = NULL;

    list = clone_str(getenv("KRUN_VIRTIOFS_MOUNTS"));
    if (list == NULL) {
        return 0;
    }
    for (pair = strtok_r(list, ",", &save); pair != NULL;
         pair = strtok_r(NULL, ",", &save)) {
        dir = strchr(pair, ':');
        if (dir == NULL || dir == pair || dir[1] != '/') {
            printf("KRUN_VIRTIOFS_MOUNTS: malformed entry '%s'\n", pair);
            free(list);
            return -1;
        }
        *dir++ = '\0';
        /*
         * Neither the mkdir nor the mount may go through a link: walk the
         * parent before creating the target, and the whole target after.
         */
        if (!real_directory_path(dir, false)) {
            record_stop_reason(
                "%s is not a directory, refusing to mount over it", dir);
            free(list);
            return -1;
        }
        if (mkdir(dir, 0755) < 0 && errno != EEXIST) {
            perror("mkdir(KRUN_VIRTIOFS_MOUNTS)");
            free(list);
            return -1;
        }
        if (refuse_unless_real_directory(dir) < 0) {
            free(list);
            return -1;
        }
        /* A share is the host's files: no device node or set-id bit on it
         * means anything in the guest. */
        if (mount(pair, dir, "virtiofs", MS_NOSUID | MS_NODEV, NULL) < 0) {
            perror("mount(KRUN_VIRTIOFS_MOUNTS)");
            free(list);
            return -1;
        }
    }
    free(list);
    unsetenv("KRUN_VIRTIOFS_MOUNTS");
    return 0;
}

/*
 * Set the guest's wall clock from KRUN_REALTIME_NS, the host's wall clock
 * when the VMM built the kernel command line, plus the guest's time since
 * boot. The kernel took its first time from the RTC, which reads whole
 * seconds, and set it to the middle of that second, so the guest started up
 * to half a second ahead of or behind the host. A guest clock ahead of the
 * host's breaks anything that compares a guest-local time with a file time
 * a host-side filesystem served: git's racy-clean check compares the index
 * file's mtime with each entry's, and two same-size edits within one second
 * of a host-timed share then look unchanged. The stamp was taken before the
 * guest booted, so the time set here is never later than the host's; it
 * trails it by the VMM's setup time. A missing or malformed value leaves
 * the RTC's time. The variable is removed from the workload's environment.
 */
static void set_realtime_from_host()
{
    char *value, *end;
    unsigned long long host_ns;
    struct timespec since_boot, now;

    value = getenv("KRUN_REALTIME_NS");
    if (value == NULL) {
        return;
    }
    errno = 0;
    host_ns = strtoull(value, &end, 10);
    if (errno != 0 || end == value || *end != '\0' ||
        clock_gettime(CLOCK_BOOTTIME, &since_boot) < 0) {
        printf("KRUN_REALTIME_NS: '%s' is not a time; keeping the RTC's\n",
               value);
        unsetenv("KRUN_REALTIME_NS");
        return;
    }
    host_ns += (unsigned long long)since_boot.tv_sec * 1000000000ULL +
               (unsigned long long)since_boot.tv_nsec;
    now.tv_sec = host_ns / 1000000000ULL;
    now.tv_nsec = host_ns % 1000000000ULL;
    if (clock_settime(CLOCK_REALTIME, &now) < 0) {
        perror("clock_settime(KRUN_REALTIME_NS)");
    }
    unsetenv("KRUN_REALTIME_NS");
}
#endif

#if __linux__
static bool tsi_enabled()
{
    const char *const option = "tsi_hijack";
    bool enabled = false;
    char *cmdline = NULL;
    size_t cmdline_length = 0;
    FILE *f;
    const char *const delimiters = " \n";
    char *token;

    f = fopen("/proc/cmdline", "r");
    if (f == NULL) {
        perror("fopen(/proc/cmdline)");
        return false;
    }

    if (getline(&cmdline, &cmdline_length, f) < 0) {
        perror("getline(/proc/cmdline)");
        fclose(f);
        goto cleanup;
    }
    fclose(f);

    token = strtok(cmdline, delimiters);
    while (token != NULL) {
        if (strcmp(token, "--") == 0) {
            break;
        }
        if (strcmp(token, option) == 0) {
            enabled = true;
            break;
        }
        token = strtok(NULL, delimiters);
    }

cleanup:
    free(cmdline);

    return enabled;
}

static int enable_dummy_interface()
{
    // See https://www.man7.org/linux/man-pages/man7/netdevice.7.html

    const char *const name = "dummy0";
    struct ifreq ifr;
    int sockfd;
    struct sockaddr_in *addr = (struct sockaddr_in *)&ifr.ifr_addr;
    struct sockaddr_in *netmask = (struct sockaddr_in *)&ifr.ifr_netmask;
    int result = -1;

    if (snprintf(ifr.ifr_name, IFNAMSIZ, "%s", name) >= IFNAMSIZ) {
        printf("dummy interface name too long\n");
        return -1;
    }

    sockfd = socket(PF_INET, SOCK_DGRAM, 0);
    if (sockfd < 0) {
        perror("dummy interface socket");
        return -1;
    }

    ifr.ifr_flags = IFF_UP;
    if (ioctl(sockfd, SIOCSIFFLAGS, &ifr) < 0) {
        if (errno == ENODEV) {
            // Most likely not enabled in the kernel, ignore quietly
            result = 0;
            goto close_socket;
        }
        perror("dummy interface up");
        goto close_socket;
    }

    addr->sin_family = AF_INET;
    if (inet_pton(AF_INET, "203.0.113.1", &addr->sin_addr) <= 0) {
        printf("inet_pton address conversion failed\n");
        goto close_socket;
    }
    if (ioctl(sockfd, SIOCSIFADDR, &ifr) < 0) {
        perror("dummy interface address");
        goto close_socket;
    }

    netmask->sin_family = AF_INET;
    if (inet_pton(AF_INET, "255.255.255.0", &netmask->sin_addr) <= 0) {
        printf("inet_pton netmask conversion failed\n");
        goto close_socket;
    }
    if (ioctl(sockfd, SIOCSIFNETMASK, &ifr) < 0) {
        perror("dummy interface mask");
        goto close_socket;
    }

    result = 0;

close_socket:
    close(sockfd);
    return result;
}

/*
 * Refuse every datagram, raw and packet socket the guest could open, so no
 * process in the guest sends or receives UDP. An embedder that declares
 * stream connections only has no use for them, and a socket that cannot be
 * created cannot be carried out by the VMM either. For AF_INET and
 * AF_INET6, socket(2) succeeds only for SOCK_STREAM with protocol 0 or
 * IPPROTO_TCP; AF_PACKET is refused outright; io_uring_setup(2) is refused
 * because io_uring creates sockets without calling socket(2); any other
 * architecture's system calls (the i386 ABI on x86_64) end the process,
 * and x32 calls are refused with EACCES. Every other socket family is
 * untouched: AF_UNIX
 * and AF_VSOCK stay as the VMM configured them.
 *
 * Installed in init before it starts anything else, so the filter is
 * inherited by every process the guest runs and cannot be removed. Returns
 * -1, and the guest must not start its workload, when the kernel refuses
 * the filter.
 */
#if defined(__aarch64__)
#define GUEST_AUDIT_ARCH AUDIT_ARCH_AARCH64
#elif defined(__x86_64__)
#define GUEST_AUDIT_ARCH AUDIT_ARCH_X86_64
#endif
#ifndef __NR_io_uring_setup
#define __NR_io_uring_setup 425
#endif
#ifndef SECCOMP_RET_KILL_PROCESS
#define SECCOMP_RET_KILL_PROCESS SECCOMP_RET_KILL
#endif

static int deny_datagram_sockets(void)
{
#ifdef GUEST_AUDIT_ARCH
    /* Jump offsets count from the next instruction: ALLOW is 17, DENY 18. */
    struct sock_filter filter[] = {
        /* 0 */ BPF_STMT(BPF_LD | BPF_W | BPF_ABS,
                         offsetof(struct seccomp_data, arch)),
        /* 1 */ BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, GUEST_AUDIT_ARCH, 1, 0),
        /* 2 */ BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
        /* 3 */ BPF_STMT(BPF_LD | BPF_W | BPF_ABS,
                         offsetof(struct seccomp_data, nr)),
        /* 4 */ BPF_JUMP(BPF_JMP | BPF_JGE | BPF_K, 0x40000000, 13, 0),
        /* 5 */ BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_io_uring_setup, 12, 0),
        /* 6 */ BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_socket, 0, 10),
        /* 7 */ BPF_STMT(BPF_LD | BPF_W | BPF_ABS,
                         offsetof(struct seccomp_data, args[0])),
        /* 8 */ BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AF_PACKET, 9, 0),
        /* 9 */ BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AF_INET, 1, 0),
        /* 10 */ BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AF_INET6, 0, 6),
        /* 11 */ BPF_STMT(BPF_LD | BPF_W | BPF_ABS,
                          offsetof(struct seccomp_data, args[1])),
        /* 12 */ BPF_STMT(BPF_ALU | BPF_AND | BPF_K, 0xf),
        /* 13 */ BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SOCK_STREAM, 0, 4),
        /* 14 */ BPF_STMT(BPF_LD | BPF_W | BPF_ABS,
                          offsetof(struct seccomp_data, args[2])),
        /* 15 */ BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, 0, 1, 0),
        /* 16 */ BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, IPPROTO_TCP, 0, 1),
        /* 17 */ BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        /* 18 */ BPF_STMT(BPF_RET | BPF_K,
                          SECCOMP_RET_ERRNO | (EACCES & SECCOMP_RET_DATA)),
    };
    struct sock_fprog program = {
        .len = sizeof(filter) / sizeof(filter[0]),
        .filter = filter,
    };

    if (prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &program) < 0) {
        perror("prctl(PR_SET_SECCOMP)");
        return -1;
    }
    return 0;
#else
    printf("no datagram socket filter for this architecture\n");
    return -1;
#endif
}

/*
 * The connections the VMM's embedder declared for this guest, presented to
 * an unmodified workload as TCP on the guest's loopback interface or as a
 * UNIX socket at a guest path. KRUN_LOOPBACK_CHANNELS lists them,
 * comma-separated, or names (when it starts with '/') a regular file of at
 * most LOOPBACK_CONFIG_MAX bytes holding that list, since a list of long
 * paths does not fit on the kernel command line:
 *
 *   dial:<tcp port>:<vsock port>   init listens on 127.0.0.1:<tcp port>;
 *                                  each connection the workload makes there
 *                                  is joined to a new connection to the
 *                                  host's <vsock port>.
 *   serve:<tcp port>:<vsock port>  init listens on <vsock port>; each
 *                                  connection the host makes there is joined
 *                                  to a new connection to 127.0.0.1:<tcp
 *                                  port>, where the workload listens; a
 *                                  connection that arrives before the
 *                                  workload listens is held until it does,
 *                                  within SERVE_HOLD_MS.
 *
 * In place of <tcp port>, an absolute path (it starts with '/', and holds no
 * ',' or ':') presents the channel as a UNIX stream socket there: a dial
 * channel's socket is bound by init, mode 0600, before the workload starts,
 * and its parent directories must be real directories; a serve channel
 * connects to the workload's socket at the path only when the path itself is
 * a socket under real directories, never through a symbolic link.
 *
 * The embedder computes the list; init derives nothing. Every listener is
 * bound before the workload starts, so the workload can neither take a dial
 * port first nor find one missing, and a vsock port is reachable only if
 * the VMM was given a mapping for it. A malformed list, or any listener
 * that cannot be set up, stops the guest before the workload runs: a
 * workload must not start with fewer connections than its embedder
 * declared. The relay copies bytes only. It reads with read(2), so no
 * ancillary data (no SCM_RIGHTS) crosses it, and it holds nothing the
 * declaration did not name. The variable is removed from the environment
 * the workload inherits.
 */
#define LOOPBACK_CHANNELS_MAX 64

struct loopback_channel {
    bool serve;
    unsigned int tcp_port;
    /* The guest path of a UNIX-socket channel, or "" for a TCP one. */
    char unix_path[sizeof(((struct sockaddr_un *)0)->sun_path)];
    unsigned int vsock_port;
    int listener;
};

static int parse_port(const char *text, unsigned long max, unsigned int *port)
{
    char *end;
    unsigned long value;

    if (*text < '0' || *text > '9') {
        return -1;
    }
    errno = 0;
    value = strtoul(text, &end, 10);
    if (errno != 0 || *end != '\0' || value == 0 || value > max) {
        return -1;
    }
    *port = (unsigned int)value;
    return 0;
}

static int parse_loopback_channels(char *list, struct loopback_channel *channels,
                                   int *count)
{
    char *entry, *save = NULL, *tcp, *vsock;
    int i;

    *count = 0;
    for (entry = strtok_r(list, ",", &save); entry != NULL;
         entry = strtok_r(NULL, ",", &save)) {
        if (*count == LOOPBACK_CHANNELS_MAX) {
            printf("KRUN_LOOPBACK_CHANNELS: more than %d channels\n",
                   LOOPBACK_CHANNELS_MAX);
            return -1;
        }
        tcp = strchr(entry, ':');
        vsock = tcp ? strchr(tcp + 1, ':') : NULL;
        if (tcp == NULL || vsock == NULL) {
            printf("KRUN_LOOPBACK_CHANNELS: malformed entry '%s'\n", entry);
            return -1;
        }
        *tcp++ = '\0';
        *vsock++ = '\0';
        if (strcmp(entry, "dial") == 0) {
            channels[*count].serve = false;
        } else if (strcmp(entry, "serve") == 0) {
            channels[*count].serve = true;
        } else {
            printf("KRUN_LOOPBACK_CHANNELS: unknown direction '%s'\n", entry);
            return -1;
        }
        channels[*count].tcp_port = 0;
        channels[*count].unix_path[0] = '\0';
        if (tcp[0] == '/') {
            if (strlen(tcp) >= sizeof(channels[*count].unix_path)) {
                printf("KRUN_LOOPBACK_CHANNELS: path too long in '%s'\n", entry);
                return -1;
            }
            strcpy(channels[*count].unix_path, tcp);
        } else if (parse_port(tcp, 65535, &channels[*count].tcp_port) < 0) {
            printf("KRUN_LOOPBACK_CHANNELS: malformed port in '%s'\n", entry);
            return -1;
        }
        if (parse_port(vsock, 0xffffffffUL, &channels[*count].vsock_port) < 0) {
            printf("KRUN_LOOPBACK_CHANNELS: malformed port in '%s'\n", entry);
            return -1;
        }
        for (i = 0; i < *count; i++) {
            if (channels[i].vsock_port == channels[*count].vsock_port ||
                (channels[i].tcp_port != 0 &&
                 channels[i].tcp_port == channels[*count].tcp_port) ||
                (channels[i].unix_path[0] != '\0' &&
                 strcmp(channels[i].unix_path, channels[*count].unix_path) == 0)) {
                printf("KRUN_LOOPBACK_CHANNELS: '%s' or vsock port %u listed twice\n",
                       tcp, channels[*count].vsock_port);
                return -1;
            }
        }
        channels[*count].listener = -1;
        (*count)++;
    }
    return 0;
}

static void loopback_address(struct sockaddr_in *address, unsigned int port)
{
    memset(address, 0, sizeof(*address));
    address->sin_family = AF_INET;
    address->sin_port = htons((uint16_t)port);
    address->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
}

static void unix_address(struct sockaddr_un *address, const char *path)
{
    memset(address, 0, sizeof(*address));
    address->sun_family = AF_UNIX;
    strcpy(address->sun_path, path);
}

/*
 * True when `path` is a socket itself (lstat, so a link is not one) whose
 * parent directories are real directories. A serve relay connects only to
 * such a path: nothing at the declared path redirects it elsewhere.
 */
static bool real_socket_path(const char *path)
{
    struct stat existing;

    return real_directory_path(path, false) && lstat(path, &existing) == 0 &&
           S_ISSOCK(existing.st_mode);
}

static void vsock_address(struct sockaddr_vm *address, unsigned int cid,
                          unsigned int port)
{
    memset(address, 0, sizeof(*address));
    address->svm_family = AF_VSOCK;
    address->svm_cid = cid;
    address->svm_port = port;
}

static int open_loopback_listener(struct loopback_channel *channel)
{
    struct sockaddr_in inet;
    struct sockaddr_un local;
    struct sockaddr_vm vm;
    mode_t mask;
    int fd, bound;

    if (channel->serve) {
        fd = socket(AF_VSOCK, SOCK_STREAM | SOCK_CLOEXEC, 0);
        vsock_address(&vm, VMADDR_CID_ANY, channel->vsock_port);
        if (fd < 0 || bind(fd, (struct sockaddr *)&vm, sizeof(vm)) < 0 ||
            listen(fd, 128) < 0) {
            perror("KRUN_LOOPBACK_CHANNELS: serve listener");
            return -1;
        }
    } else if (channel->unix_path[0] != '\0') {
        if (!real_directory_path(channel->unix_path, false)) {
            printf("KRUN_LOOPBACK_CHANNELS: %s is not under real directories\n",
                   channel->unix_path);
            return -1;
        }
        fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        unix_address(&local, channel->unix_path);
        /* Mode 0600: the socket is init's, offered to the workload alone. */
        mask = umask(0177);
        bound = fd >= 0 ? bind(fd, (struct sockaddr *)&local, sizeof(local)) : -1;
        umask(mask);
        if (bound < 0 || listen(fd, 128) < 0) {
            perror(channel->unix_path);
            return -1;
        }
    } else {
        fd = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
        loopback_address(&inet, channel->tcp_port);
        if (fd < 0 || bind(fd, (struct sockaddr *)&inet, sizeof(inet)) < 0 ||
            listen(fd, 128) < 0) {
            perror("KRUN_LOOPBACK_CHANNELS: dial listener");
            return -1;
        }
    }
    channel->listener = fd;
    return 0;
}

/*
 * A host peer can connect to a serve channel before the workload listens on
 * its port: the VMM accepts the host connection and the guest kernel
 * completes the vsock connection whatever the workload is doing, so the
 * connection is already established when the relay finds the workload's
 * port refusing. Closing it then would look to the peer like a server that
 * accepted and hung up. The relay instead holds the connection and retries
 * the workload, so a client's first connection works once the server is up.
 *
 * SERVE_HOLD_MS bounds the hold: 10 s, the default connect_timeout of the
 * MySQL client library, so a stock client that is still waiting sees the
 * outcome no later than its own timeout would end the wait. A workload that
 * has not listened within the bound, or that never will, gets the held
 * connection closed. The retries back off from SERVE_RETRY_FIRST_MS,
 * doubling, to SERVE_RETRY_MAX_MS, so the hold makes at most about 60
 * connect attempts, and each wait is a poll(2) on the host side that ends
 * early when the peer hangs up: nothing spins, and a peer that gave up is
 * not held. Only ECONNREFUSED (nothing listening yet) is retried, and the
 * bound covers only that: once something listens, a handshake its full
 * accept queue delays is waited for as a blocking connect(2) would wait.
 * Each connection is held in its own process, so a held connection never
 * delays another, on this channel or any other.
 *
 * What the peer sees when the hold ends without a workload: the host end of
 * a serve channel is a UNIX stream socket, and on macOS a UNIX stream peer
 * observes only end-of-file, never a reset, however the other end closes;
 * the vsock hop carries no reset either. So it is end-of-file, without a
 * byte. A refusal the peer can tell apart (ECONNREFUSED at connect) needs
 * the host socket not to listen while the workload does not, which is bead
 * ley-line-open-b00ae3.
 */
#define SERVE_HOLD_MS 10000
#define SERVE_RETRY_FIRST_MS 5
#define SERVE_RETRY_MAX_MS 200

/* glibc defines POLLRDHUP only under _GNU_SOURCE; the value is the ABI's. */
#ifndef POLLRDHUP
#define POLLRDHUP 0x2000
#endif

static long monotonic_ms(void)
{
    struct timespec now;

    clock_gettime(CLOCK_MONOTONIC, &now);
    return (long)now.tv_sec * 1000L + now.tv_nsec / 1000000L;
}

/*
 * poll(2) until an event or `deadline` (monotonic ms). Returns poll's count,
 * 0 at the deadline.
 */
static int poll_until(struct pollfd *fds, nfds_t count, long deadline)
{
    long left;
    int ready;

    for (;;) {
        left = deadline - monotonic_ms();
        if (left <= 0) {
            return 0;
        }
        ready = poll(fds, count, (int)left);
        if (ready >= 0 || errno != EINTR) {
            return ready;
        }
    }
}

/*
 * Connect to the workload's listener on 127.0.0.1:<tcp port>, holding the
 * host connection `host` while the workload is not listening yet, within
 * SERVE_HOLD_MS. Returns the connected socket, or -1 when the bound passes,
 * the host side hangs up, or the connect fails for another reason.
 */
static int connect_workload(const struct loopback_channel *channel, int host)
{
    struct sockaddr_in inet;
    struct sockaddr_un local;
    struct sockaddr *address = (struct sockaddr *)&inet;
    socklen_t address_length = sizeof(inet);
    struct pollfd fds[2];
    long deadline = monotonic_ms() + SERVE_HOLD_MS, wait;
    int delay = SERVE_RETRY_FIRST_MS, error, fd, flags, ready;
    int family = channel->unix_path[0] != '\0' ? AF_UNIX : AF_INET;
    bool last = false;
    socklen_t length;

    if (family == AF_UNIX) {
        unix_address(&local, channel->unix_path);
        address = (struct sockaddr *)&local;
        address_length = sizeof(local);
    } else {
        loopback_address(&inet, channel->tcp_port);
    }
    for (;;) {
        fd = socket(family, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
        if (fd < 0) {
            return -1;
        }
        error = 0;
        if (family == AF_UNIX && !real_socket_path(channel->unix_path)) {
            /* Nothing listens there yet, or what is there is not a socket. */
            error = errno == ENOENT ? ECONNREFUSED : ENOTSOCK;
        } else if (connect(fd, address, address_length) < 0) {
            error = errno;
        }
        /* A UNIX socket whose backlog is full refuses a non-blocking connect
         * with EAGAIN where TCP would leave it in progress: wait as for a
         * listener that is not up yet. */
        if (family == AF_UNIX && error == EAGAIN) {
            error = ECONNREFUSED;
        }
        if (error == EINPROGRESS) {
            /*
             * Something listens, and its handshake has not completed (a full
             * accept queue drops the SYN). The hold bounds only the time
             * nothing listens, so this waits as the blocking connect(2) it
             * replaces did: until the kernel completes or abandons the
             * handshake, or the host side hangs up.
             */
            fds[0].fd = fd;
            fds[0].events = POLLOUT;
            fds[0].revents = 0;
            fds[1].fd = host;
            fds[1].events = POLLRDHUP;
            fds[1].revents = 0;
            do {
                ready = poll(fds, 2, -1);
            } while (ready < 0 && errno == EINTR);
            if (ready <= 0 || fds[1].revents != 0) {
                close(fd);
                return -1;
            }
            length = sizeof(error);
            if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &length) < 0) {
                error = errno;
            }
        }
        if (error == 0) {
            flags = fcntl(fd, F_GETFL);
            if (flags < 0 || fcntl(fd, F_SETFL, flags & ~O_NONBLOCK) < 0) {
                close(fd);
                return -1;
            }
            return fd;
        }
        close(fd);
        if (error != ECONNREFUSED || last) {
            return -1;
        }
        /*
         * Not listening yet: wait, unless the host side hangs up first. A
         * wait the bound cuts short is followed by one last attempt, so a
         * workload that listens just before the bound is still reached.
         */
        wait = monotonic_ms() + delay;
        if (wait >= deadline) {
            wait = deadline;
            last = true;
        }
        fds[0].fd = host;
        fds[0].events = POLLRDHUP;
        fds[0].revents = 0;
        if (poll_until(fds, 1, wait) != 0) {
            return -1;
        }
        delay = delay * 2 > SERVE_RETRY_MAX_MS ? SERVE_RETRY_MAX_MS : delay * 2;
    }
}

/*
 * Open this channel's far side for the connection `near` accepted: the
 * host's vsock port, or the workload.
 */
static int dial_far_side(const struct loopback_channel *channel, int near)
{
    struct sockaddr_vm vm;
    int fd;

    if (channel->serve) {
        return connect_workload(channel, near);
    }
    fd = socket(AF_VSOCK, SOCK_STREAM | SOCK_CLOEXEC, 0);
    vsock_address(&vm, VMADDR_CID_HOST, channel->vsock_port);
    if (fd >= 0 && connect(fd, (struct sockaddr *)&vm, sizeof(vm)) == 0) {
        return fd;
    }
    if (fd >= 0) {
        close(fd);
    }
    return -1;
}

static int write_all(int fd, const char *buffer, ssize_t length)
{
    ssize_t written;

    while (length > 0) {
        written = write(fd, buffer, length);
        if (written < 0 && errno == EINTR) {
            continue;
        }
        if (written <= 0) {
            return -1;
        }
        buffer += written;
        length -= written;
    }
    return 0;
}

/*
 * Copy bytes from one connected stream socket to another until the source
 * ends, then pass the end on as a write shutdown.
 */
static void copy_stream(int from, int to)
{
    static char buffer[65536];
    ssize_t length;

    for (;;) {
        length = read(from, buffer, sizeof(buffer));
        if (length < 0 && errno == EINTR) {
            continue;
        }
        if (length <= 0 || write_all(to, buffer, length) < 0) {
            break;
        }
    }
    shutdown(to, SHUT_WR);
}

/*
 * Join two connected stream sockets in both directions, each in its own
 * process, so that a write blocked in one direction never stops the other
 * from being read: a full-duplex protocol that runs over one TCP stream
 * runs over the join too. Returns when both directions have ended.
 */
static void join_streams(int a, int b)
{
    pid_t other = fork();

    if (other < 0) {
        return;
    }
    if (other == 0) {
        copy_stream(a, b);
        _exit(0);
    }
    copy_stream(b, a);
    /* SIGCHLD is ignored here, so this returns once the copier is gone. */
    while (waitpid(other, NULL, 0) < 0 && errno == EINTR) {
    }
}

static void run_loopback_relay(struct loopback_channel *channels, int count)
{
    struct pollfd fds[LOOPBACK_CHANNELS_MAX];
    int i, accepted, far, j;

    /* Every connection is joined in its own process; none is waited for. */
    signal(SIGCHLD, SIG_IGN);
    for (;;) {
        for (i = 0; i < count; i++) {
            fds[i].fd = channels[i].listener;
            fds[i].events = POLLIN;
            fds[i].revents = 0;
        }
        if (poll(fds, count, -1) < 0) {
            if (errno == EINTR) {
                continue;
            }
            perror("KRUN_LOOPBACK_CHANNELS: poll");
            _exit(1);
        }
        for (i = 0; i < count; i++) {
            if (fds[i].revents == 0) {
                continue;
            }
            /* accept(2) plus FD_CLOEXEC: accept4 is a GNU extension that
             * glibc declares only under _GNU_SOURCE, which init.c does not
             * define. Single-threaded, so nothing can exec in between. */
            accepted = accept(channels[i].listener, NULL, NULL);
            if (accepted < 0) {
                continue;
            }
            fcntl(accepted, F_SETFD, FD_CLOEXEC);
            if (fork() == 0) {
                for (j = 0; j < count; j++) {
                    close(channels[j].listener);
                }
                far = dial_far_side(&channels[i], accepted);
                if (far >= 0) {
                    join_streams(accepted, far);
                }
                _exit(0);
            }
            close(accepted);
        }
    }
}

/*
 * The channel list from the file KRUN_LOOPBACK_CHANNELS names: a regular
 * file, not a link, of 1 to LOOPBACK_CONFIG_MAX bytes with no NUL, read
 * until all of it is in. 16 KiB holds LOOPBACK_CHANNELS_MAX entries at the
 * longest path. Returns the list, or NULL.
 */
#define LOOPBACK_CONFIG_MAX (16 * 1024)
static char *read_loopback_config(const char *path)
{
    struct stat st;
    char *list = NULL;
    ssize_t n;
    off_t got = 0;
    int fd;

    fd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    if (fd < 0 || fstat(fd, &st) < 0 || !S_ISREG(st.st_mode) ||
        st.st_size <= 0 || st.st_size > LOOPBACK_CONFIG_MAX ||
        (list = malloc(st.st_size + 1)) == NULL) {
        goto fail;
    }
    while (got < st.st_size) {
        n = read(fd, list + got, st.st_size - got);
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n <= 0) {
            goto fail;
        }
        got += n;
    }
    close(fd);
    list[got] = '\0';
    if (strlen(list) != (size_t)got) {
        free(list);
        return NULL;
    }
    return list;
fail:
    if (fd >= 0) {
        close(fd);
    }
    free(list);
    return NULL;
}

/*
 * Bind every channel KRUN_LOOPBACK_CHANNELS lists and start the relay that
 * serves them. Returns 0 with nothing to do, 0 once the relay runs, and -1
 * when the guest must not start its workload.
 */
static int start_loopback_channels(void)
{
    struct loopback_channel channels[LOOPBACK_CHANNELS_MAX];
    char *list;
    int count, i;
    pid_t relay;

    list = clone_str(getenv("KRUN_LOOPBACK_CHANNELS"));
    unsetenv("KRUN_LOOPBACK_CHANNELS");
    if (list == NULL) {
        return 0;
    }
    if (list[0] == '/') {
        char *contents = read_loopback_config(list);

        if (contents == NULL) {
            printf("KRUN_LOOPBACK_CHANNELS: cannot read the list at %s\n", list);
            free(list);
            return -1;
        }
        /* Read once, as the exec config is: the workload does not see it. */
        unlink(list);
        free(list);
        list = contents;
    }
    if (parse_loopback_channels(list, channels, &count) < 0) {
        free(list);
        return -1;
    }
    free(list);
    for (i = 0; i < count; i++) {
        if (open_loopback_listener(&channels[i]) < 0) {
            return -1;
        }
    }
    if (count == 0) {
        return 0;
    }
    relay = fork();
    if (relay < 0) {
        perror("KRUN_LOOPBACK_CHANNELS: fork");
        return -1;
    }
    if (relay == 0) {
        run_loopback_relay(channels, count);
        _exit(1);
    }
    for (i = 0; i < count; i++) {
        close(channels[i].listener);
    }
    return 0;
}
#endif

int main(int argc, char **argv)
{
    struct ifreq ifr;
    int sockfd;
    int status;
    int saved_errno;
    bool init_pid1 = false;
    char localhost[] = "localhost\0";
    char *hostname;
    char *krun_home;
    char *krun_term;
    char *krun_init;
#if __linux__
    char *krun_dhcp;
    int fd;
    char *krun_root;
    char *krun_root_fstype;
    char *krun_root_options;
#endif
    char *env_init_pid1;
    char *config_workdir, *env_workdir;
    char *rlimits;
    char *config_uid, *config_gid;
    char **config_argv, **exec_argv;
    const char *config_file;
    char *env_config_argv;
    bool exec_from_config;
#if __FreeBSD__
    bool config_file_mounted = false;

    open_console();
#endif

#ifdef TDX
    if (mkdir("/tmp", 0755) < 0 && errno != EEXIST) {
        perror("mkdir(/tmp)");
        exit(-1);
    }
    if (mkdir("/tmp/vda", 0755) < 0 && errno != EEXIST) {
        perror("mkdir(/tmp/vda)");
        exit(-1);
    }
    if (mount("/dev/vda", "/tmp/vda", "ext4", MS_RELATIME, NULL) < 0) {
        perror("mount(/dev/vda)");
        exit(-1);
    }
    chdir("/tmp/vda");
    if (mount(".", "/", NULL, MS_MOVE, NULL) < 0) {
        perror("remount root");
        exit(-1);
    }
    chroot(".");

#endif

#ifdef SEV
    if (chroot_luks() < 0) {
        printf("Couldn't switch to LUKS volume, bailing out\n");
        exit(-1);
    }
#endif
    if (mount_filesystems() < 0) {
        STOP_GUEST("Couldn't mount filesystems, bailing out", -2);
    }

#if __linux__
    set_realtime_from_host();

    krun_root = clone_str(getenv("KRUN_BLOCK_ROOT_DEVICE"));
    if (krun_root) {
        if (mkdir("/newroot", 0755) < 0 && errno != EEXIST) {
            record_stop_reason("mkdir(/newroot): %s", strerror(errno));
            stop_guest("Couldn't create /newroot");
        }

        krun_root_fstype = clone_str(getenv("KRUN_BLOCK_ROOT_FSTYPE"));
        krun_root_options = clone_str(getenv("KRUN_BLOCK_ROOT_OPTIONS"));

        if (try_mount(krun_root, "/newroot", krun_root_fstype, 0,
                      krun_root_options) < 0) {
            record_stop_reason("mount KRUN_BLOCK_ROOT_DEVICE: %s",
                               strerror(errno));
            stop_guest("Couldn't mount KRUN_BLOCK_ROOT_DEVICE");
        }
        free(krun_root);
        free(krun_root_fstype);
        free(krun_root_options);

        chdir("/newroot");

        if (mount(".", "/", NULL, MS_MOVE, NULL) < 0) {
            record_stop_reason("remount root: %s", strerror(errno));
            stop_guest("Couldn't remount root");
        }
        chroot(".");

        // we must mount filesystems again after chrooting
        if (mount_filesystems() < 0) {
            stop_guest("Couldn't mount filesystems, bailing out");
        }
    }

    if (mount(NULL, "/", NULL, MS_REC | MS_SHARED, NULL) < 0) {
        record_stop_reason(
            "Couldn't set shared propagation on the root mount: %s",
            strerror(errno));
        stop_guest("Couldn't set shared propagation on the root mount");
    }

    if (mount_virtiofs_list() < 0) {
        stop_guest("Couldn't mount KRUN_VIRTIOFS_MOUNTS, bailing out");
    }
#endif

    setsid();
    ioctl(0, TIOCSCTTY, 1);

#if __FreeBSD__
    setlogin("root");
#endif

    sockfd = socket(AF_INET, SOCK_DGRAM, 0);
    if (sockfd >= 0) {
        memset(&ifr, 0, sizeof ifr);
        strncpy(ifr.ifr_name, "lo", IFNAMSIZ);
        ifr.ifr_flags |= IFF_UP;
        ioctl(sockfd, SIOCSIFFLAGS, &ifr);

#if __linux__
        krun_dhcp = getenv("KRUN_DHCP");
        if (krun_dhcp && strcmp(krun_dhcp, "1") == 0) {
            memset(&ifr, 0, sizeof ifr);
            strncpy(ifr.ifr_name, "eth0", IFNAMSIZ);
            if (ioctl(sockfd, SIOCGIFFLAGS, &ifr) == 0) {
                /* eth0 exists, bring it up first */
                ifr.ifr_flags |= IFF_UP;
                ioctl(sockfd, SIOCSIFFLAGS, &ifr);

                /* Configure eth0 with DHCP */
                if (do_dhcp("eth0") != 0) {
                    printf("Warning: DHCP configuration for eth0 failed\n");
                }
            }
        }
#endif

        close(sockfd);
    }

#if __linux__
    if (tsi_enabled()) {
        if (enable_dummy_interface() < 0) {
            printf("Warning: Couldn't enable dummy interface\n");
        }
    }

    /*
     * After the interfaces are configured, which needs a datagram socket,
     * and before anything else runs: every process from here on inherits
     * the filter.
     */
    if (deny_datagram_sockets() < 0) {
        stop_guest("Couldn't deny datagram sockets, bailing out");
    }

    if (start_loopback_channels() < 0) {
        stop_guest("Couldn't set up KRUN_LOOPBACK_CHANNELS, bailing out");
    }
#endif

    config_argv = NULL;
    config_workdir = NULL;
    config_uid = NULL;
    config_gid = NULL;

    config_file = getenv("KRUN_CONFIG");

#if __FreeBSD__
    if (!config_file) {
        config_file_mounted = config_file_from_iso(&config_file);
    }
#endif

    if (!config_file) {
        config_file = CONFIG_FILE_PATH;
    }

    /*
     * KRUN_CONFIG_ARGV=1: the workload's argv and environment come from the
     * exec config alone (config_parse_exec), never from the kernel command
     * line, which is parsed (quotes are consumed, the first "--" ends the
     * parameters, whitespace splits), so an argument or value carried there
     * does not reach the workload byte for byte. The general config parser
     * is not used: it matches its keys against every token, so an argument
     * such as "uid" or "entrypoint" would configure init. Without a valid
     * exec config the guest stops rather than run something else. The file
     * is removed once read, so the workload's root holds only its image.
     */
    env_config_argv = getenv("KRUN_CONFIG_ARGV");
    exec_from_config = env_config_argv && strcmp(env_config_argv, "1") == 0;
    if (exec_from_config) {
        if (config_parse_exec(&config_argv, config_file) < 0) {
            record_stop_reason(
                "KRUN_CONFIG_ARGV is set and %s is not a valid exec config",
                config_file);
            STOP_GUEST(stop_reason, -1);
        }
        unlink(config_file);
        unsetenv("KRUN_CONFIG");
        unsetenv("KRUN_CONFIG_ARGV");
    } else {
        config_parse_file(&config_argv, &config_workdir, &config_uid,
                          &config_gid, config_file);
    }

#if __FreeBSD__
    if (config_file_mounted) {
        unmount_config_iso();
    }
#endif

    krun_home = getenv("KRUN_HOME");
    if (krun_home) {
        setenv("HOME", krun_home, 1);
    }

    krun_term = getenv("KRUN_TERM");
    if (krun_term) {
        setenv("TERM", krun_term, 1);
    }

    hostname = getenv("HOSTNAME");
    if (hostname) {
        sethostname(hostname, strlen(hostname));
    } else {
        sethostname(&localhost[0], strlen(localhost));
    }

    rlimits = getenv("KRUN_RLIMITS");
    if (rlimits) {
        set_rlimits(rlimits);
    }

    env_workdir = getenv("KRUN_WORKDIR");
    if (env_workdir) {
        chdir(env_workdir);
    } else if (config_workdir) {
        chdir(config_workdir);
    }

    exec_argv = argv;
    krun_init = getenv("KRUN_INIT");
    if (exec_from_config) {
        exec_argv = config_argv;
    } else if (krun_init) {
        exec_argv[0] = clone_str(krun_init);
    } else if (config_argv) {
        exec_argv = config_argv;
    } else {
        exec_argv[0] = &DEFAULT_KRUN_INIT[0];
    }

    env_init_pid1 = getenv("KRUN_INIT_PID1");
    if (env_init_pid1 && *env_init_pid1 == '1') {
        init_pid1 = true;
    }

#ifdef __TIMESYNC__
    if (fork() == 0) {
        clock_worker();
        _exit(1);
    }
#endif

    if (init_pid1) {
        goto exec_init;
    }

    // We need to fork ourselves, because pid 1 cannot doesn't receive SIGINT
    // signal
    int child = fork();
    if (child < 0) {
        perror("fork");
        set_exit_code(125);
        exit(125);
    }
    if (child == 0) { // child
    exec_init:
#if __FreeBSD__
        open_console();
#else
        if (setup_redirects() < 0) {
            exit(125);
        }
#endif
        // Set group first as otherwise we don't have permission to set user
        if (config_gid) {
            setgid_wrapper(config_gid);
        }
        if (config_uid) {
            setuid_wrapper(config_uid);
        }

        if (execvp(exec_argv[0], exec_argv) < 0) {
            saved_errno = errno;
            printf("Couldn't execute '%s' inside the vm: %s\n", exec_argv[0],
                   strerror(errno));
            // Use the same exit code as chroot and podman do.
            if (saved_errno == ENOENT) {
                exit(127);
            } else {
                exit(126);
            }
        }
    } else { // parent
        // Wait until the workload's entrypoint has exited, ignoring any other
        // children.
        while (waitpid(-1, &status, 0) != child) {
            // Not the first child, ignore it.
        };

        // The workload's entrypoint has exited, record its exit code and exit
        // ourselves.
        if (WIFEXITED(status)) {
            set_exit_code(WEXITSTATUS(status));
        } else if (WIFSIGNALED(status)) {
            set_exit_code(WTERMSIG(status) + 128);
        }

        sync();
#if __linux__
        reboot(LINUX_REBOOT_CMD_RESTART);
#endif
    }

    return 0;
}
