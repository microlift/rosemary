mod common;

#[cfg(target_os = "macos")]
#[test]
fn builtin_libc_agrees_with_native_for_small_guest_calls() {
    const SOURCE: &str = r#"
#include <glob.h>
#include <resolv.h>
#include <regex.h>
#include <stdio.h>
#include <string.h>
#include <sys/sysctl.h>
#include <time.h>

extern int timingsafe_bcmp(const void *, const void *, size_t);

int main(int argc, char **argv) {
    if (argc != 2) return 10;
    glob_t paths = {0};
    if (glob(argv[1], 0, NULL, &paths) != 0) return 11;
    printf("glob=%zu:%s\n", paths.gl_pathc, paths.gl_pathv[0]);
    globfree(&paths);

    char machine[32];
    size_t length = sizeof machine;
    if (sysctlbyname("hw.machine", machine, &length, NULL, 0) != 0) return 12;
    printf("machine=%s\n", machine);

    struct timespec now;
    if (clock_gettime(CLOCK_REALTIME, &now) != 0 || now.tv_sec <= 0) return 13;
    printf("clock=ok\n");

    if (timingsafe_bcmp("same", "same", 4) != 0 ||
        timingsafe_bcmp("same", "else", 4) == 0) return 14;
    printf("string=ok\n");

    if (res_init() != 0) return 15;
    res_close();
    printf("resolver=ok\n");

    regex_t re = {0};
    regmatch_t found[3];
    if (regcomp(&re, "(ab|a)(b)", REG_EXTENDED) != 0) return 16;
    if (regexec(&re, "abb", 3, found, 0) != 0) return 17;
    printf("regex=%zu:%lld-%lld:%lld-%lld\n", re.re_nsub,
           (long long)found[0].rm_so, (long long)found[0].rm_eo,
           (long long)found[1].rm_so, (long long)found[1].rm_eo);
    regfree(&re);

    char bounded[] = {'a', '\0', 'b'};
    if (regncomp(&re, bounded, sizeof bounded, REG_EXTENDED) != 0) return 18;
    if (regnexec(&re, bounded, sizeof bounded, 3, found, 0) != 0) return 19;
    printf("regex-bounded=%lld-%lld\n", (long long)found[0].rm_so, (long long)found[0].rm_eo);
    regfree(&re);
    return 0;
}
"#;
    let Some(path) = common::build_x86_64("libc_mode_smoke", SOURCE, &["-lresolv"]) else {
        skip!("cannot build x86_64 fixtures");
    };
    let dir = std::env::temp_dir().join(format!("rosemary-libc-mode-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("alpha");
    std::fs::write(&file, b"x").unwrap();
    let pattern = format!("{}/*", dir.display());
    let environment = [("ROSEMARY_PREFIX", "off"), ("ROSEMARY_LIBC", "native")];
    let native = common::run_guest_env(&environment, &path, &[&pattern]);
    let environment = [("ROSEMARY_PREFIX", "off"), ("ROSEMARY_LIBC", "builtin")];
    let builtin = common::run_guest_env(&environment, &path, &[&pattern]);
    assert_eq!(native.0, Some(0), "native: {}", native.2);
    assert_eq!(builtin.0, Some(0), "builtin: {}", builtin.2);
    assert_eq!(builtin.1, native.1);
    assert!(builtin.1.contains("glob=1:"), "{}", builtin.1);
    assert!(builtin.1.contains("machine=x86_64"), "{}", builtin.1);
    assert!(builtin.1.contains("regex=2:0-3:0-2"), "{}", builtin.1);
    assert!(builtin.1.contains("regex-bounded=0-3"), "{}", builtin.1);
}

#[cfg(target_os = "macos")]
#[test]
fn builtin_pthreads_run_with_guest_attributes_and_callbacks() {
    const SOURCE: &str = r#"
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>

static pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cond = PTHREAD_COND_INITIALIZER;
static pthread_rwlock_t rwlock = PTHREAD_RWLOCK_INITIALIZER;
static pthread_once_t once = PTHREAD_ONCE_INIT;
static pthread_key_t key;
static int ready, initialized, destroyed;

static void initialize(void) { initialized++; }
static void destroy(void *value) { if (value == (void *)42) destroyed++; }
static void *worker(void *arg) {
    if (pthread_once(&once, initialize) || pthread_once(&once, initialize)) return (void *)1;
    if (pthread_setspecific(key, (void *)42) || pthread_getspecific(key) != (void *)42) return (void *)2;
    if (pthread_rwlock_wrlock(&rwlock) || pthread_rwlock_unlock(&rwlock)) return (void *)3;
    if (pthread_mutex_lock(&mutex)) return (void *)4;
    ready = 1;
    if (pthread_cond_signal(&cond) || pthread_mutex_unlock(&mutex)) return (void *)5;
    return arg;
}
int main(void) {
    pthread_attr_t attr;
    size_t size = 0;
    if (pthread_attr_init(&attr) || pthread_attr_setstacksize(&attr, 1024 * 1024)) return 10;
    if (pthread_attr_getstacksize(&attr, &size) || size != 1024 * 1024) return 11;
    if (pthread_key_create(&key, destroy) || pthread_mutex_lock(&mutex)) return 12;
    pthread_t thread;
    if (pthread_create(&thread, &attr, worker, (void *)99)) return 13;
    if (pthread_attr_destroy(&attr)) return 14;
    while (!ready) if (pthread_cond_wait(&cond, &mutex)) return 15;
    if (pthread_mutex_unlock(&mutex)) return 16;
    void *result = 0;
    if (pthread_join(thread, &result) || result != (void *)99) return 17;
    if (initialized != 1 || destroyed != 1) return 18;
    if (pthread_key_delete(key) || pthread_cond_destroy(&cond) ||
        pthread_mutex_destroy(&mutex) || pthread_rwlock_destroy(&rwlock)) return 19;
    puts("pthread=ok");
    return 0;
}
"#;
    let Some(emulated) = common::build_x86_64("libc_mode_pthread", SOURCE, &[]) else {
        skip!("cannot build x86_64 fixtures");
    };
    let Some(native) = common::build_native("libc_mode_pthread_native", SOURCE) else {
        skip!("cannot build native fixtures");
    };
    for mode in ["native", "builtin"] {
        for (path, flags) in [(&emulated, &["--emulated"][..]), (&native, &[][..])] {
            let output = common::driver_command()
                .env("ROSEMARY_PREFIX", "off")
                .env("ROSEMARY_LIBC", mode)
                .env("ROSEMARY_DEBUG_MUTEX", "1")
                .arg("run")
                .args(flags)
                .arg(path)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{mode} {flags:?}: {:?}: {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&output.stdout), "pthread=ok\n");
        }
    }
}

#[cfg(target_os = "macos")]
mod builtin {
    use super::common;
    use std::time::{Duration, Instant};

    const BOTH: &[&str] = &["--native", "--emulated"];

    fn check(name: &str, source: &str, backends: &[&str]) {
        let path = common::build_native_with(name, source, &["-arch", "arm64", "-arch", "x86_64"])
            .expect("compile universal Darwin fixture");
        for backend in backends {
            let mut child = common::driver_command()
                .env("ROSEMARY_PREFIX", "off")
                .env("ROSEMARY_LIBC", "builtin")
                .args(["run", backend, &path])
                .spawn()
                .expect("start fixture");
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    assert!(status.success(), "{name} {backend}: {status}");
                    break;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    child.wait().unwrap();
                    panic!("{name} {backend} timed out");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn once_retries_when_the_initializer_exits() {
        check(
            "once_exit",
            r#"
#include <pthread.h>
static pthread_once_t once = PTHREAD_ONCE_INIT;
static int calls;
static void init(void) {
    if (++calls == 1) pthread_exit((void *)8);
}
static void *run(void *arg) {
    pthread_once(&once, init);
    return 0;
}
int main(void) {
    pthread_t t;
    void *value = 0;
    if (pthread_create(&t, 0, run, 0) || pthread_join(t, &value)) return 1;
    if (value != (void *)8 || calls != 1) return 2;
    if (pthread_once(&once, init) || pthread_once(&once, init)) return 3;
    return calls != 2;
}
"#,
            BOTH,
        );
    }

    #[test]
    fn cancellation_relocks_the_condition_mutex_before_cleanup() {
        check(
            "cond_cancel",
            r#"
#include <pthread.h>
#include <time.h>
static pthread_mutex_t mutex = PTHREAD_ERRORCHECK_MUTEX_INITIALIZER;
static pthread_cond_t ready = PTHREAD_COND_INITIALIZER, wait_for = PTHREAD_COND_INITIALIZER;
static int started, unlocked;
static void cleanup(void *arg) { unlocked = pthread_mutex_unlock(&mutex) == 0; }
static void *run(void *timed) {
    pthread_mutex_lock(&mutex);
    pthread_cleanup_push(cleanup, 0);
    started = 1;
    pthread_cond_signal(&ready);
    if (timed) {
        struct timespec deadline = {time(0) + 30, 0};
        pthread_cond_timedwait(&wait_for, &mutex, &deadline);
    } else {
        pthread_cond_wait(&wait_for, &mutex);
    }
    pthread_cleanup_pop(1);
    return 0;
}
int main(void) {
    for (long timed = 0; timed < 2; ++timed) {
        pthread_t t;
        void *value = 0;
        started = unlocked = 0;
        pthread_mutex_lock(&mutex);
        if (pthread_create(&t, 0, run, (void *)timed)) return 1;
        while (!started) pthread_cond_wait(&ready, &mutex);
        if (pthread_cancel(t)) return 2;
        pthread_mutex_unlock(&mutex);
        if (pthread_join(t, &value) || value != PTHREAD_CANCELED || !unlocked) return 3;
    }
    return pthread_cond_destroy(&wait_for);
}
"#,
            &["--native"],
        );
    }

    #[test]
    fn writer_cannot_wait_for_its_own_read_lock() {
        check(
            "rwlock_self",
            r#"
#include <pthread.h>
#include <errno.h>
int main(void) {
    pthread_rwlock_t lock = PTHREAD_RWLOCK_INITIALIZER;
    if (pthread_rwlock_wrlock(&lock)) return 1;
    if (pthread_rwlock_tryrdlock(&lock) != EBUSY) return 2;
    if (pthread_rwlock_rdlock(&lock) != EDEADLK) return 3;
    return pthread_rwlock_unlock(&lock);
}
"#,
            BOTH,
        );
    }

    #[test]
    fn explicit_init_ignores_old_object_bytes() {
        check(
            "init_storage",
            r#"
#include <pthread.h>
#include <stdint.h>
#include <string.h>
int main(void) {
    // Recycled storage may contain the internal BUSY signature.
    uint64_t busy = 0x726d0000000000ffULL;
    pthread_mutex_t mutex;
    pthread_cond_t cond;
    pthread_rwlock_t rw;
    memcpy(&mutex, &busy, sizeof busy);
    memcpy(&cond, &busy, sizeof busy);
    memcpy(&rw, &busy, sizeof busy);
    if (pthread_mutex_init(&mutex, 0) || pthread_mutex_destroy(&mutex)) return 1;
    if (pthread_cond_init(&cond, 0) || pthread_cond_destroy(&cond)) return 2;
    return pthread_rwlock_init(&rw, 0) || pthread_rwlock_destroy(&rw);
}
"#,
            BOTH,
        );
    }

    #[test]
    fn native_thread_uses_the_supplied_stack_range() {
        check(
            "native_supplied_stack",
            r#"
#include <pthread.h>
#include <stdint.h>
#include <stdlib.h>
static const size_t size = 2 * 1024 * 1024;
static void *run(void *base) {
    char local;
    return (uintptr_t)&local - (uintptr_t)base < size ? base : 0;
}
int main(void) {
    pthread_attr_t attr;
    pthread_t t;
    void *base, *result;
    if (posix_memalign(&base, 16384, size)) return 1;
    if (pthread_attr_init(&attr) || pthread_attr_setstack(&attr, base, size)) return 2;
    if (pthread_create(&t, &attr, run, base) || pthread_join(t, &result)) return 3;
    if (result != base) return 4;
    free(base);
    return pthread_attr_destroy(&attr);
}
"#,
            &["--native"],
        );
    }

    #[test]
    fn worker_sees_its_requested_qos_and_the_main_threads_qos() {
        check(
            "thread_qos",
            r#"
#include <pthread.h>
#include <pthread/qos.h>
static pthread_t main_thread;
static void *run(void *arg) {
    qos_class_t cls;
    int rel;
    if (pthread_get_qos_class_np(main_thread, &cls, &rel) ||
        cls != QOS_CLASS_UTILITY || rel != -2) return (void *)1;
    if (pthread_get_qos_class_np(pthread_self(), &cls, &rel) ||
        cls != QOS_CLASS_BACKGROUND || rel != -3) return (void *)2;
    return 0;
}
int main(void) {
    pthread_t t;
    pthread_attr_t attr;
    void *result;
    main_thread = pthread_self();
    if (pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, -2)) return 1;
    if (pthread_attr_init(&attr) ||
        pthread_attr_set_qos_class_np(&attr, QOS_CLASS_BACKGROUND, -3)) return 2;
    if (pthread_create(&t, &attr, run, 0) || pthread_join(t, &result)) return 3;
    return (int)(long)result;
}
"#,
            BOTH,
        );
    }

    #[test]
    fn nosignal_only_suppresses_the_flagged_send() {
        check(
            "msg_nosignal",
            r#"
#include <errno.h>
#include <signal.h>
#include <sys/socket.h>
#include <unistd.h>
static volatile sig_atomic_t count;
static void handler(int sig) { ++count; }
int main(void) {
    int pair[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, pair)) return 1;
    signal(SIGPIPE, handler);
    close(pair[1]);
    if (send(pair[0], "x", 1, MSG_NOSIGNAL) != -1 || errno != EPIPE || count) return 2;
    if (send(pair[0], "x", 1, 0) != -1 || errno != EPIPE || count != 1) return 3;
    return 0;
}
"#,
            BOTH,
        );
    }
}
