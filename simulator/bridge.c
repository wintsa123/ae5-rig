#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/fb.h>
#define BINDER_IPC_32BIT
#include <linux/android/binder.h>
#include <pthread.h>
#include <stdint.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <sys/sendfile.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/un.h>

enum { width = 1024, height = 600, property_value_size = 92 };

#ifdef AE5_TEST_STARTUP
static void mark_startup(const char *path);
#endif
static atomic_int nwserver_started = ATOMIC_VAR_INIT(0);

// shortcut: volatile properties are process-local, use a property service for cross-process volatile tests.
static struct {
    char key[96];
    char value[property_value_size];
} properties[128];
static unsigned property_count;
static pthread_mutex_t property_lock = PTHREAD_MUTEX_INITIALIZER;

static int persistent_path(const char *key, char *path, size_t size)
{
    if (strlen(key) >= sizeof(properties[0].key) ||
        strspn(key, "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-") != strlen(key))
        return -1;
    snprintf(path, size, "/media/flash/nvm/%s", key);
    return 0;
}

int property_get(const char *key, char *value, const char *fallback)
{
    if (!strncmp(key, "persist.", 8)) {
        char path[128];
        if (persistent_path(key, path, sizeof(path)) < 0) return -1;
        int fd = open(path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
        if (fd >= 0) {
            ssize_t count;
            do { count = read(fd, value, property_value_size - 1); } while (count < 0 && errno == EINTR);
            close(fd);
            if (count >= 0) {
                value[count] = '\0';
                if (!strcmp(key, "persist.sys.wallpapername"))
                    fprintf(stderr, "[rig-property] get %s=%s (nvm)\n", key, value);
                return count;
            }
        }
    }
    if (!strcmp(key, "ro.sdkstep0.start") || !strcmp(key, "ro.sdkstep1.start")) fallback = "1";
    if (!strcmp(key, "init.svc.pfc_server")) fallback = "running";
#ifdef AE5_TEST_STARTUP
    if (!strncmp(key, "init.svc.", 9)) fallback = "running";
    if (!strcmp(key, "init.svc.nwserver")) {
        fallback = atomic_load(&nwserver_started) ? "running" : "stopped";
        mark_startup("/sim/link/nwserver-state-checked");
    }
#endif
    pthread_mutex_lock(&property_lock);
    for (unsigned i = 0; i < property_count; ++i) {
        if (!strcmp(key, properties[i].key)) {
            fallback = properties[i].value;
            break;
        }
    }
    snprintf(value, property_value_size, "%s", fallback ? fallback : "");
    if (!strcmp(key, "persist.sys.wallpapername"))
        fprintf(stderr, "[rig-property] get %s=%s (fallback)\n", key, value);
    pthread_mutex_unlock(&property_lock);
    return strlen(value);
}

int property_set(const char *key, const char *value)
{
    if (!strncmp(key, "persist.", 8)) {
        char path[128], temporary[] = "/media/flash/nvm/.rig-property-XXXXXX";
        if (persistent_path(key, path, sizeof(path)) < 0 || !value || strlen(value) >= property_value_size)
            return -1;
        int fd = mkstemp(temporary);
        if (fd < 0) return -1;
        size_t length = strlen(value), offset = 0;
        while (offset < length) {
            ssize_t count = write(fd, value + offset, length - offset);
            if (count < 0 && errno == EINTR) continue;
            if (count <= 0) break;
            offset += count;
        }
        int result = offset == length ? fsync(fd) : -1;
        if (close(fd) < 0) result = -1;
        if (result == 0) result = rename(temporary, path);
        if (result < 0) unlink(temporary);
        if (!strcmp(key, "persist.sys.wallpapername"))
            fprintf(stderr, "[rig-property] set %s=%s result=%d\n", key, value, result);
        return result;
    }
    if (!strncmp(key, "ctl.", 4)) {
        const char *marker = NULL;
        if (!strcmp(key, "ctl.start") && value && !strcmp(value, "p2ptoolserver"))
            marker = "/sim/link/p2ptoolserver-requested";
        if (!strcmp(key, "ctl.start") && value && !strcmp(value, "nwserver")) {
            atomic_store(&nwserver_started, 1);
#ifdef AE5_TEST_STARTUP
            mark_startup("/sim/link/nwserver-started");
#endif
        }
        if (marker) {
            int fd = open(marker, O_WRONLY | O_CREAT | O_CLOEXEC, 0600);
            if (fd >= 0) close(fd);
        }
        return 0;
    }
    if (!strcmp(key, "ro.systemstartup.done") && value && !strcmp(value, "1")) {
        if (!atomic_exchange(&nwserver_started, 1)) {
#ifdef AE5_TEST_STARTUP
            mark_startup("/sim/link/nwserver-started");
#endif
        }
        int fd = open("/sim/link/ap-ready", O_WRONLY | O_CREAT | O_CLOEXEC, 0600);
        if (fd >= 0) close(fd);
    }
    if (strlen(key) >= sizeof(properties[0].key)) return -1;
    pthread_mutex_lock(&property_lock);
    unsigned i = 0;
    while (i < property_count && strcmp(key, properties[i].key)) ++i;
    if (i == sizeof(properties) / sizeof(properties[0])) {
        pthread_mutex_unlock(&property_lock);
        return -1;
    }
    if (i == property_count) {
        strcpy(properties[i].key, key);
        ++property_count;
    }
    snprintf(properties[i].value, property_value_size, "%s", value ? value : "");
    pthread_mutex_unlock(&property_lock);
    return 0;
}

#ifdef AE5_TEST_STARTUP
// LinuxFB omits the DirectFB FLIP notification that starts the vendor's background stages.
void _ZN13QBackingStore5flushERK7QRegionP7QWindowRK6QPoint(
    void *store, const void *region, void *window, const void *offset)
{
    void (*flush)(void *, const void *, void *, const void *) =
        dlsym(RTLD_NEXT, "_ZN13QBackingStore5flushERK7QRegionP7QWindowRK6QPoint");
    flush(store, region, window, offset);
    void **monitor = dlsym(RTLD_DEFAULT, "_ZN17FirstFrameMonitor8instanceE");
    void (*notify)(void *) = dlsym(RTLD_DEFAULT, "_ZN17FirstFrameMonitor19sendFlushDoneSignalEv");
    if (monitor && *monitor && notify) notify(*monitor);
}

static void mark_startup(const char *path)
{
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) return;
    int marker = open(path, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
    if (marker >= 0) {
        uint64_t nanos = (uint64_t)now.tv_sec * 1000000000 + now.tv_nsec;
        write(marker, &nanos, sizeof(nanos));
        close(marker);
    }
}

void _ZN13ExeSvcControl14directStageRunEv(void *control)
{
    void (*run)(void *) = dlsym(RTLD_NEXT, "_ZN13ExeSvcControl14directStageRunEv");
    mark_startup("/sim/link/startup-enter");
    run(control);
}

int _ZN13ExeSvcControl18_checkServiceStateER11QStringList(void *control, void *services)
{
    int (*check)(void *, void *) = dlsym(RTLD_NEXT, "_ZN13ExeSvcControl18_checkServiceStateER11QStringList");
    if (access("/sim/link/startup-enter", F_OK) == 0) mark_startup("/sim/link/startup-dependencies");
    return check(control, services);
}
#endif

int __system_properties_init(void) { return 0; }
int __system_property_get(const char *key, char *value) { return property_get(key, value, ""); }

// Launcher 界面线程出现首帧后标记 ui-heartbeat，并同步标记 ap-ready：
// OtaServer 只有在热点阶段就绪后才会启动仪表的 10086 服务。
_Bool _ZN12QApplication6notifyEP7QObjectP6QEvent(void *app, void *receiver, const void *event)
{
    _Bool (*notify)(void *, void *, const void *) =
        dlsym(RTLD_NEXT, "_ZN12QApplication6notifyEP7QObjectP6QEvent");
    if (getpid() != syscall(SYS_gettid)) return notify(app, receiver, event);
    _Bool result = notify(app, receiver, event);

    static time_t last_beat;
    static int network_started;
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) == 0 && now.tv_sec != last_beat) {
        int fd = open("/sim/link/ui-heartbeat", O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
        if (fd >= 0) {
            close(fd);
            last_beat = now.tv_sec;
            if (!network_started) {
                fd = open("/sim/link/ap-ready", O_WRONLY | O_CREAT | O_CLOEXEC, 0600);
                if (fd >= 0) {
                    close(fd);
                    network_started = 1;
                }
            }
        }
    }
    return result;
}

// The stock CFCP receiver reads protocol 22 directly, without a Netlink message header.
int socket(int domain, int type, int protocol)
{
    int (*next)(int, int, int) = dlsym(RTLD_NEXT, "socket");
    if (domain == AF_NETLINK && protocol == 22)
        return next(AF_UNIX, SOCK_DGRAM | (type & (SOCK_NONBLOCK | SOCK_CLOEXEC)), 0);
    return next(domain, type, protocol);
}

int bind(int fd, const struct sockaddr *address, socklen_t length)
{
    int (*next)(int, const struct sockaddr *, socklen_t) = dlsym(RTLD_NEXT, "bind");
    if (address && address->sa_family == AF_NETLINK) {
        struct sockaddr_storage actual;
        socklen_t size = sizeof(actual);
        if (getsockname(fd, (struct sockaddr *)&actual, &size) == 0 && actual.ss_family == AF_UNIX) {
            struct sockaddr_un bus = {.sun_family = AF_UNIX, .sun_path = "/sim/link/cfcp"};
            unlink(bus.sun_path);
            return next(fd, (const struct sockaddr *)&bus, sizeof(bus));
        }
    }
    return next(fd, address, length);
}

// QEMU user-mode needs an explicit interpreter when a guest forks and executes another ARM ELF.
int execl(const char *path, const char *first, ...)
{
    char *args[48] = {
        "/host/lib/ld-linux-x86-64.so.2", "--library-path", "/host/lib:/deps/lib/x86_64-linux-gnu",
        "/deps/bin/qemu-arm", "-cpu", "cortex-a9", "-0", (char *)first, (char *)path,
    };
    unsigned count = 9;
    va_list ap;
    va_start(ap, first);
    while (count < sizeof(args) / sizeof(args[0])) {
        args[count] = va_arg(ap, char *);
        if (!args[count++]) break;
    }
    va_end(ap);
    char *env[] = {"PATH=/bin:/usr/bin:/usr/local/bin", NULL};
    if (args[count - 1]) { errno = E2BIG; return -1; }
    return execve(args[0], args, env);
}

static int write_update_partition(void)
{
    int source = open("/media/flash/userdata/GEMINI_PACK.BIN", O_RDONLY | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC);
    if (source < 0) return -1;
    int output = -1, result = -1;
    off_t size = lseek(source, 0, SEEK_END);
    if (size <= 0 || size > 160 * 1024 * 1024) goto done;
    output = open("/dev/mtd-update", O_WRONLY | O_TRUNC | O_NOFOLLOW | O_CLOEXEC);
    if (output < 0) goto done;
    off_t offset = 0;
    while (offset < size) {
        ssize_t written = sendfile(output, source, &offset, size - offset);
        if (written < 0 && errno == EINTR) continue;
        if (written <= 0) goto done;
    }
    if (fsync(output) < 0) goto done;
    int event = open("/sim/link/flash-request", O_WRONLY | O_CREAT | O_NOFOLLOW | O_CLOEXEC, 0600);
    if (event < 0) goto done;
    result = close(event);
done:
    if (output >= 0) close(output);
    close(source);
    return result;
}

int ioctl(int fd, unsigned long request, void *argument)
{
    switch (request) {
    case 0x4544: { // Messages addressed to the board's virtual MCU.
        static const unsigned char flash[] = {
            0xfe, 0x5a, 0xaa, 0xa5, 0x10, 0x02, 0x72, 0x02, 0x01, 0x01, 0x04, 0x00, 0x01,
        };
        if (argument && !memcmp(argument, flash, sizeof(flash))) return write_update_partition();
        return 0;
    }
    case 0x4545: // CFCP report subscription
        return 0;
    case 0x4512: {
        const unsigned char *message = argument;
        static const unsigned char key_tone[] = {9, 0x7e, 7, 0xa1, '0', '0', '1', '8', 0x71, 0xef};
        if (message && !memcmp(message + 16, "\x01\x98\x70\x21", 4)
                && !memcmp(message + 48, "\x0a\0\0\0", 4)
                && !memcmp(message + 68, key_tone, sizeof(key_tone))) {
            int output = open("/sim/link/key-tones", O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0600);
            if (output < 0) return -1;
            ssize_t written = write(output, key_tone, sizeof(key_tone));
            close(output);
            return written == (ssize_t)sizeof(key_tone) ? 0 : -1;
        }
        const unsigned char battery[] = {0x03, 0x97, 0x70, 0x21};
        if (!message || memcmp(message + 16, battery, sizeof(battery))) break;
        const unsigned char size[] = {6, 0, 0, 0};
        if (memcmp(message + 48, size, sizeof(size))) { errno = EINVAL; return -1; }
        int output = open("/sim/link/battery-config", O_WRONLY | O_CREAT | O_CLOEXEC, 0600);
        if (output < 0) return -1;
        ssize_t written = pwrite(output, message + 68, 6, 0);
        close(output);
        return written == 6 ? 0 : -1;
    }
    case BINDER_VERSION:
        ((struct binder_version *)argument)->protocol_version = BINDER_CURRENT_PROTOCOL_VERSION;
        return 0;
    case BINDER_SET_MAX_THREADS:
        return 0;
    case BINDER_WRITE_READ:
        errno = ECONNREFUSED;
        return -1;
    case FBIOGET_FSCREENINFO: {
        struct fb_fix_screeninfo *fix = argument;
        *fix = (struct fb_fix_screeninfo){
            .id = "AE5i Sim", .smem_len = width * height * 4,
            .visual = FB_VISUAL_TRUECOLOR, .line_length = width * 4,
        };
        return 0;
    }
    case FBIOGET_VSCREENINFO: {
        struct fb_var_screeninfo *var = argument;
        *var = (struct fb_var_screeninfo){
            .xres = width, .yres = height, .xres_virtual = width, .yres_virtual = height,
            .bits_per_pixel = 32, .red = {16, 8, 0}, .green = {8, 8, 0},
            .blue = {0, 8, 0}, .transp = {24, 8, 0},
        };
        return 0;
    }
    case FBIOPUT_VSCREENINFO:
    case FBIOPAN_DISPLAY:
    case FBIOBLANK:
        return 0;
    default:
        break;
    }
    int (*next)(int, unsigned long, void *) = dlsym(RTLD_NEXT, "ioctl");
    return next(fd, request, argument);
}

// shortcut: WS.2.02 display/platform services return failure, implement their ABI for peripheral tests.
static int hardware_unavailable(void *self)
{
    (void)self;
    return -1;
}
typedef int (*hardware_call)();

static int nvm_read(void *self, unsigned id, unsigned length, void *value)
{
    (void)self;
    if (id != 0x129 || length != 20) return -1;
    int fd = open("/sim/config-nvm", O_RDONLY | O_CLOEXEC);
    if (fd < 0) return -1;
    ssize_t count = read(fd, value, length);
    close(fd);
    return count == (ssize_t)length ? 0 : -1;
}

static int flash_check(void *self, unsigned length, const char *path)
{
    (void)self;
    (void)length;
    if (strcmp(path, "/media/flash/userdata/GEMINI_PACK.BIN")) return -1;
    struct sockaddr_un verifier = {.sun_family = AF_UNIX, .sun_path = "/sim/link/checksum"};
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return -1;
    char ok = 0;
    if (connect(fd, (const struct sockaddr *)&verifier, sizeof(verifier)) == 0) {
        struct timeval timeout = {.tv_sec = 12};
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout));
        if (read(fd, &ok, 1) != 1) ok = 0;
    }
    close(fd);
    return ok == 1 ? 0 : -1;
}

static int platform_sdk_version(void *self)
{
    (void)self;
    const char *value = getenv("SP_CONFIG_MODEL_SDK_PUBLISH_VERSION");
    return (int)(intptr_t)(value ? value : "");
}
static int platform_customer_version(void *self)
{
    (void)self;
    const char *value = getenv("SP_CONFIG_MODEL_CUSTOMER_VERSION");
    return (int)(intptr_t)(value ? value : "");
}
static hardware_call const platform_vtable[55] = {
    [0 ... 11] = hardware_unavailable,
    [12] = platform_sdk_version, [13] = platform_customer_version,
    [14 ... 16] = hardware_unavailable, [17] = flash_check, [18 ... 29] = hardware_unavailable,
    [30] = nvm_read, [31 ... 54] = hardware_unavailable,
};
// Provide the board Wi-Fi event that lets the stock TCP server start on the isolated link.
struct wifi_string {
    const char *data;
    unsigned size;
    char buffer[16];
};
struct wifi_event {
    struct wifi_string interface, peer;
    int state;
    const struct wifi_string *info;
};
static void *wifi_observer;
static int hardware_ok(void *self) { (void)self; return 0; }

// shortcut: the stock module requires an SPBlueTooth object, implement its Binder service to test pairing.
static hardware_call const bluetooth_api[193] = {[0 ... 192] = hardware_unavailable};
static const void *bluetooth = bluetooth_api;
void *_ZN4spbt11SPBlueTooth11GetInstanceEv(void) { return &bluetooth; }

// shortcut: the bench supplies resource handles only, emulate arbitration when testing phone media.
struct resource_ref { const void *object; void *owner; };
static hardware_call const resource_holder_api[10] = {[0 ... 9] = hardware_ok};
static const void *resource_holder = resource_holder_api;
static void resource_create(struct resource_ref *out, void *self, const void *name, const void *program)
{
    (void)self;
    (void)name;
    (void)program;
    *out = (struct resource_ref){&resource_holder, NULL};
}
static void (*const resource_manager_api[])(struct resource_ref *, void *, const void *, const void *) = {
    NULL, resource_create,
};
static const void *resource_manager = resource_manager_api;
void _ZN15resourcemanager15ResourceManager4selfEv(struct resource_ref *out)
{
    *out = (struct resource_ref){&resource_manager, NULL};
}
static int wifi_subscribe(void *self, void *observer)
{
    (void)self;
    wifi_observer = observer;
    return 0;
}
static int wifi_listen(void *self, const struct wifi_string *interface, int ignored)
{
    (void)self;
    (void)interface;
    (void)ignored;
    if (!wifi_observer) return -1;
#ifdef AE5_TEST_STARTUP
    mark_startup("/sim/link/wifi-no-associated-peer");
#endif
    return 0;
}
static hardware_call const wifi_control[18] = {
    [0 ... 12] = hardware_ok, [13] = wifi_subscribe, [14 ... 17] = hardware_ok,
};
static hardware_call const wifi_p2p[20] = {
    [0 ... 12] = hardware_ok, [13] = wifi_listen, [14 ... 19] = hardware_ok,
};
static const void *wifi[] = {wifi_control, wifi_control, wifi_p2p};
static hardware_call const network_control[32] = {[0 ... 31] = hardware_ok};
static const void *network = network_control;
void *_ZN9spnetwork13SPWifiManager6createERKNSt7__cxx1112basic_stringIcSt11char_traitsIcESaIcEEE(const void *name)
{
    (void)name;
#ifdef AE5_TEST_STARTUP
    if (!atomic_load(&nwserver_started)) {
        mark_startup("/sim/link/wifi-manager-before-nwserver");
        return NULL;
    }
    mark_startup("/sim/link/wifi-manager-ready");
#endif
    return wifi;
}
void *_ZN9spnetwork16SPNetworkManager6createERKNSt7__cxx1112basic_stringIcSt11char_traitsIcESaIcEEE(const void *name)
{
    (void)name;
    return &network;
}
void _ZN9spnetwork13SPWifiManager15ReleaseInstanceEPS0_(void *self) { (void)self; }
void _ZN9spnetwork16SPNetworkManager15ReleaseInstanceEPS0_(void *self) { (void)self; }

static int (*const display_vtable[94])(void *) = {[0 ... 93] = hardware_unavailable};
static const void *platform = platform_vtable;
static const void *display = display_vtable;
void *_ZN9spplfctrl17SPPlatformControl11GetInstanceEv(void) { return &platform; }
void _ZN9spplfctrl17SPPlatformControl15ReleaseInstanceEPS0_(void *self) { (void)self; }
void *_ZN8dispctrl13SPDispControl11GetInstanceEv(void) { return &display; }

int __android_log_write(int priority, const char *tag, const char *message)
{
    if (priority >= 3) fprintf(stderr, "%s: %s\n", tag ? tag : "", message ? message : "");
    return 0;
}

int __android_log_print(int priority, const char *tag, const char *format, ...)
{
    if (priority >= 3) {
        fprintf(stderr, "%s: ", tag ? tag : "");
        va_list arguments;
        va_start(arguments, format);
        vfprintf(stderr, format ? format : "", arguments);
        va_end(arguments);
        fputc('\n', stderr);
    }
    return 0;
}
