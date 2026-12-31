#![allow(dead_code, clippy::doc_lazy_continuation)]

use std::path::PathBuf;
use std::process::Command;

/// Where compiled fixtures are cached.
fn fixture_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("fixtures");
    std::fs::create_dir_all(&dir).expect("create fixture dir");
    dir
}

/// Whether this host can build x86_64 Mach-O binaries.
pub fn can_build_x86_64() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| can_build("x86_64"))
}

/// Whether this host can build arm64 Mach-O binaries.
pub fn can_build_arm64() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| can_build("arm64"))
}

fn can_build(arch: &str) -> bool {
    compile_for(
        arch,
        &format!("probe_{arch}"),
        "int main(void){return 0;}",
        &[],
    )
    .is_some()
}

/// The fixture `name`, made by `build` the first time this process asks for it.
/// Tests run at once, and one that rebuilt a fixture would take it from under
/// another that is running it.
fn build_once(
    name: &str,
    source: &str,
    flags: &[&str],
    build: impl FnOnce() -> Option<String>,
) -> Option<String> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    struct Fixture {
        recipe: (String, Vec<String>),
        built: OnceLock<Option<String>>,
    }
    static FIXTURES: Mutex<Option<HashMap<String, Arc<Fixture>>>> = Mutex::new(None);

    let recipe = (
        source.to_string(),
        flags.iter().map(|f| f.to_string()).collect(),
    );
    let fixture = FIXTURES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_default()
        .entry(name.to_string())
        .or_insert_with(|| {
            Arc::new(Fixture {
                recipe: recipe.clone(),
                built: OnceLock::new(),
            })
        })
        .clone();
    assert!(fixture.recipe == recipe, "two fixtures are named {name}");
    fixture.built.get_or_init(build).clone()
}

/// Compile `source` into an x86_64 Mach-O and return its path.
pub fn build_x86_64(name: &str, source: &str, extra: &[&str]) -> Option<String> {
    let flags = [&["-arch", "x86_64"], extra].concat();
    build_once(name, source, &flags, || {
        can_build_x86_64().then(|| compile_for("x86_64", name, source, extra))?
    })
}

/// Compile `source` into an arm64 Mach-O and return its path.
pub fn build_arm64(name: &str, source: &str, extra: &[&str]) -> Option<String> {
    let flags = [&["-arch", "arm64"], extra].concat();
    build_once(name, source, &flags, || {
        can_build_arm64().then(|| compile_for("arm64", name, source, extra))?
    })
}

fn compile_for(arch: &str, name: &str, source: &str, extra: &[&str]) -> Option<String> {
    let dir = fixture_dir();
    let src = dir.join(format!("{name}.c"));
    let out = dir.join(name);
    std::fs::write(&src, source).ok()?;

    let status = Command::new("cc")
        .args(["-arch", arch])
        .args(extra)
        .arg("-o")
        .arg(&out)
        .arg(&src)
        .status()
        .ok()?;
    status.success().then(|| out.to_string_lossy().into_owned())
}

pub const HELLO_C: &str = r#"
#include <stdio.h>
#include <string.h>
#include <stdlib.h>

static void say_goodbye(void) { puts("goodbye"); }

int main(int argc, char **argv) {
    const char *who = argc > 1 ? argv[1] : "world";
    char buf[64];
    atexit(say_goodbye);
    snprintf(buf, sizeof buf, "%s (%zu)", who, strlen(who));
    printf("Hello, %s! %d %.2f\n", buf, argc, 1.5);
    puts("done");
    return abs(argc) - 1;
}
"#;

pub fn hello() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("hello", HELLO_C, &[]))
        .clone()
}

/// Calls `step` until `shared[0]` is set, counting in `shared[1]`. `argv` is the
/// host's `shared`, so a test can watch and stop a loop that never leaves linked code.
pub const SPIN_C: &str = r#"
long __attribute__((noinline)) step(long a) { return a + 1; }

int main(int argc, char **argv) {
    volatile long *shared = (volatile long *)argv;
    while (!shared[0]) {
        shared[1] = step(shared[1]);
    }
    return 0;
}
"#;

pub fn spin_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("spin", SPIN_C, &["-O1"]))
        .clone()
}

/// Loops that only the one signal sent during each ends: on memory, on a register alone,
/// and through code too far away to be translated with them.
pub const SIGNAL_LOOPS_C: &str = r#"
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <sys/ucontext.h>
#include <unistd.h>

/// Each goes around until its argument is zero.
void spin(long turns);
void spin_far(long turns);
#ifdef __x86_64__
__asm__(".globl _spin, _spin_far, _spin_back\n"
        "_spin: testq %rdi, %rdi; jnz _spin; ret\n"
        "_spin_far: testq %rdi, %rdi; jnz _spin_back; ret\n"
        ".space 0x100000, 0xcc\n"
        "_spin_back: jmp _spin_far\n");
#else
__asm__(".globl _spin, _spin_far, _spin_back\n"
        ".p2align 2\n"
        "_spin: cbnz x0, _spin\n ret\n"
        "_spin_far: cbnz x0, 1f\n ret\n 1: b _spin_back\n"
        ".space 0x100000\n"
        "_spin_back: b _spin_far\n");
#endif

static volatile sig_atomic_t delivered;
static volatile int edits;

static void handler(int signo, siginfo_t *info, void *context) {
    mcontext_t machine = ((ucontext_t *)context)->uc_mcontext;
    delivered++;
    if (!edits) return;
#ifdef __x86_64__
    machine->__ss.__rdi = 0;
#else
    machine->__ss.__x[0] = 0;
#endif
}

static void *give_up(void *unused) {
    sleep(10);
    _exit(2);
}

static void *interrupt(void *looping) {
    usleep(100000);
    pthread_kill(looping, SIGUSR1);
    return 0;
}

static void soon(void) {
    pthread_t thread;
    pthread_create(&thread, 0, interrupt, pthread_self());
}

int main(void) {
    pthread_t thread;
    struct sigaction action = {0};
    setvbuf(stdout, 0, _IONBF, 0);
    pthread_create(&thread, 0, give_up, 0);
    action.sa_sigaction = handler;
    action.sa_flags = SA_SIGINFO;
    sigaction(SIGUSR1, &action, 0);

    soon();
    while (!delivered) {}
    printf("memory %d\n", (int)delivered);

    edits = 1;
    soon();
    spin(1);
    printf("register %d\n", (int)delivered);

    soon();
    spin_far(1);
    printf("far %d\n", (int)delivered);
    return 0;
}
"#;

pub const SIGNAL_LOOPS_EXPECTED: &str = "memory 1\nregister 2\nfar 3\n";

pub const LINK_C: &str = r#"
#include <stdio.h>
#include <stdlib.h>

long __attribute__((noinline)) step(long a) { return a * 3 + 1; }
long __attribute__((noinline)) other(long a) { return a ^ 0x5a5a; }

static long (* volatile through_a_pointer)(long) = other;

int main(int argc, char **argv) {
    long n = argc > 1 ? atol(argv[1]) : 400000;
    long acc = 1;
    for (long i = 0; i < n; i++) {
        acc = step(acc);
        acc = through_a_pointer(acc);
        acc &= 0xffffff;
    }
    printf("acc=%ld\n", acc);
    return 0;
}
"#;

pub const POLYLINK_C: &str = r#"
#include <stdio.h>
#include <stdlib.h>

long __attribute__((noinline)) a(long x) { return x * 3 + 1; }
long __attribute__((noinline)) b(long x) { return x ^ 0x5a5a; }
long __attribute__((noinline)) c(long x) { return x + 7; }
long __attribute__((noinline)) d(long x) { return x - 11; }

long __attribute__((noinline)) fan_out(long x, int k) {
    if (k == 0) return a(x);
    if (k == 1) return b(x);
    if (k == 2) return c(x);
    return d(x);
}

long __attribute__((noinline)) leaf(long x) { return (x | 1) * 5; }

long __attribute__((noinline)) ladder(long x) {
    for (int i = 0; i < 16; i++) {
        if (x & 1) x = x * 3 + 1; else x >>= 1;
        if (x & 2) x ^= 0x2b; else x += 3;
    }
    return x;
}

int main(int argc, char **argv) {
    long n = argc > 1 ? atol(argv[1]) : 200000;
    long acc = 1;
    for (long i = 0; i < n; i++) {
        acc = fan_out(acc, (int)(i & 3));
        acc = leaf(acc) + leaf(acc >> 1) + leaf(acc >> 2) + leaf(acc >> 3);
        acc = ladder(acc);
        acc &= 0xffffff;
    }
    printf("acc=%ld\n", acc);
    return 0;
}
"#;

pub const QSORT_C: &str = r#"
#include <stdio.h>
#include <stdlib.h>

static int calls = 0;

static int by_int(const void *a, const void *b) {
    calls++;
    int x = *(const int *)a, y = *(const int *)b;
    return (x > y) - (x < y);
}

static void bye(void) { puts("bye"); }

int main(void) {
    int v[8] = {5, 3, 9, 1, 7, 2, 8, 4};
    atexit(bye);
    qsort(v, 8, sizeof(int), by_int);
    for (int i = 0; i < 8; i++) printf("%d", v[i]);
    printf(" calls=%s\n", calls > 0 ? "yes" : "no");
    return 0;
}
"#;

pub const CTOR_C: &str = r#"
#include <stdio.h>

static char order[8];
static int n = 0;

__attribute__((constructor(101))) static void first(void)  { order[n++] = 'a'; }
__attribute__((constructor(102))) static void second(void) { order[n++] = 'b'; }
__attribute__((constructor(103))) static void third(void)  { order[n++] = 'c'; }

int main(void) {
    order[n] = 0;
    printf("order=%s\n", order);
    return n == 3 ? 0 : 1;
}
"#;

pub const DTOR_C: &str = r#"
#include <stdio.h>
#include <stdlib.h>

static void plain(void) { puts("atexit"); }

__attribute__((destructor)) static void late(void) { puts("destructor"); }

int main(void) {
    atexit(plain);
    puts("main");
    return 0;
}
"#;

pub const LATE_CALLBACK_C: &str = r#"
#include <stdio.h>
#include <stdlib.h>

static int by_value(const void *a, const void *b) {
    int x = *(const int *)a, y = *(const int *)b;
    return (x > y) - (x < y);
}

static void late(void) {
    int v[5] = {4, 2, 5, 1, 3};
    qsort(v, 5, sizeof v[0], by_value);
    printf("late=%d%d%d%d%d\n", v[0], v[1], v[2], v[3], v[4]);
}

int main(void) {
    atexit(late);
    puts("main");
    return 0;
}
"#;

pub const THREAD_C: &str = r#"
#include <pthread.h>
#include <stdio.h>

_Thread_local int counter = 0;

static void *worker(void *arg) {
    long id = (long)arg;
    for (int i = 0; i < 10; i++) counter++;
    printf("thread %ld counter %d\n", id, counter);
    return (void *)(long)(counter * 100 + id);
}

int main(void) {
    pthread_t t[4];
    for (long i = 0; i < 4; i++) pthread_create(&t[i], 0, worker, (void *)i);
    for (long i = 0; i < 4; i++) {
        void *r = 0;
        pthread_join(t[i], &r);
        printf("joined %ld -> %ld\n", i, (long)r);
    }
    printf("main counter %d\n", counter);
    return 0;
}
"#;

pub const ERRNO_C: &str = r#"
#include <pthread.h>
#include <stdio.h>
#include <errno.h>
#include <fcntl.h>
#include <string.h>

static void *worker(void *arg) {
    (void)arg;
    int fd = open("/nonexistent/definitely/not/here", O_RDONLY);
    printf("worker fd=%d errno=%d (%s)\n", fd, errno, strerror(errno));
    return 0;
}

int main(void) {
    int fd = open("/dev/null", O_RDONLY);
    printf("main fd ok=%d errno=%d\n", fd >= 0, errno);
    pthread_t t;
    pthread_create(&t, 0, worker, 0);
    pthread_join(t, 0);
    printf("main errno still %d\n", errno);
    return 0;
}
"#;

pub const OPEN_C: &str = r#"
#include <stdio.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/stat.h>
#include <string.h>
#include <semaphore.h>

int main(int argc, char **argv) {
    if (argc < 2) return 2;
    umask(0);

    char path[1024];
    strcpy(path, argv[1]);
    strcat(path, "/created");
    unlink(path);
    int fd = open(path, O_WRONLY | O_CREAT | O_EXCL, 0604);
    if (fd < 0) { perror("open"); return 1; }
    close(fd);
    printf("open ok\n");

    // The same call without `O_CREAT`, whose third argument is not a mode at
    // all - it must not reach the kernel, and the file it opens must keep the
    // bits the call above gave it.
    fd = open(path, O_RDONLY, 0777);
    if (fd < 0) { perror("reopen"); return 1; }
    close(fd);
    printf("reopen ok\n");

    int dirfd = open(argv[1], O_RDONLY);
    if (dirfd < 0) { perror("opendir"); return 1; }
    fd = openat(dirfd, "created-at", O_WRONLY | O_CREAT | O_EXCL, 0641);
    if (fd < 0) { perror("openat"); return 1; }
    close(fd);
    close(dirfd);
    printf("openat ok\n");

    // `sem_open` is the same rule with the same flag and *two* optional
    // arguments. The count is what says they arrived: a semaphore created with
    // 2 gives two `sem_trywait`s and refuses the third.
    char name[32];
    snprintf(name, sizeof name, "/rosemarysem%d", getpid());
    sem_unlink(name);
    sem_t *sem = sem_open(name, O_CREAT | O_EXCL, 0600, 2);
    if (sem == SEM_FAILED) { perror("sem_open"); return 1; }
    printf("sem %d%d%d\n",
           sem_trywait(sem) == 0, sem_trywait(sem) == 0, sem_trywait(sem) == 0);
    sem_close(sem);
    sem_unlink(name);
    return 0;
}
"#;

pub const PTHREAD_SYNC_C: &str = r#"
#include <pthread.h>
#include <stdio.h>

static pthread_mutex_t m = PTHREAD_MUTEX_INITIALIZER;
static pthread_once_t once = PTHREAD_ONCE_INIT;
static pthread_key_t key;
static int shared = 0;
static int inits = 0;

static void init_once(void) { inits++; }
static void destroy(void *p) { printf("tsd destructor %ld\n", (long)p); }

static void *worker(void *arg) {
    pthread_once(&once, init_once);
    pthread_setspecific(key, (void *)((long)arg + 1));
    for (int i = 0; i < 1000; i++) {
        pthread_mutex_lock(&m);
        shared++;
        pthread_mutex_unlock(&m);
    }
    return (void *)(long)pthread_getspecific(key);
}

int main(void) {
    pthread_key_create(&key, destroy);
    pthread_t t[4];
    for (long i = 0; i < 4; i++) pthread_create(&t[i], 0, worker, (void *)i);
    for (int i = 0; i < 4; i++) { void *r; pthread_join(t[i], &r); printf("tsd %ld\n", (long)r); }
    printf("shared=%d inits=%d\n", shared, inits);
    return 0;
}
"#;

pub const PTHREAD_STACK_C: &str = r#"
#include <pthread.h>
#include <stdio.h>
#include <stdint.h>
#include <sys/mman.h>

static pthread_mutex_t m = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cv = PTHREAD_COND_INITIALIZER;
/* 0: worker running, 1: worker has reported, 2: main is done asking */
static int state = 0;
static void *w_addr;
static size_t w_size;
static int w_local_inside;

static int inside(uintptr_t p, void *addr, size_t size) {
    return p < (uintptr_t)addr && p >= (uintptr_t)addr - size;
}

static void *worker(void *arg) {
    int local = 0;
    void *addr = pthread_get_stackaddr_np(pthread_self());
    size_t size = pthread_get_stacksize_np(pthread_self());
    pthread_mutex_lock(&m);
    w_addr = addr;
    w_size = size;
    w_local_inside = inside((uintptr_t)&local, addr, size);
    state = 1;
    pthread_cond_broadcast(&cv);
    while (state != 2) pthread_cond_wait(&cv, &m);
    pthread_mutex_unlock(&m);
    return arg;
}

static void probe(const char *what, pthread_attr_t *a, void *supplied, size_t supplied_size) {
    pthread_t t;
    state = 0;
    if (pthread_create(&t, a, worker, (void *)0x1234) != 0) {
        printf("%s: create failed\n", what);
        return;
    }
    pthread_mutex_lock(&m);
    while (state != 1) pthread_cond_wait(&cv, &m);
    pthread_mutex_unlock(&m);

    /* From another thread entirely, by pthread_t. */
    void *other_addr = pthread_get_stackaddr_np(t);
    size_t other_size = pthread_get_stacksize_np(t);
    printf("%s: size=%zu local_inside=%d other_thread_agrees=%d\n", what, w_size,
           w_local_inside, other_addr == w_addr && other_size == w_size);
    if (supplied) {
        printf("%s: supplied=%d\n", what,
               w_addr == (void *)((char *)supplied + supplied_size) && w_size == supplied_size);
    }

    pthread_mutex_lock(&m);
    state = 2;
    pthread_cond_broadcast(&cv);
    pthread_mutex_unlock(&m);
    void *r = 0;
    pthread_join(t, &r);
    printf("%s: joined %ld\n", what, (long)r);
}

int main(void) {
    int local = 0;
    void *addr = pthread_get_stackaddr_np(pthread_self());
    printf("main: size=%zu inside=%d\n", pthread_get_stacksize_np(pthread_self()),
           inside((uintptr_t)&local, addr, pthread_get_stacksize_np(pthread_self())));

    probe("default", 0, 0, 0);

    pthread_attr_t a;
    pthread_attr_init(&a);
    probe("initialised", &a, 0, 0);
    pthread_attr_setstacksize(&a, 1024 * 1024);
    probe("sized", &a, 0, 0);
    pthread_attr_destroy(&a);

    size_t size = 256 * 1024;
    void *mem = mmap(0, size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0);
    if (mem == MAP_FAILED) {
        printf("no mapping\n");
        return 1;
    }
    pthread_attr_t b;
    pthread_attr_init(&b);
    pthread_attr_setstack(&b, mem, size);
    probe("own", &b, mem, size);
    pthread_attr_destroy(&b);
    return 0;
}
"#;

pub const TLS_C: &str = r#"
#include <stdio.h>

_Thread_local int a = 11;
_Thread_local int b;
_Thread_local long c = 22;
_Thread_local char pad[100];

int main(void) {
    b = 33;
    pad[99] = 'z';
    printf("%d %d %ld %c %d\n", a, b, c, pad[99], pad[0]);
    return 0;
}
"#;

pub const TLV_PLUGIN_C: &str = r#"
_Thread_local int plug_a = 77;
_Thread_local long plug_b;

int plug_sum(void) { plug_b += 1; return plug_a + (int)plug_b; }
"#;

pub const TLV_ROUTES_C: &str = r#"
#include <dlfcn.h>
#include <pthread.h>
#include <stdio.h>

_Thread_local int a = 11;
_Thread_local long c = 22;

/* The descriptor as the ABI lays it out, under the same asm name the
   `_Thread_local` above emits - so `desc_a.thunk` is the very word the
   compiler's own `callq *(%rdi)` loads. */
struct tlv_descriptor {
    void *(*thunk)(struct tlv_descriptor *);
    unsigned long key;
    unsigned long offset;
};
extern struct tlv_descriptor desc_a __asm__("_a");

static void *(*volatile indirect)(struct tlv_descriptor *);

static void *worker(void *arg) {
    (void)arg;
    a += 100;
    c += 200;
    printf("worker a=%d c=%ld\n", a, c);
    return NULL;
}

int main(void) {
    printf("main a=%d c=%ld\n", a, c);

    pthread_t t;
    pthread_create(&t, NULL, worker, NULL);
    pthread_join(t, NULL);
    /* The worker wrote its own block, so this thread's values are untouched. */
    printf("after a=%d c=%ld\n", a, c);

    indirect = desc_a.thunk;
    int *p = (int *)indirect(&desc_a);
    printf("byhand a=%d\n", *p);

    void *h = dlopen("libtlvplugin.dylib", RTLD_NOW);
    if (!h) { printf("dlopen failed: %s\n", dlerror()); return 1; }
    int (*plug_sum)(void) = (int (*)(void))dlsym(h, "plug_sum");
    if (!plug_sum) { printf("dlsym failed: %s\n", dlerror()); return 2; }
    printf("plug %d %d\n", plug_sum(), plug_sum());
    return 0;
}
"#;

/// Build [`TLV_ROUTES_C`] and its plugin beside it, or `None` if this host
/// cannot.
pub fn tlv_routes_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            build_x86_64(
                "libtlvplugin.dylib",
                TLV_PLUGIN_C,
                &["-dynamiclib", "-install_name", "@rpath/libtlvplugin.dylib"],
            )?;
            build_x86_64("tlv_routes", TLV_ROUTES_C, &[])
        })
        .clone()
}

pub const SETJMP_C: &str = r#"
#include <setjmp.h>
#include <stdio.h>
#include <string.h>

static jmp_buf env;
static sigjmp_buf senv;

/* File scope, not locals: a non-volatile local modified between `setjmp` and
   `longjmp` has an indeterminate value afterwards - C says so - and a fixture
   whose expected output depends on undefined behaviour tests the compiler, not
   the runtime. */
static int trips = 0, total = 0;

static void level3(int v) { printf("level3\n"); longjmp(env, v); }
static void level2(int v) { printf("level2\n"); level3(v); printf("BUG: level2 returned\n"); }
static void level1(int v) { printf("level1\n"); level2(v); printf("BUG: level1 returned\n"); }

static void plain(void)  { _longjmp(env, 9); }
static void masked(void) { siglongjmp(senv, 11); }

int main(void) {
    char guard[256];
    memset(guard, 'g', sizeof guard);
    guard[255] = 0;

    int v = setjmp(env);
    if (v == 0) {
        printf("first return\n");
        level1(42);
        printf("BUG: setjmp fell through\n");
    }
    trips++;
    total += v;
    printf("came back with %d (trip %d)\n", v, trips);
    if (v == 42) level1(0);

    if (_setjmp(env) == 0) plain();
    else printf("plain spelling ok\n");

    if (sigsetjmp(senv, 1) == 0) masked();
    else printf("masked spelling ok\n");

    printf("guard %c%c len %zu trips %d total %d\n",
           guard[0], guard[254], strlen(guard), trips, total);
    return 0;
}
"#;

/// Build [`SETJMP_C`], or `None` if this host cannot.
pub fn setjmp_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("setjmp", SETJMP_C, &[]))
        .clone()
}

pub const LONGJMP_ACROSS_C: &str = r#"
#include <setjmp.h>
#include <stdio.h>
#include <stdlib.h>

static jmp_buf outer, middle;
static int unsorted[4] = {5, 9, 1, 7};

static int by_int(const void *a, const void *b) { return *(const int *)a - *(const int *)b; }
static int leave(const void *a, const void *b) { (void)a, (void)b; longjmp(outer, 5); }
static int leave_middle(const void *a, const void *b) { (void)a, (void)b; longjmp(middle, 6); }

/* Another host frame, and then out of both or of the inner one alone. */
static int nest(const void *a, const void *b) {
    int v[2] = {2, 1};
    if (setjmp(middle) == 0) qsort(v, 2, sizeof(int), leave_middle);
    else qsort(v, 2, sizeof(int), leave);
    return by_int(a, b);
}

int main(void) {
    /* More than callbacks may nest, so one still counted after its jump shows. */
    volatile int jumps = 0;
    for (volatile int i = 0; i < 200; i++) {
        int *v = unsorted;
        int came = setjmp(outer);
        if (came == 0) {
            qsort(v, 4, sizeof(int), i % 2 ? nest : leave);
            printf("BUG: the sort returned\n");
        }
        jumps += came == 5;
    }
    printf("jumped %d times\n", jumps);
    int v[4] = {5, 9, 1, 7};
    qsort(v, 4, sizeof(int), by_int);
    printf("sorted %d %d %d %d\n", v[0], v[1], v[2], v[3]);
    return 0;
}
"#;

/// Handlers that leave the host call they interrupted, as a shell's `SIGINT` handler
/// leaves the `read` of its prompt.
pub const LONGJMP_FROM_HANDLER_C: &str = r#"
#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdio.h>
#include <unistd.h>

static sigjmp_buf env;
static volatile sig_atomic_t handled;

static void leave(int sig) { siglongjmp(env, sig); }
static void count(int sig) { (void)sig; handled++; }

static pthread_t interrupted;

static void *interrupt(void *arg) {
    usleep(20000);
    pthread_kill(interrupted, SIGALRM);
    return arg;
}

static pthread_t interrupt_soon(void) {
    pthread_t thread;
    interrupted = pthread_self();
    pthread_create(&thread, 0, interrupt, 0);
    return thread;
}

static int blocked(int sig) {
    sigset_t set;
    sigprocmask(SIG_BLOCK, 0, &set);
    return sigismember(&set, sig);
}

int main(void) {
    struct sigaction action = {.sa_handler = leave, .sa_flags = SA_RESTART};
    sigaction(SIGALRM, &action, 0);
    sigaction(SIGUSR1, &action, 0);
    static pthread_t thread;
    int fds[2];
    char byte;
    pipe(fds);

    /* Nothing is ever written, and the read would be restarted. */
    for (volatile int i = 0; i < 3; i++) {
        int came = sigsetjmp(env, 1);
        if (came == 0) {
            thread = interrupt_soon();
            read(fds[0], &byte, 1);
            printf("BUG: the read returned\n");
        }
        printf("left a read with %d, blocked %d\n", came == SIGALRM, blocked(SIGALRM));
        pthread_join(thread, 0);
    }

    volatile int jumps = 0;
    for (volatile int i = 0; i < 200; i++) {
        if (sigsetjmp(env, 1) == 0) kill(getpid(), SIGUSR1);
        else jumps++;
    }
    printf("jumped %d times\n", jumps);

    /* Without a mask to restore, the handler's stays. */
    if (sigsetjmp(env, 0) == 0) kill(getpid(), SIGUSR1);
    printf("blocked %d\n", blocked(SIGUSR1));

    /* A signal outside a call it may interrupt still waits for one that lets it in. */
    signal(SIGALRM, count);
    thread = interrupt_soon();
    while (!handled) blocked(SIGALRM);
    pthread_join(thread, 0);
    write(fds[1], "x", 1);
    printf("handled %d, read %zd\n", handled, read(fds[0], &byte, 1));
    return 0;
}
"#;

/// Build [`LONGJMP_ACROSS_C`], or `None` if this host cannot.
pub fn longjmp_across_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("longjmp_across", LONGJMP_ACROSS_C, &[]))
        .clone()
}

pub fn build_cpp(name: &str, source: &str) -> Option<String> {
    build_x86_64(name, source, &["-x", "c++", "-lc++"])
}

pub fn build_objcpp(name: &str, source: &str) -> Option<String> {
    build_x86_64(
        name,
        source,
        &["-x", "objective-c++", "-lc++", "-framework", "Foundation"],
    )
}

pub fn build_objc(name: &str, source: &str) -> Option<String> {
    build_x86_64(
        name,
        source,
        &["-x", "objective-c", "-framework", "Foundation"],
    )
}

pub const OBJC_MESSAGES_M: &str = r#"
#import <Foundation/Foundation.h>
#import <objc/runtime.h>

static int loaded = 0;

@protocol Speaks
- (const char *)says;
@end

@interface Animal : NSObject { int legs; }
- (instancetype)initWithLegs:(int)n;
- (int)legs;
- (const char *)says;
- (int)twiceLegs;
@end

@implementation Animal
+ (void)load { loaded += 1; }
- (instancetype)initWithLegs:(int)n { self = [super init]; if (self) legs = n; return self; }
- (int)legs { return legs; }
- (const char *)says { return "..."; }
/* One message and nothing else, so clang tail-jumps to objc_msgSend at -O2. */
- (int)twiceLegs { return [self legs] * 2; }
@end

@interface Dog : Animal <Speaks> { double weight; }
- (instancetype)initWithWeight:(double)w;
- (double)weight;
- (const char *)describeWith:(const char *)prefix;
+ (const char *)species;
@end

@implementation Dog
+ (void)load { loaded += 10; }
- (instancetype)initWithWeight:(double)w {
    self = [super initWithLegs:4];
    if (self) weight = w;
    return self;
}
- (double)weight { return weight; }
- (const char *)says { return "woof"; }
- (const char *)describeWith:(const char *)prefix { return prefix; }
+ (const char *)species { return "canis"; }
@end

@interface NSObject (Rosemary)
- (const char *)rosemary;
@end
@implementation NSObject (Rosemary)
- (const char *)rosemary { return "category on a host class"; }
@end

int main(void) {
    Dog *d = [[Dog alloc] initWithWeight:12.5];
    printf("load %d\n", loaded);
    printf("legs %d says %s\n", [d legs], [d says]);
    printf("inherited %s\n", [[[Animal alloc] initWithLegs:2] says]);
    printf("twice %d\n", [d twiceLegs]);
    printf("weight %.1f\n", [d weight]);
    printf("prefix %s\n", [d describeWith:"argument"]);
    printf("species %s\n", [Dog species]);
    printf("identity %d %d\n", [d class] == [Dog class], [d class] == [Animal class]);
    printf("kind %d\n", [d isKindOfClass:[Animal class]]);
    printf("name %s super %s\n",
           class_getName([d class]), class_getName(class_getSuperclass([d class])));
    printf("responds %d %d\n",
           [d respondsToSelector:@selector(weight)], [d respondsToSelector:@selector(fly)]);
    printf("conforms %d\n", [d conformsToProtocol:@protocol(Speaks)]);
    printf("category %s\n", [d rosemary]);
    NSString *s = [NSString stringWithUTF8String:"a host object"];
    printf("host %s %lu\n", [s UTF8String], (unsigned long)[s length]);
    printf("constant %s\n", [@"a constant string" UTF8String]);
    printf("nil %d %p\n", [(Dog *)nil legs], (void *)[(Dog *)nil says]);
    /* Aggregates by value, in the three shapes the two ABIs disagree about
       most. An NSRect is thirty-two bytes: the guest passes it on its *stack*
       and returns it through a hidden buffer (`objc_msgSend_stret`), while the
       host takes it in v0-v3 and returns it there. An NSPoint is two SSE
       eightbytes on one side and a two-member HFA on the other. An NSRange is
       two integer eightbytes and two `x` registers, which is the one case the
       two conventions agree on - and is worth having next to the others so a
       failure says which of the three broke. */
    NSRect rc = [[NSValue valueWithRect:NSMakeRect(1.5, 2.5, 3.5, 4.5)] rectValue];
    printf("rect %.1f %.1f %.1f %.1f\n", rc.origin.x, rc.origin.y, rc.size.width, rc.size.height);
    NSPoint pt = [[NSValue valueWithPoint:NSMakePoint(6.5, 7.5)] pointValue];
    printf("point %.1f %.1f\n", pt.x, pt.y);
    NSRange rg = [[NSValue valueWithRange:NSMakeRange(8, 9)] rangeValue];
    printf("range %lu %lu\n", (unsigned long)rg.location, (unsigned long)rg.length);
    /* A variadic method, rendered by the runtime and re-sent with the result
       standing in for its format - including `%@`, which is a message. */
    printf("format %s\n",
           [[NSString stringWithFormat:@"%d/%@/%.2f/%%", 42, @"x", 1.5] UTF8String]);
    /* Nil-terminated lists, which need not exist as methods on the host. */
    NSArray *list = [NSArray arrayWithObjects:@"a", @"b", @"c", nil];
    printf("list %lu %s\n", (unsigned long)[list count], [[list objectAtIndex:2] UTF8String]);
    NSDictionary *pairs =
        [NSDictionary dictionaryWithObjectsAndKeys:@"one", @"1", @"two", @"2", nil];
    printf("pairs %lu %s\n", (unsigned long)[pairs count], [[pairs objectForKey:@"2"] UTF8String]);
    @synchronized (d) { printf("synchronized\n"); }
    @autoreleasepool { printf("pool\n"); }
    return 0;
}
"#;

pub fn objc_messages_fixture(name: &str, extra: &[&str]) -> Option<String> {
    let mut flags = vec!["-x", "objective-c", "-framework", "Foundation"];
    flags.extend_from_slice(extra);
    build_x86_64(name, OBJC_MESSAGES_M, &flags)
}

/// Sends that are hot before what they mean changes, or that end in a jump.
pub const OBJC_HOT_SENDS_M: &str = r#"
#import <Foundation/Foundation.h>
#import <objc/runtime.h>
#include <pthread.h>
#include <setjmp.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>

#define HOT 500

typedef struct { double x, y; } Pair;
typedef struct { long a, b, c, d; } Wide;

static int initialized;

static long replacement(id self, SEL _cmd) { return 100; }

@interface Late : NSObject
+ (long)answer;
@end
@implementation Late
/* Calls out while the send that caused it is still being resolved. */
+ (void)initialize {
    initialized++;
    class_addMethod(self, @selector(added), (IMP)replacement, "q@:");
}
+ (long)answer { return 42 + initialized; }
@end

@interface A : NSObject
- (long)value;
- (long)other;
- (double)scale:(double)d by:(float)f;
- (Pair)pair;
- (Wide)wide:(long)n;
- (void)jump:(jmp_buf *)out;
@end
@implementation A
- (long)value { return 1; }
- (long)other { return 2; }
- (double)scale:(double)d by:(float)f { return d * f; }
- (Pair)pair { return (Pair){1.5, 2.5}; }
- (Wide)wide:(long)n { return (Wide){n, n + 1, n + 2, n + 3}; }
- (void)jump:(jmp_buf *)out { longjmp(*out, 7); }
@end

@interface B : A
@end
@implementation B
- (long)value { return [super value] + 10; }
@end

@interface C : A
@end
@implementation C
@end

static long total(A *a) {
    long sum = 0;
    for (int i = 0; i < HOT; i++) sum += [a value];
    return sum;
}

static int by_value(const void *l, const void *r) {
    long a = [*(A *const *)l value], b = [*(A *const *)r value];
    return a < b ? -1 : a > b;
}

static jmp_buf escape;
static int calls;
static int escapes(const void *l, const void *r) {
    if (++calls == 20) [*(A *const *)l jump:&escape];
    return by_value(l, r);
}

static atomic_int stop;
static void *swizzles(void *arg) {
    Method m = class_getInstanceMethod([C class], @selector(value));
    IMP first = method_getImplementation(m);
    for (int i = 0; i < 20000; i++) method_setImplementation(m, i & 1 ? first : (IMP)replacement);
    method_setImplementation(m, first);
    atomic_store(&stop, 1);
    return NULL;
}
static void *sends(void *arg) {
    long wrong = 0;
    do {
        for (int i = 0; i < HOT; i++) {
            long v = [(A *)arg value];
            wrong += v != 1 && v != 100;
        }
    } while (!atomic_load(&stop));
    return (void *)wrong;
}

int main(void) {
    @autoreleasepool {
        long sum = 0;
        for (int i = 0; i < HOT; i++) sum += [Late answer];
        printf("initialize %d %ld\n", initialized, sum);

        A *a = [A new], *b = [B new], *c = [C new];
        printf("hot %ld %ld %ld\n", total(a), total(b), total(c));

        class_addMethod([C class], @selector(value), (IMP)replacement, "q@:");
        printf("added %ld %ld %ld\n", total(a), total(b), total(c));
        Method value = class_getInstanceMethod([A class], @selector(value));
        method_exchangeImplementations(value, class_getInstanceMethod([A class], @selector(other)));
        printf("exchanged %ld %ld %ld\n", total(a), total(b), [a other]);
        method_setImplementation(value, (IMP)replacement);
        printf("replaced %ld %ld\n", total(a), total(b));
        object_setClass(c, [B class]);
        printf("isa %ld\n", total(c));

        double scaled = 0;
        Pair pairs = {0, 0};
        Wide wide = {0};
        A *nothing = nil;
        for (int i = 0; i < HOT; i++) {
            scaled += [a scale:i by:0.5f];
            Pair p = [a pair];
            pairs.x += p.x, pairs.y += p.y;
            Wide w = [a wide:i];
            wide.a += w.a, wide.d += w.d;
            Pair none = [nothing pair];
            scaled += [nothing scale:3 by:3] + none.x + none.y;
            sum += [nothing value];
        }
        printf("values %g %g %g %ld %ld %ld\n", scaled, pairs.x, pairs.y, wide.a, wide.d, sum);

        long equal = 0;
        NSObject *plain = [NSObject new];
        for (int i = 0; i < HOT; i++) {
            equal += [plain isEqual:plain] + [plain isKindOfClass:[A class]];
            equal += [a class] == [A class] && [a superclass] == [NSObject class];
            [plain retain], [plain release];
        }
        printf("host %ld %lu\n", equal, (unsigned long)[plain retainCount]);

        A *list[64];
        for (int i = 0; i < 64; i++) list[i] = i % 3 ? a : b;
        int landed = setjmp(escape);
        if (!landed) qsort(list, 64, sizeof *list, escapes);
        printf("landed %d after %d\n", landed, calls);
        for (int i = 0; i < 64; i++) list[i] = i % 3 ? b : a;
        qsort(list, 64, sizeof *list, by_value);
        printf("sorted %ld %ld\n", [list[0] value], [list[63] value]);

        A *shared = [C new];
        method_setImplementation(class_getInstanceMethod([C class], @selector(value)), (IMP)replacement);
        pthread_t writer, readers[3];
        for (int i = 0; i < 3; i++) pthread_create(&readers[i], NULL, sends, shared);
        pthread_create(&writer, NULL, swizzles, NULL);
        long wrong = 0;
        for (int i = 0; i < 3; i++) {
            void *n;
            pthread_join(readers[i], &n);
            wrong += (long)n;
        }
        pthread_join(writer, NULL);
        printf("raced %ld %ld\n", wrong, [shared value]);
    }
    return 0;
}
"#;

pub const OBJC_HOT_SENDS_FLAGS: &[&str] = &["-x", "objective-c", "-framework", "Foundation"];

pub fn objc_hot_sends_fixture() -> Option<String> {
    build_x86_64("objc_hot_sends", OBJC_HOT_SENDS_M, OBJC_HOT_SENDS_FLAGS)
}

pub const OBJC_HOST_AGGREGATE_M: &str = r#"
#import <Foundation/Foundation.h>

/* Ivars declared rather than synthesized: writing both accessors by hand
   suppresses synthesis, and `bounds` collides with a Carbon typedef if the
   compiler is left to guess. */
@interface Canvas : NSObject {
    NSRect _bounds;
    NSPoint _origin;
    double _scale;
}
@property (nonatomic) NSRect bounds;
@property (nonatomic) NSPoint origin;
@property (nonatomic) double scale;
@end

@implementation Canvas
/* Written out rather than @synthesize'd so the setter is unambiguously a guest
   method taking the struct by value, and so a reader can see the shape. */
- (void)setBounds:(NSRect)r { _bounds = r; }
- (NSRect)bounds { return _bounds; }
- (void)setOrigin:(NSPoint)p { _origin = p; }
- (NSPoint)origin { return _origin; }
- (void)setScale:(double)s { _scale = s; }
- (double)scale { return _scale; }
@end

int main(void) {
    Canvas *c = [[Canvas alloc] init];

    /* Host -> guest, struct by value: KVC invokes the setter itself. */
    [c setValue:[NSValue valueWithRect:NSMakeRect(1.5, 2.5, 3.5, 4.5)] forKey:@"bounds"];
    NSRect b = [c bounds];
    printf("bounds %.1f %.1f %.1f %.1f\n", b.origin.x, b.origin.y, b.size.width, b.size.height);

    [c setValue:[NSValue valueWithPoint:NSMakePoint(6.5, 7.5)] forKey:@"origin"];
    NSPoint o = [c origin];
    printf("origin %.1f %.1f\n", o.x, o.y);

    /* Host -> guest with a floating-point *return*: KVC calls the getter and
       boxes what it finds in `d0`. */
    [c setValue:@(9.25) forKey:@"scale"];
    printf("scale %.2f\n", [[c valueForKey:@"scale"] doubleValue]);

    return 0;
}
"#;

pub const OBJC_AFTER_MEMORY_ARG_M: &str = r#"
#import <Cocoa/Cocoa.h>

int main(void) {
    NSTrackingAreaOptions opts =
        NSTrackingMouseEnteredAndExited | NSTrackingMouseMoved | NSTrackingActiveAlways;
    id owner = [[NSObject alloc] init];
    NSTrackingArea *area = [[NSTrackingArea alloc] initWithRect:NSMakeRect(1.5, 2.5, 30.5, 40.5)
                                                        options:opts
                                                          owner:owner
                                                       userInfo:nil];
    NSRect r = [area rect];
    printf("rect %.1f %.1f %.1f %.1f\n", r.origin.x, r.origin.y, r.size.width, r.size.height);
    printf("options %d owner %d\n", [area options] == opts, [area owner] == owner);
    return 0;
}
"#;

/// Build [`OBJC_AFTER_MEMORY_ARG_M`], or `None` if this host cannot.
pub fn objc_after_memory_arg_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            build_x86_64(
                "objc_after_memory_arg",
                OBJC_AFTER_MEMORY_ARG_M,
                &["-x", "objective-c", "-framework", "Cocoa"],
            )
        })
        .clone()
}

/// Build [`OBJC_HOST_AGGREGATE_M`], or `None` if this host cannot.
pub fn objc_host_aggregate_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_objc("objc_host_aggregate", OBJC_HOST_AGGREGATE_M))
        .clone()
}

pub const OBJC_GUEST_UNION_M: &str = r#"
#import <Foundation/Foundation.h>

union Word {
    double d;
    struct { int lo; int hi; } halves;
};

/* Large enough to be MEMORY-class on both conventions, so the send is
   `objc_msgSend_stret` rather than the ordinary trampoline. */
struct Wide {
    union Word a;
    union Word b;
    union Word c;
};

@interface Packer : NSObject
- (struct Wide)wide;
- (NSString *)describe;
@end

@implementation Packer
- (struct Wide)wide {
    struct Wide w;
    w.a.d = 1.5;
    w.b.halves.lo = 7;
    w.b.halves.hi = 9;
    w.c.d = 2.25;
    return w;
}
/* Guest -> guest: the sender and `wide` are both this class's. */
- (NSString *)describe {
    struct Wide w = [self wide];
    return [NSString stringWithFormat:@"%.2f %d %d %.2f",
            w.a.d, w.b.halves.lo, w.b.halves.hi, w.c.d];
}
@end

int main(void) {
    printf("%s\n", [[[Packer alloc] init] describe].UTF8String);
    return 0;
}
"#;

/// Build [`OBJC_GUEST_UNION_M`], or `None` if this host cannot.
pub fn objc_guest_union_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_objc("objc_guest_union", OBJC_GUEST_UNION_M))
        .clone()
}

/// A guest that asks the runtime for host `IMP`s and calls them directly, as
/// Unity's Metal backend does with `-methodForSelector:`.
pub const OBJC_HOST_IMP_M: &str = r#"
#import <Foundation/Foundation.h>
#import <objc/runtime.h>
#include <stdio.h>

int main(void) {
    NSMutableString *s = [NSMutableString string];
    void (*append)(id, SEL, NSString *) =
        (void *)[s methodForSelector:@selector(appendString:)];
    append(s, @selector(appendString:), @"abc");
    append(s, @selector(appendString:), @"def");

    NSUInteger (*length)(id, SEL) =
        (void *)[NSString instanceMethodForSelector:@selector(length)];
    printf("%s %lu\n", s.UTF8String, (unsigned long)length(s, @selector(length)));

    unichar (*at)(id, SEL, NSUInteger) =
        (void *)class_getMethodImplementation([s class], @selector(characterAtIndex:));
    printf("char %c\n", (char)at(s, @selector(characterAtIndex:), 4));

    /* MEMORY-class return: the hidden pointer comes first. */
    NSValue *v = [NSValue valueWithRect:NSMakeRect(1.5, 2.5, 3.5, 4.5)];
    Method m = class_getInstanceMethod([v class], @selector(rectValue));
    NSRect (*rect)(id, SEL) = (void *)method_getImplementation(m);
    NSRect r = rect(v, @selector(rectValue));
    printf("rect %.1f %.1f %.1f %.1f\n", r.origin.x, r.origin.y, r.size.width, r.size.height);
    return 0;
}
"#;

/// Build [`OBJC_HOST_IMP_M`], or `None` if this host cannot.
pub fn objc_host_imp_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_objc("objc_host_imp", OBJC_HOST_IMP_M))
        .clone()
}

pub const OBJC_REFUSALS_M: &str = r#"
#import <Foundation/Foundation.h>
#include <string.h>

int main(int argc, char **argv) {
    const char *which = argc > 1 ? argv[1] : "";
    printf("before\n");
    if (!strcmp(which, "variadic")) {
        /* `appendFormat:` takes an ellipsis, and no type encoding records it. */
        NSMutableString *s = [[NSMutableString alloc] init];
        [s appendFormat:@"%d", 3];
        printf("appended %s\n", [s UTF8String]);
    } else if (!strcmp(which, "aggregate")) {
        /* `rangeOfString:` returns an NSRange by value. */
        NSRange r = [@"hello world" rangeOfString:@"world"];
        printf("range %lu\n", (unsigned long)r.location);
    } else if (!strcmp(which, "throw")) {
        @throw [NSException exceptionWithName:@"E" reason:@"r" userInfo:nil];
    }
    printf("after\n");
    return 0;
}
"#;

pub const OBJC_EXCEPTIONS_MM: &str = r#"
#import <Foundation/Foundation.h>
#include <stdio.h>

@interface Narrower : NSException @end
@implementation Narrower @end

int main(void) {
    @try {
        @throw [NSException exceptionWithName:@"E" reason:@"r" userInfo:nil];
    } @catch (NSException *e) {
        printf("caught %s %s\n", [[e name] UTF8String], [[e reason] UTF8String]);
    } @finally {
        printf("finally\n");
    }

    @try {
        @throw [Narrower exceptionWithName:@"N" reason:@"n" userInfo:nil];
    } @catch (NSException *e) {
        printf("subclass %s\n", [[e name] UTF8String]);
    }

    @try {
        @try {
            @throw [NSException exceptionWithName:@"O" reason:@"o" userInfo:nil];
        } @catch (Narrower *e) {
            printf("wrong clause\n");
        }
    } @catch (NSException *e) {
        printf("outer %s\n", [[e name] UTF8String]);
    }

    @try {
        @throw [NSException exceptionWithName:@"I" reason:@"i" userInfo:nil];
    } @catch (id e) {
        printf("id %s\n", [[e name] UTF8String]);
    }

    printf("done\n");
    return 0;
}
"#;

/// Build [`OBJC_EXCEPTIONS_MM`], or `None` if this host cannot.
pub fn objc_exceptions_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_objcpp("objc_exceptions", OBJC_EXCEPTIONS_MM))
        .clone()
}

/// Build [`OBJC_REFUSALS_M`], or `None` if this host cannot.
pub fn objc_refusals_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_objc("objc_refusals", OBJC_REFUSALS_M))
        .clone()
}

pub const EXCEPTIONS_CPP: &str = r#"
#include <cstdio>
#include <exception>
#include <pthread.h>

struct Trace { const char *n; ~Trace() { printf("~%s\n", n); } };
struct Boom { int v; ~Boom() { printf("~Boom(%d)\n", v); } };
struct Other { const char *why; };
struct Base { int v; Base(int x) : v(x) {} };
struct Derived : Base { Derived(int x) : Base(x) {} };
struct MyError : std::exception {
    const char *what() const noexcept override { return "my error"; }
};

static int level3(int n) { Trace t{"level3"}; if (n > 0) throw Boom{n * 2}; return 1; }
static int level2(int n) { Trace t{"level2"}; return level3(n) + 1; }
static int level1(int n) { Trace t{"level1"}; return level2(n) + 1; }

static void nested() {
    try {
        try { throw Other{"inner"}; }
        catch (const Boom &) { printf("BUG: matched the wrong clause\n"); }
    } catch (const Other &o) { printf("outer caught %s\n", o.why); }
}

static int same_frame() { try { throw 11; } catch (int i) { return i; } }

static void rethrower() {
    try { throw Boom{1}; }
    catch (const Boom &b) { printf("rethrowing %d\n", b.v); throw; }
}

static void *worker(void *arg) {
    try { Trace t{"thread"}; throw Boom{(int)(long)arg}; }
    catch (const Boom &b) { printf("thread caught %d\n", b.v); }
    return (void *)1;
}

int main(void) {
    try { level1(3); } catch (const Boom &b) { printf("caught Boom %d\n", b.v); }
    nested();
    try { throw 3.5; } catch (...) { printf("caught something\n"); }
    printf("same frame %d\n", same_frame());
    try { throw Other{"by value"}; } catch (Other o) { printf("by value %s\n", o.why); }
    try { throw Derived(4); } catch (const Base &b) { printf("base caught %d\n", b.v); }
    try { throw MyError{}; } catch (const std::exception &e) { printf("std %s\n", e.what()); }
    try { rethrower(); } catch (const Boom &b) { printf("finally %d\n", b.v); }

    pthread_t t;
    pthread_create(&t, 0, worker, (void *)7L);
    void *r = 0;
    pthread_join(t, &r);
    printf("thread returned %ld\n", (long)r);

    printf("done\n");
    return 0;
}
"#;

/// Build [`EXCEPTIONS_CPP`], or `None` if this host cannot.
pub fn exceptions_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_cpp("exceptions", EXCEPTIONS_CPP))
        .clone()
}

pub const UNWIND_REFUSALS_CPP: &str = r#"
#include <cstdio>
#include <cstdlib>
#include <cstring>

struct Trace { const char *n; ~Trace() { printf("~%s\n", n); } };
struct Boom { int v; };
struct A { int a; };
struct B { int b; };
struct AB : A, B { };

static void uncaught() { Trace t{"uncaught"}; throw Boom{1}; }

static int compare(const void *a, const void *b) {
    if (*(const int *)a == 9 || *(const int *)b == 9) throw Boom{2};
    return 0;
}

int main(int argc, char **argv) {
    const char *which = argc > 1 ? argv[1] : "";
    printf("before\n");
    if (!strcmp(which, "uncaught")) {
        uncaught();
    } else if (!strcmp(which, "across")) {
        int v[2] = {9, 1};
        try { qsort(v, 2, sizeof(int), compare); }
        catch (const Boom &) { printf("caught across a host frame\n"); }
    } else if (!strcmp(which, "multiple")) {
        try { throw AB{}; } catch (const B &) { printf("multiple inheritance\n"); }
    }
    printf("after\n");
    return 0;
}
"#;

/// Build [`UNWIND_REFUSALS_CPP`], or `None` if this host cannot.
pub fn unwind_refusals_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_cpp("unwind_refusals", UNWIND_REFUSALS_CPP))
        .clone()
}

pub const SIGNAL_C: &str = r#"
#include <signal.h>
#include <stdio.h>

static volatile sig_atomic_t hits = 0;

static void on_usr1(int sig) { hits++; printf("handler saw %d\n", sig); }

int main(void) {
    printf("layout %zu %zu\n", sizeof(struct sigaction), sizeof(sigset_t));

    void (*previous)(int) = signal(SIGUSR1, on_usr1);
    printf("previous was default %d\n", previous == SIG_DFL);
    raise(SIGUSR1);

    /* The round trip: what `signal` gives back must be the guest's own
       function, or restoring it installs something else entirely. */
    void (*saved)(int) = signal(SIGUSR1, SIG_IGN);
    printf("saved is mine %d\n", saved == on_usr1);
    raise(SIGUSR1);
    signal(SIGUSR1, saved);
    raise(SIGUSR1);

    struct sigaction sa, old;
    sa.sa_handler = on_usr1;
    sa.sa_flags = 0;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGUSR2, &sa, &old);
    printf("old was default %d\n", old.sa_handler == SIG_DFL);
    raise(SIGUSR2);

    sigaction(SIGUSR2, 0, &old);
    printf("queried is mine %d\n", old.sa_handler == on_usr1);

    signal(SIGUSR1, SIG_DFL);
    printf("hits %d\n", hits);
    return 0;
}
"#;

/// Build [`SIGNAL_C`], or `None` if this host cannot.
pub fn signal_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("signals", SIGNAL_C, &[]))
        .clone()
}

pub const SIGINFO_C: &str = r#"
#include <signal.h>
#include <stdio.h>

static void detailed(int sig, siginfo_t *info, void *uc) {
    (void)uc;
    printf("detailed %d %p\n", sig, info->si_addr);
}

int main(void) {
    struct sigaction sa;
    sa.sa_sigaction = detailed;
    sa.sa_flags = SA_SIGINFO;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGFPE, &sa, 0);
    raise(SIGFPE);
    printf("done\n");
    return 0;
}
"#;

/// Build [`SIGINFO_C`], or `None` if this host cannot.
pub fn siginfo_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("siginfo", SIGINFO_C, &[]))
        .clone()
}

/// Handlers for the signals `ud2`, `int3` and a bad divide raise: what they are told, what they can
/// change, and leaving one with `siglongjmp`.
pub const TRAP_C: &str = r#"
#include <setjmp.h>
#include <signal.h>
#include <stdio.h>
#include <sys/ucontext.h>

extern char ud2_at[], int3_at[], zero_at[], overflow_at[], again_at[];
static char *at;
static int skip;
static char alt[65536];
static sigjmp_buf out;

static int blocked(int sig) {
    sigset_t now;
    sigprocmask(0, 0, &now);
    return sigismember(&now, sig);
}
static void fixup(int sig, siginfo_t *info, void *raw) {
    ucontext_t *uc = raw;
    _STRUCT_MCONTEXT64 *mc = uc->uc_mcontext;
    char here;
    printf("signal %d %d code %d addr %ld rip %ld trapno %d\n", sig, info->si_signo, info->si_code,
           (long)((char *)info->si_addr - at), (long)((char *)mc->__ss.__rip - at),
           mc->__es.__trapno);
    printf("rbx %llx r12 %llx xmm7 %x carry %d on_alt %d masked %d blocked %d\n", mc->__ss.__rbx,
           mc->__ss.__r12, *(unsigned *)&mc->__fs.__fpu_xmm7, (int)mc->__ss.__rflags & 1,
           &here >= alt && &here < alt + sizeof alt, sigismember(&uc->uc_sigmask, sig),
           blocked(sig));
    __asm__ volatile("pxor %%xmm7, %%xmm7" ::: "xmm7");
    mc->__ss.__rbx = 0x77;
    mc->__ss.__rip += skip;
}
static void leave(int sig) { siglongjmp(out, sig); }

#define TRAP(label, insn) ({ \
    unsigned long long rbx, xmm7; \
    __asm__ volatile("mov $0x22, %%rbx\n mov $0x44, %%r12\n movd %%ebx, %%xmm7\n" \
        " movabs $0x8000000000000000, %%rax\n mov $-1, %%rdx\n mov $-1, %%rsi\n" \
        " xor %%ecx, %%ecx\n stc\n" \
        " .globl _" label "\n_" label ": " insn "\n mov %%rbx, %0\n movq %%xmm7, %1\n" \
        : "=r"(rbx), "=r"(xmm7) :: "rax", "rbx", "rcx", "rdx", "rsi", "r12", "xmm7", \
          "cc", "memory"); \
    printf("after: rbx %llx xmm7 %llx\n", rbx, xmm7); })

static void trips(const char *name, int save) {
    for (volatile int i = 0; i < 3; i++)
        if (!sigsetjmp(out, save)) __asm__ volatile("ud2");
    printf("%s: left blocked %d\n", name, blocked(SIGILL));
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    stack_t ss = { .ss_sp = alt, .ss_size = sizeof alt };
    sigaltstack(&ss, 0);

    struct sigaction sa = { 0 }, old;
    sa.sa_sigaction = fixup;
    sa.sa_flags = SA_SIGINFO | SA_ONSTACK;
    sigaction(SIGILL, &sa, 0);
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGTRAP, &sa, 0);
    for (int i = 0; i < 2; i++) {
        sigaction(SIGILL, 0, &old);
        printf("queried is mine %d flags %x\n", old.sa_sigaction == fixup, old.sa_flags);
    }

    at = ud2_at, skip = 2;
    TRAP("ud2_at", "ud2");
    at = int3_at, skip = 0;
    TRAP("int3_at", "int3");

    sa.sa_flags = SA_SIGINFO | SA_RESETHAND;
    sigaction(SIGFPE, &sa, 0);
    at = zero_at, skip = 2;
    TRAP("zero_at", "divl %%ecx");
    sigaction(SIGFPE, &sa, 0);
    at = overflow_at, skip = 3;
    TRAP("overflow_at", "idivq %%rsi");
    /* Darwin never resets this one. */
    sigaction(SIGILL, &sa, 0);
    at = again_at, skip = 2;
    TRAP("again_at", "ud2");
    sigaction(SIGILL, 0, &old);
    printf("reset %d\n", old.sa_handler == SIG_DFL);

    printf("previous is mine %d\n", signal(SIGILL, leave) == (void (*)(int))fixup);
    trips("saving the mask", 1);

    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR2);
    sigprocmask(SIG_BLOCK, &set, 0);
    jmp_buf here;
    if (!setjmp(here)) { sigprocmask(SIG_UNBLOCK, &set, 0); longjmp(here, 1); }
    printf("setjmp: blocked %d\n", blocked(SIGUSR2));
    if (!_setjmp(here)) { sigprocmask(SIG_UNBLOCK, &set, 0); _longjmp(here, 1); }
    printf("_setjmp: blocked %d\n", blocked(SIGUSR2));
    return 0;
}
"#;

/// Build [`TRAP_C`], or `None` if this host cannot.
pub fn trap_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("trap", TRAP_C, &["-O1"]))
        .clone()
}

/// `SA_SIGINFO` handlers on an alternate stack, over a blocked call and a running
/// loop, and one that edits the registers and the mask it returns to.
pub const ASYNC_SIGINFO_C: &str = r#"
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ucontext.h>
#include <unistd.h>

static volatile int handled, spinning, stop;
static volatile unsigned long long seen_rsp;
static char *volatile alt;
static volatile int on_alt, code, number;

static void note(int sig, siginfo_t *info, void *raw) {
    ucontext_t *uc = raw;
    char here;
    number = sig;
    code = info->si_signo;
    seen_rsp = uc->uc_mcontext->__ss.__rsp;
    on_alt = alt && &here > alt && &here < alt + SIGSTKSZ;
    handled++;
}
static void edit(int sig, siginfo_t *info, void *raw) {
    ((ucontext_t *)raw)->uc_mcontext->__ss.__rbx = 42;
    sigaddset(&((ucontext_t *)raw)->uc_sigmask, SIGUSR2);
}
static void install(int sig, void (*h)(int, siginfo_t *, void *), int flags) {
    struct sigaction sa = { 0 };
    sa.sa_sigaction = h;
    sa.sa_flags = SA_SIGINFO | SA_RESTART | flags;
    sigaction(sig, &sa, 0);
}

static int fds[2];
static void *reader(void *arg) {
    stack_t ss = { .ss_sp = malloc(SIGSTKSZ), .ss_size = SIGSTKSZ };
    char c = 0;
    sigaltstack(&ss, 0);
    alt = ss.ss_sp;
    *(void **)arg = &c;
    long n = read(fds[0], &c, 1);
    printf("read %ld %c\n", n, c);
    return 0;
}
static void *spinner(void *arg) {
    while (!stop) { spinning = 1; sched_yield(); }
    return 0;
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    install(SIGUSR1, note, SA_ONSTACK);
    struct sigaction old;
    sigaction(SIGUSR1, 0, &old);
    printf("oldact %d flags %x\n", old.sa_sigaction == note, old.sa_flags);

    pipe(fds);
    pthread_t t;
    void *volatile frame = 0;
    pthread_create(&t, 0, reader, (void *)&frame);
    while (!frame || !alt) usleep(1000);
    usleep(50000);
    pthread_kill(t, SIGUSR1);
    for (int i = 0; i < 2000 && !handled; i++) usleep(1000);
    long apart = (long)((char *)frame - (char *)seen_rsp);
    printf("blocked: handled %d signal %d %d on_alt %d near %d\n", handled, number, code, on_alt,
           apart > -4096 && apart < 4096);
    write(fds[1], "x", 1);
    pthread_join(t, 0);

    handled = 0;
    pthread_create(&t, 0, spinner, 0);
    while (!spinning) usleep(1000);
    for (int round = 1; round <= 100; round++) {
        pthread_kill(t, SIGUSR1);
        for (int i = 0; i < 2000 && handled < round; i++) usleep(1000);
        if (handled != round) { printf("lost one at %d: %d\n", round, handled); break; }
    }
    stop = 1;
    pthread_join(t, 0);
    printf("running: handled %d\n", handled);

    install(SIGUSR2, edit, 0);
    unsigned long long rbx;
    long pid = getpid(), sig = SIGUSR2;
    /* `kill`, unlike `raise`, leaves rbx alone between the caller and the system call. */
    __asm__ volatile("movq $1, %%rbx\n call _kill\n movq %%rbx, %0"
                     : "=r"(rbx), "+D"(pid), "+S"(sig) :
                     : "rbx", "rax", "rcx", "rdx", "r8", "r9", "r10", "r11", "cc", "memory");
    sigset_t now;
    sigprocmask(0, 0, &now);
    printf("edited rbx %llu, left blocked %d\n", rbx, sigismember(&now, SIGUSR2));

    void (*saved)(int) = signal(SIGUSR1, SIG_IGN);
    printf("signal returned guest handler %d\n", saved == (void (*)(int))note);
    return 0;
}
"#;

/// Build [`ASYNC_SIGINFO_C`], or `None` if this host cannot.
pub fn async_siginfo_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("async_siginfo", ASYNC_SIGINFO_C, &["-O1"]))
        .clone()
}

/// Build [`THREAD_C`], or `None` if this host cannot.
pub fn thread_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("threads", THREAD_C, &[]))
        .clone()
}

/// Build [`ERRNO_C`], or `None` if this host cannot.
pub fn errno_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("errno_thread", ERRNO_C, &[]))
        .clone()
}

/// Build [`OPEN_C`], or `None` if this host cannot.
pub fn open_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("open_mode", OPEN_C, &[]))
        .clone()
}

/// Build [`PTHREAD_STACK_C`], or `None` if this host cannot.
pub fn pthread_stack_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("pthread_stack", PTHREAD_STACK_C, &[]))
        .clone()
}

/// Build [`PTHREAD_SYNC_C`], or `None` if this host cannot.
pub fn pthread_sync_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("pthread_sync", PTHREAD_SYNC_C, &[]))
        .clone()
}

pub const INT128_C: &str = r#"
#include <stdio.h>

static void show(const char *tag, unsigned __int128 v) {
    printf("%s %llu:%llu\n", tag, (unsigned long long)(v >> 64), (unsigned long long)v);
}

int main(int argc, char **argv) {
    (void)argv;
    unsigned __int128 a = ((unsigned __int128)1 << 100) + 12345;
    unsigned __int128 b = (unsigned __int128)argc * 3;
    show("uq", a / b);
    show("ur", a % b);
    __int128 c = -(__int128)a;
    __int128 d = (__int128)argc * 3;
    show("sq", (unsigned __int128)(c / d));
    show("sr", (unsigned __int128)(c % d));
    return 0;
}
"#;

/// Build [`INT128_C`], or `None` if this host cannot.
pub fn int128_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("int128", INT128_C, &[]))
        .clone()
}

pub const CFSTRING_C: &str = r#"
#include <CoreFoundation/CoreFoundation.h>
#include <stdio.h>

int main(void) {
    CFStringRef s = CFStringCreateWithCString(NULL, "fmodstudio", kCFStringEncodingUTF8);
    CFIndex len = CFStringGetLength(s);
    CFIndex max = CFStringGetMaximumSizeForEncoding(len, kCFStringEncodingUTF8);
    char buf[256];
    buf[0] = 0;
    Boolean ok = CFStringGetCString(s, buf, max + 1, kCFStringEncodingUTF8);
    printf("len %ld max %ld ok %d buf '%s'\n", (long)len, (long)max, (int)ok, buf);
    CFRelease(s);
    return 0;
}
"#;

pub const RUNLOOP_C: &str = r#"
#include <CoreFoundation/CoreFoundation.h>
#include <stdio.h>

static int source_calls = 0;
static int timer_calls = 0;
static CFRunLoopSourceRef the_source;

static void performed(void *info) {
    source_calls++;
    printf("source %d info %ld\n", source_calls, (long)(intptr_t)info);
}

static void fired(CFRunLoopTimerRef timer, void *info) {
    timer_calls++;
    printf("timer %d info %ld\n", timer_calls, (long)(intptr_t)info);
    /* Signalled from inside a timer callback, so the next turn of the loop
       services it: a source and a timer in the same loop, in order. */
    CFRunLoopSourceSignal(the_source);
    CFRunLoopWakeUp(CFRunLoopGetCurrent());
}

int main(void) {
    CFRunLoopSourceContext sc;
    memset(&sc, 0, sizeof sc);
    sc.info = (void *)(intptr_t)42;
    sc.perform = performed;
    the_source = CFRunLoopSourceCreate(NULL, 0, &sc);
    CFRunLoopAddSource(CFRunLoopGetCurrent(), the_source, kCFRunLoopDefaultMode);

    CFRunLoopTimerContext tc;
    memset(&tc, 0, sizeof tc);
    tc.info = (void *)(intptr_t)7;
    CFRunLoopTimerRef timer = CFRunLoopTimerCreate(
        NULL, CFAbsoluteTimeGetCurrent() + 0.01, 0.01, 0, 0, fired, &tc);
    CFRunLoopAddTimer(CFRunLoopGetCurrent(), timer, kCFRunLoopDefaultMode);

    while (timer_calls < 2 || source_calls < 2) {
        if (CFRunLoopRunInMode(kCFRunLoopDefaultMode, 1.0, true) == kCFRunLoopRunFinished) {
            printf("the loop emptied\n");
            break;
        }
    }
    CFRunLoopTimerInvalidate(timer);
    printf("done %d %d\n", source_calls >= 2, timer_calls >= 2);
    return 0;
}
"#;

pub const DLOPEN_FRAMEWORK_C: &str = r#"
#include <dlfcn.h>
#include <stdio.h>
int main(void) {
    const char *cf = "/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation";
    void *h = dlopen(cf, RTLD_LAZY);
    printf("handle %d\n", h != NULL);
    void *f = h ? dlsym(h, "CFStringGetLength") : NULL;
    printf("scoped %d\n", f != NULL);
    printf("absent %d\n", h ? dlsym(h, "NoSuchFunctionAnywhere") != NULL : 0);
    printf("global %d\n", dlsym(RTLD_DEFAULT, "CFStringGetLength") != NULL);
    return 0;
}
"#;

/// Build [`DLOPEN_FRAMEWORK_C`], or `None` if this host cannot.
pub fn dlopen_framework_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("dlopen_framework", DLOPEN_FRAMEWORK_C, &[]))
        .clone()
}

pub const BLOCK_C: &str = r#"
#include <Block.h>
#include <stdio.h>

typedef void (^Adder)(int);

/// The captured `base` outlives this frame only if the copy took it along.
static Adder made(int base, int *sink) {
    return Block_copy(^(int x) { *sink = base + x; });
}

int main(void) {
    int sink = 0;
    Adder add = made(40, &sink);
    add(2);
    printf("captured %d\n", sink);

    __block int counter = 0;
    void (^bump)(void) = ^{ counter++; };
    void (^kept)(void) = Block_copy(bump);
    bump();
    kept();
    kept();
    printf("byref %d\n", counter);

    Block_release(kept);
    Block_release(add);

    void (^global)(void) = ^{ printf("global ran\n"); };
    void (^copied)(void) = Block_copy(global);
    printf("global same %d\n", copied == global);
    copied();
    Block_release(copied);

    /* Copying a block that captured a block copies the inner one through the
       outer one's copy helper, and a __block block variable has keep and
       destroy helpers of its own. */
    int nested = 0;
    int *nested_at = &nested;
    void (^inner)(int) = ^(int x) { *nested_at = x; };
    void (^outer)(void) = ^{ inner(7); };
    void (^outer_kept)(void) = Block_copy(outer);
    outer_kept();
    Block_release(outer_kept);
    printf("nested %d\n", nested);

    __block void (^held)(int) = inner;
    void (^through_byref)(void) = ^{ held(9); };
    void (^byref_kept)(void) = Block_copy(through_byref);
    byref_kept();
    Block_release(byref_kept);
    printf("held %d\n", nested);
    return 0;
}
"#;

/// Build [`BLOCK_C`], or `None` if this host cannot.
pub fn block_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("block", BLOCK_C, &[]))
        .clone()
}

/// Build [`RUNLOOP_C`], or `None` if this host cannot.
pub fn runloop_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("runloop", RUNLOOP_C, &["-framework", "CoreFoundation"]))
        .clone()
}

/// Build [`CFSTRING_C`], or `None` if this host cannot.
pub fn cfstring_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("cfstring", CFSTRING_C, &["-framework", "CoreFoundation"]))
        .clone()
}

pub const TAILCALL_C: &str = r#"
#include <netdb.h>
#include <netinet/in.h>
#include <stdio.h>
#include <string.h>

__attribute__((noinline))
static int fwd(const struct sockaddr *sa, socklen_t sl, char *h, socklen_t hl,
               char *s, socklen_t sl2, int flags) {
    __attribute__((musttail)) return getnameinfo(sa, sl, h, hl, s, sl2, flags);
}

static char host[128], serv[64];

int main(int argc, char **argv) {
    (void)argv;
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_len = sizeof a;
    a.sin_family = AF_INET;
    a.sin_port = htons(80);
    a.sin_addr.s_addr = htonl(0x7f000001);
    /* Opaque to the optimiser, so the flags word really travels. */
    int flags = argc > 99 ? 0 : (NI_NUMERICHOST | NI_NUMERICSERV);
    int rc = fwd((struct sockaddr *)&a, sizeof a, host, sizeof host,
                 serv, sizeof serv, flags);
    printf("rc %d host %s serv %s\n", rc, host, serv);
    return 0;
}
"#;

/// Build [`TAILCALL_C`], or `None` if this host cannot.
pub fn tailcall_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("tailcall", TAILCALL_C, &[]))
        .clone()
}

pub const TRAMPOLINE_C: &str = r#"
#include <arpa/inet.h>
#include <dlfcn.h>
#include <netdb.h>
#include <netinet/in.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>

/* `volatile`, so the call really goes through the pointer and clang does not
   turn it back into a call site - which would test the path that already
   worked. */
static size_t (*volatile len_slot)(const char *) = strlen;
static int (*volatile gni_slot)(const struct sockaddr *, socklen_t, char *,
                                socklen_t, char *, socklen_t, int) = getnameinfo;

int main(void) {
    printf("slot len=%zu\n", len_slot("abcdef"));

    size_t (*len_dl)(const char *) =
        (size_t (*)(const char *))dlsym(RTLD_DEFAULT, "strlen");
    printf("dlsym len=%zu same=%d\n", len_dl ? len_dl("abcdefgh") : 0,
           (void *)len_dl == (void *)len_slot);

    char host[64], serv[32];
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_len = sizeof a;
    a.sin_family = AF_INET;
    a.sin_port = htons(80);
    a.sin_addr.s_addr = htonl(0x7f000001);
    int rc = gni_slot((struct sockaddr *)&a, sizeof a, host, sizeof host,
                      serv, sizeof serv, NI_NUMERICHOST | NI_NUMERICSERV);
    printf("gni rc=%d host=%s serv=%s\n", rc, host, serv);
    return 0;
}
"#;

/// Build [`TRAMPOLINE_C`], or `None` if this host cannot.
pub fn trampoline_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("trampoline", TRAMPOLINE_C, &[]))
        .clone()
}

pub const CMPXCHG16B_C: &str = r#"
#include <pthread.h>
#include <stdio.h>

typedef struct { unsigned long lo, hi; } pair;
static _Alignas(16) pair shared;

static void *worker(void *unused) {
    (void)unused;
    for (int i = 0; i < 10000; i++) {
        for (;;) {
            pair seen = shared;
            pair next = { seen.lo + 1, seen.hi + 1 };
            __int128 want, give;
            __builtin_memcpy(&want, &seen, 16);
            __builtin_memcpy(&give, &next, 16);
            if (__sync_bool_compare_and_swap((__int128 *)&shared, want, give)) break;
        }
    }
    return 0;
}

int main(void) {
    pthread_t t[4];
    for (int i = 0; i < 4; i++) pthread_create(&t[i], 0, worker, 0);
    for (int i = 0; i < 4; i++) pthread_join(t[i], 0);
    printf("lo %lu hi %lu torn %d\n", shared.lo, shared.hi, shared.lo != shared.hi);
    return 0;
}
"#;

/// Build [`CMPXCHG16B_C`], or `None` if this host cannot.
pub fn cmpxchg16b_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("cmpxchg16b", CMPXCHG16B_C, &["-mcx16"]))
        .clone()
}

pub const FAULT_C: &str = r#"
#include <stdio.h>
#include <stdlib.h>

int main(void) {
    printf("about to fault\n");
    fflush(stdout);
    volatile long *p = (volatile long *)strtoull("0x4141414141414141", NULL, 16);
    *p = 1;
    printf("still here\n");
    return 0;
}
"#;

pub const SYSCALL_C: &str = r#"
#include <stdio.h>

int main(void) {
    printf("before\n");
    fflush(stdout);
    __asm__ volatile(
        "movq $0x2000004, %%rax\n\t"
        "movq $1, %%rdi\n\t"
        "leaq 1f(%%rip), %%rsi\n\t"
        "movq $4, %%rdx\n\t"
        "syscall\n\t"
        "jmp 2f\n\t"
        "1: .ascii \"raw\\n\"\n\t"
        "2:"
        ::: "rax", "rdi", "rsi", "rdx", "rcx", "r11", "memory");
    printf("after\n");
    return 0;
}
"#;

/// Build [`SYSCALL_C`], or `None` if this host cannot.
pub fn syscall_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("guest_syscall", SYSCALL_C, &[]))
        .clone()
}

pub const TRANSLATED_SYSCALL_C: &str = r#"
#include <errno.h>
#include <stdio.h>
#include <unistd.h>

int main(void) {
    long pid, err;
    unsigned char pid_cf, err_cf;
    errno = 77;
    // CF set going in, so a success has to clear it.
    __asm__ volatile("stc\n\tsyscall\n\tsetc %1"
                     : "=a"(pid), "=r"(pid_cf) : "a"(0x2000014L)
                     : "rcx", "rdx", "r11", "memory", "cc");
    // close(-1)
    __asm__ volatile("syscall\n\tsetc %1"
                     : "=a"(err), "=r"(err_cf) : "a"(0x2000006L), "D"(-1L)
                     : "rcx", "rdx", "r11", "memory", "cc");
    int seen = errno;
    printf("getpid %d cf %d close %ld cf %d errno %d\n", pid == getpid(), pid_cf, err, err_cf, seen);
    return 0;
}
"#;

/// Build [`TRANSLATED_SYSCALL_C`], or `None` if this host cannot.
pub fn translated_syscall_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("guest_translated_syscall", TRANSLATED_SYSCALL_C, &[]))
        .clone()
}

pub const SET_LDT_C: &str = r#"
#include <architecture/i386/table.h>
#include <errno.h>
#include <i386/user_ldt.h>
#include <stdio.h>

int main(void) {
    union ldt_entry entry = {0};
    errno = 0;
    int ret = i386_set_ldt(LDT_AUTO_ALLOC, &entry, 1);
    int seen = errno;
    long raw;
    unsigned char raw_cf;
    // i386_set_ldt64, the machdep trap libsystem_kernel's wrapper issues.
    __asm__ volatile("syscall\n\tsetc %1"
                     : "=a"(raw), "=r"(raw_cf)
                     : "a"(0x3000005L), "D"((long)LDT_AUTO_ALLOC), "S"(&entry), "d"(1L)
                     : "rcx", "r11", "memory", "cc");
    printf("call %d errno %d raw %ld cf %d\n", ret, seen, raw, raw_cf);
    return 0;
}
"#;

/// Build [`SET_LDT_C`], or `None` if this host cannot.
pub fn set_ldt_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("guest_set_ldt", SET_LDT_C, &[]))
        .clone()
}

pub const RDTSC_C: &str = r#"
#include <mach/mach_time.h>
#include <stdio.h>
#include <stdint.h>
#include <unistd.h>

static uint64_t rdtsc(int *zero_extended) {
    uint64_t lo, hi;
    // All ones going in, so the upper halves have to be written.
    __asm__ volatile("movq $-1, %%rax\n\tmovq $-1, %%rdx\n\trdtsc" : "=a"(lo), "=d"(hi));
    *zero_extended = (lo >> 32) == 0 && (hi >> 32) == 0;
    return hi << 32 | lo;
}

int main(void) {
    int z0, z1;
    mach_timebase_info_data_t tb;
    mach_timebase_info(&tb);
    uint64_t t0 = rdtsc(&z0), m0 = mach_absolute_time();
    usleep(50000);
    uint64_t t1 = rdtsc(&z1), m1 = mach_absolute_time();
    double nanos = (double)(m1 - m0) * tb.numer / tb.denom;
    double ratio = (double)(t1 - t0) / nanos;
    printf("zero-extended %d advances %d nanoseconds %d\n", z0 && z1, t1 > t0, ratio > 0.9 && ratio < 1.1);
    return 0;
}
"#;

/// Build [`RDTSC_C`], or `None` if this host cannot.
pub fn rdtsc_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("guest_rdtsc", RDTSC_C, &[]))
        .clone()
}

/// Build [`FAULT_C`], or `None` if this host cannot.
pub fn fault_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("guest_fault", FAULT_C, &[]))
        .clone()
}

pub const PROFILE_C: &str = r#"
#include <stdio.h>
#include <stdlib.h>

static unsigned long spin(unsigned long n) {
    unsigned long a = 1;
    for (unsigned long i = 0; i < n; i++) {
        a = a * 6364136223846793005UL + 1442695040888963407UL;
        a ^= a >> 33;
    }
    return a;
}

static unsigned long chatty(unsigned long n) {
    unsigned long a = 0;
    char buf[32];
    for (unsigned long i = 0; i < n; i++) {
        snprintf(buf, sizeof buf, "%lu", i);
        a += (unsigned long)atoi(buf);
    }
    return a;
}

int main(void) {
    printf("%lu %lu\n", spin(200000000UL), chatty(100000UL));
    return 0;
}
"#;

/// Build [`PROFILE_C`], or `None` if this host cannot.
pub fn profile_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("guest_profile", PROFILE_C, &["-O1"]))
        .clone()
}

/// `_tlv_atexit` - the call a C++ `thread_local` with a destructor compiles to -
/// on two worker threads and the main thread, with a destructor that reads a
/// thread-local, and a million thread-local reads in between.
///
/// What Darwin prints: each worker's terminators last-registered first, reading the
/// worker's own value; the main thread's at `exit`, before any `atexit` handler.
pub const TLV_EXIT_C: &str = r#"
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
extern void _tlv_atexit(void (*)(void *), void *);
_Thread_local int value = 7;
static void bye(void *tag) { printf("bye %s value=%d\n", (const char *)tag, value); fflush(stdout); }
static void at_exit(void) { printf("atexit\n"); fflush(stdout); }
static void *worker(void *arg) {
    value = 100 + (int)(long)arg;
    _tlv_atexit(bye, "first");
    _tlv_atexit(bye, "second");
    return 0;
}
int main(void) {
    atexit(at_exit);
    for (long i = 0; i < 2; i++) {
        pthread_t t;
        pthread_create(&t, 0, worker, (void *)i);
        pthread_join(t, 0);
    }
    long sum = 0;
    for (int i = 0; i < 1000000; i++) { value += 1; sum += value; }
    printf("sum %ld\n", sum);
    _tlv_atexit(bye, "main");
    return 0;
}
"#;

/// Build [`TLV_EXIT_C`] for the guest, or `None` if this host cannot.
pub fn tlv_exit_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("tlv_exit", TLV_EXIT_C, &[]))
        .clone()
}

/// Build [`TLS_C`], or `None` if this host cannot.
pub fn tls_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("thread_locals", TLS_C, &[]))
        .clone()
}

/// Whether this host runs a slice of its own architecture without translating it.
/// Windows' calling convention is not the one an x86-64 slice is compiled for.
pub const HAS_NATIVE_BACKEND: bool = cfg!(not(windows));

pub fn build_native(name: &str, source: &str) -> Option<String> {
    build_native_with(name, source, &[])
}

pub fn build_native_with(name: &str, source: &str, extra: &[&str]) -> Option<String> {
    build_once(name, source, extra, || compile_native(name, source, extra))
}

fn compile_native(name: &str, source: &str, extra: &[&str]) -> Option<String> {
    if !HAS_NATIVE_BACKEND {
        return None;
    }
    let dir = fixture_dir();
    let src = dir.join(format!("{name}.c"));
    let out = dir.join(name);
    std::fs::write(&src, source).ok()?;

    // Before the source, as [`build_x86_64`] has them: `cc` ignores a `-x c++`
    // that comes after the last input file, and says so only as a warning.
    let status = Command::new("cc")
        .args(extra)
        .arg("-o")
        .arg(&out)
        .arg(&src)
        .status()
        .ok()?;
    if !status.success() {
        return None;
    }
    // And it has to be a Mach-O, which is the whole point of a "native" fixture:
    // it exists to be run by the native backend, and that backend loads Mach-O. On a
    // host that is not a Mac, `cc` succeeds and produces an ELF, and a test handed one
    // of those fails on a magic number rather than skipping.
    host_macho(out.to_str()?).then(|| out.to_string_lossy().into_owned())
}

pub fn run_native(path: &str) -> Option<(Option<i32>, String)> {
    run_native_with(path, &[])
}

/// [`run_native`], with arguments - for a fixture that selects a case by one.
pub fn run_native_with(path: &str, args: &[&str]) -> Option<(Option<i32>, String)> {
    // Wine on a Mac starts one and then waits for it forever.
    if cfg!(windows) {
        return None;
    }
    let out = Command::new(path).args(args).output().ok()?;
    out.status.code().is_some().then(|| {
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    })
}

pub fn link_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("blocklink", LINK_C, &["-O1"]))
        .clone()
}

/// Build [`POLYLINK_C`], or `None` if this host cannot.
///
/// `-O1` for the same reason [`link_fixture`] uses it.
pub fn polylink_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("polylink", POLYLINK_C, &["-O1"]))
        .clone()
}

/// Build [`QSORT_C`], or `None` if this host cannot.
pub fn qsort_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("qsort_cb", QSORT_C, &[]))
        .clone()
}

/// Build [`CTOR_C`], or `None` if this host cannot.
pub fn ctor_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("ctors", CTOR_C, &[]))
        .clone()
}

/// Build [`DTOR_C`], or `None` if this host cannot.
pub fn dtor_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("dtors", DTOR_C, &[]))
        .clone()
}

/// Build [`LATE_CALLBACK_C`], or `None` if this host cannot.
pub fn late_callback_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("late_callback", LATE_CALLBACK_C, &[]))
        .clone()
}

pub const VALIST_C: &str = r#"
#include <stdio.h>
#include <stdarg.h>
#include <stdlib.h>

static void logline(const char *fmt, ...) {
    va_list ap; va_start(ap, fmt);
    vfprintf(stdout, fmt, ap);
    va_end(ap);
}
static void tobuf(char *out, size_t n, const char *fmt, ...) {
    va_list ap; va_start(ap, fmt);
    vsnprintf(out, n, fmt, ap);
    va_end(ap);
}
static char *alloced(const char *fmt, ...) {
    va_list ap; va_start(ap, fmt); char *p = NULL;
    vasprintf(&p, fmt, ap);
    va_end(ap);
    return p;
}

int main(void) {
    logline("ints %d %d %d %d %d %d %d %d %d\n", 1, 2, 3, 4, 5, 6, 7, 8, 9);
    logline("fps %.1f %.1f %.1f %.1f %.1f %.1f %.1f %.1f %.1f\n",
            1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5, 8.5, 9.5);
    logline("mixed %s %d %.2f %s %d\n", "a", 7, 2.25, "b", 8);
    char buf[16];
    tobuf(buf, sizeof buf, "%s-%d-%s", "truncate", 42, "me");
    printf("bounded %s\n", buf);
    char *p = alloced("alloc %d %s", 5, "ok");
    printf("%s\n", p);
    free(p);
    return 0;
}
"#;

/// Build [`VALIST_C`], or `None` if this host cannot.
pub fn valist_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("valist", VALIST_C, &[]))
        .clone()
}

pub const PLUGIN_C: &str = r#"
#include <stdio.h>
#include <string.h>

extern int executable_value(void);

__attribute__((constructor)) static void plugin_init(void) {
    printf("plugin loaded %d\n", executable_value());
}

int plugin_len(const char *s) { return (int)strlen(s); }
"#;

/// The program that loads [`PLUGIN_C`], named without a directory - which is
/// what a bundled application does, and what makes the search beside the
/// executable load-bearing rather than a convenience.
pub const DLOPEN_C: &str = r#"
#include <dlfcn.h>
#include <stdio.h>

int main(void) {
    void *h = dlopen("libplugin.dylib", RTLD_NOW);
    if (!h) { printf("dlopen failed: %s\n", dlerror()); return 1; }
    int (*len)(const char *) = (int (*)(const char *))dlsym(h, "plugin_len");
    if (!len) { printf("dlsym failed: %s\n", dlerror()); return 2; }
    printf("len=%d\n", len("abcdef"));
    /* A name nothing defines must be null *and* leave a message behind. */
    void *missing = dlsym(h, "plugin_no_such_symbol");
    const char *why = dlerror();
    printf("missing=%d reported=%d\n", missing == NULL, why != NULL);
    dlclose(h);
    return 0;
}

int executable_value(void) { return 42; }
"#;

pub fn dlopen_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            build_x86_64(
                "libplugin.dylib",
                PLUGIN_C,
                &[
                    "-dynamiclib",
                    "-install_name",
                    "@rpath/libplugin.dylib",
                    "-undefined",
                    "dynamic_lookup",
                ],
            )?;
            build_x86_64("dlopener", DLOPEN_C, &[])
        })
        .clone()
}

pub const UNLOADABLE_C: &str = r#"
#include <stdio.h>

__attribute__((constructor)) static void hi(void) { printf("plugin constructor\n"); }
/* Registered with `__cxa_atexit` against this image's `__dso_handle`. */
__attribute__((destructor)) static void bye(void) { printf("plugin destructor\n"); }

int plugin_value(void) { return 7; }
"#;

/// Opens [`UNLOADABLE_C`] twice and closes it three times. Stdout is a pipe, so
/// every line is buffered until exit: the destructors' lines appear only if the
/// flush runs after them.
pub const DLCLOSE_C: &str = r#"
#include <dlfcn.h>
#include <stdio.h>

__attribute__((destructor)) static void late(void) { printf("main destructor\n"); }

int main(void) {
    void *a = dlopen("libunloadable.dylib", RTLD_NOW);
    void *b = dlopen("libunloadable.dylib", RTLD_NOW);
    printf("same=%d\n", a == b);
    int (*value)(void) = (int (*)(void))dlsym(a, "plugin_value");
    printf("value=%d\n", value());
    printf("close1=%d\n", dlclose(a));
    printf("close2=%d\n", dlclose(b));
    printf("close3=%d\n", dlclose(b));
    void *c = dlopen("libunloadable.dylib", RTLD_NOW);
    printf("reopened=%d\n", c != NULL);
    return 0;
}
"#;

pub fn dlclose_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            build_x86_64(
                "libunloadable.dylib",
                UNLOADABLE_C,
                &["-dynamiclib", "-install_name", "@rpath/libunloadable.dylib"],
            )?;
            build_x86_64("dlcloser", DLCLOSE_C, &[])
        })
        .clone()
}

pub const OBJC_PLUGIN_M: &str = r#"
#import <Foundation/Foundation.h>
#include <stdio.h>

@interface Plugin : NSObject { int count; }
+ (void)load;
+ (int)greet;
- (int)bump;
@end

@implementation Plugin
+ (void)load { puts("plugin +load"); }
+ (int)greet { return 41; }
- (int)bump { count += 1; return count; }
@end

__attribute__((constructor)) static void plugin_init(void) { puts("plugin ctor"); }

int plugin_run(void) {
    Plugin *p = [[Plugin alloc] init];
    int n = [Plugin greet] + [p bump];
    NSString *s = [NSString stringWithUTF8String:"twelve"];
    return n + (int)[s length];
}
"#;

/// The program that loads [`OBJC_PLUGIN_M`] and calls into it.
pub const OBJC_DLOPEN_M: &str = r#"
#import <Foundation/Foundation.h>
#include <dlfcn.h>
#include <stdio.h>

/* The program declares a class too, so the loaded image's registration has to
   *extend* an existing runtime rather than build one. */
@interface Host : NSObject
+ (int)base;
@end
@implementation Host
+ (int)base { return 100; }
@end

int main(void) {
    printf("host=%d\n", [Host base]);
    void *h = dlopen("@executable_path/libobjcplugin.dylib", RTLD_NOW);
    if (!h) { printf("dlopen failed: %s\n", dlerror()); return 1; }
    int (*run)(void) = (int (*)(void))dlsym(h, "plugin_run");
    if (!run) { printf("dlsym failed: %s\n", dlerror()); return 2; }
    printf("plugin=%d\n", run());
    return 0;
}
"#;

/// Build [`OBJC_DLOPEN_M`] and its plugin beside it, or `None` if this host
/// cannot.
pub fn objc_dlopen_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            build_x86_64(
                "libobjcplugin.dylib",
                OBJC_PLUGIN_M,
                &[
                    "-x",
                    "objective-c",
                    "-framework",
                    "Foundation",
                    "-dynamiclib",
                    "-install_name",
                    "@rpath/libobjcplugin.dylib",
                ],
            )?;
            build_objc("objcdlopener", OBJC_DLOPEN_M)
        })
        .clone()
}

/// Run an x86-64 guest program under the driver, returning `(status, stdout, stderr)`.
/// through [`run_guest_with`] directly.
pub fn run_guest(path: &str, args: &[&str]) -> (Option<i32>, String, String) {
    run_guest_with(&["--emulated"], path, args)
}

pub fn run_guest_env(
    env: &[(&str, &str)],
    path: &str,
    args: &[&str],
) -> (Option<i32>, String, String) {
    let mut command = driver_command();
    command.arg("run").arg("--emulated").arg(path).args(args);
    // After the isolation `driver_command` set, so that a test may still name a
    // prefix of its own.
    for (key, value) in env {
        command.env(key, value);
    }
    let out = command.output().expect("running the driver");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `path` as a guest without a prefix spells it.
pub fn guest_spelling(path: &std::path::Path) -> String {
    let path = libc::os::fs::absolute(path).expect("an absolute path");
    prefix::ns::mount::Table::unrooted()
        .to_guest(&path)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

pub fn driver() -> &'static str {
    env!("CARGO_BIN_EXE_rosemary")
}

pub fn test_prefix() -> String {
    let name = std::path::Path::new(driver())
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "rosemary".to_string());
    std::env::temp_dir()
        .join(format!("rosemary-test-prefix-{name}"))
        .to_string_lossy()
        .into_owned()
}

/// A prefix whose Darwin base is `arch`'s, for a guest that needs an image out
/// of it, or `None` where that base is not cached: a test does not download one.
pub fn prefix_with_base(arch: &str) -> Option<String> {
    let directory = format!("{}-{arch}", test_prefix());
    let created = driver_command()
        .args(["prefix", "create", &directory, "--arch", arch])
        .output()
        .expect("running the driver");
    created.status.success().then_some(directory)
}

/// [`Command`] for the driver, isolated from this user's prefix.
pub fn driver_command() -> Command {
    let mut command = Command::new(driver());
    command.env("ROSEMARY_PREFIX", test_prefix());
    // A test must never download a Darwin base, nor wait on a dialog asking
    // whether to: the prefix is made without one.
    command.env("ROSEMARY_PREFIX_SETUP", "fail");
    // Nor read or write the user's code cache, nor start a background build.
    command.env("ROSEMARY_AOT_CACHE", "off");
    command
}

pub fn run_guest_with(flags: &[&str], path: &str, args: &[&str]) -> (Option<i32>, String, String) {
    let out = driver_command()
        .arg("run")
        .args(flags)
        .arg(path)
        .args(args)
        .output()
        .expect("running the driver");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Whether `path` is one of a Mac's own programs, which this host can run.
pub fn host_macho(path: &str) -> bool {
    // Wine shows a Mac's files and starts its programs, and never sees them end.
    if cfg!(windows) {
        return false;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let Some(magic) = bytes.get(..4) else {
        return false;
    };
    let magic = u32::from_be_bytes([magic[0], magic[1], magic[2], magic[3]]);
    matches!(
        magic,
        // Thin, 32- and 64-bit, either endianness...
        0xfeed_face | 0xcefa_edfe | 0xfeed_facf | 0xcffa_edfe
        // ...and fat, likewise.
        | 0xcafe_babe | 0xbeba_feca | 0xcafe_babf | 0xbfba_feca
    )
}

pub const APPKIT_M: &str = r####"
#import <Cocoa/Cocoa.h>
#import <objc/runtime.h>
#include <stdio.h>

@interface RosemaryDelegate : NSObject
@property (nonatomic, assign) int launches;
@end

@implementation RosemaryDelegate
- (void)applicationWillFinishLaunching:(NSNotification *)note {
    printf("will %s\n", [[note name] UTF8String]);
}
- (void)applicationDidFinishLaunching:(NSNotification *)note {
    printf("did %s\n", [[note name] UTF8String]);
    printf("delegate is self %d\n", [NSApp delegate] == self);

    unsigned int count = 0;
    objc_property_t *properties = class_copyPropertyList([self class], &count);
    printf("properties %u\n", count);
    for (unsigned int i = 0; i < count; i++) {
        printf("property %s %s\n",
               property_getName(properties[i]),
               property_getAttributes(properties[i]));
        unsigned int fields = 0;
        objc_property_attribute_t *list =
            property_copyAttributeList(properties[i], &fields);
        printf("attributes %u first %s=%s\n", fields, list[0].name, list[0].value);
        free(list);
    }
    free(properties);

    fflush(stdout);
    [NSApp stop:nil];
}
@end

int main(int argc, const char *argv[]) {
    return NSApplicationMain(argc, argv);
}
"####;

pub const MAIN_NIB: &str = r####"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
	<key>$archiver</key>
	<string>NSKeyedArchiver</string>
	<key>$objects</key>
	<array>
		<string>$null</string>
		<dict>
			<key>$class</key><dict><key>CF$UID</key><integer>8</integer></dict>
			<key>NSConnections</key><dict><key>CF$UID</key><integer>4</integer></dict>
			<key>NSRoot</key><dict><key>CF$UID</key><integer>2</integer></dict>
		</dict>
		<dict>
			<key>$class</key><dict><key>CF$UID</key><integer>9</integer></dict>
			<key>NSClassName</key><dict><key>CF$UID</key><integer>3</integer></dict>
		</dict>
		<string>NSApplication</string>
		<dict>
			<key>$class</key><dict><key>CF$UID</key><integer>10</integer></dict>
			<key>NS.objects</key>
			<array><dict><key>CF$UID</key><integer>5</integer></dict></array>
		</dict>
		<dict>
			<key>$class</key><dict><key>CF$UID</key><integer>11</integer></dict>
			<key>NSSource</key><dict><key>CF$UID</key><integer>2</integer></dict>
			<key>NSDestination</key><dict><key>CF$UID</key><integer>6</integer></dict>
			<key>NSLabel</key><dict><key>CF$UID</key><integer>7</integer></dict>
		</dict>
		<dict>
			<key>$class</key><dict><key>CF$UID</key><integer>9</integer></dict>
			<key>NSClassName</key><dict><key>CF$UID</key><integer>12</integer></dict>
		</dict>
		<string>delegate</string>
		<dict>
			<key>$classes</key><array><string>NSIBObjectData</string></array>
			<key>$classname</key><string>NSIBObjectData</string>
		</dict>
		<dict>
			<key>$classes</key><array><string>NSCustomObject</string></array>
			<key>$classname</key><string>NSCustomObject</string>
		</dict>
		<dict>
			<key>$classes</key><array><string>NSMutableArray</string><string>NSArray</string></array>
			<key>$classname</key><string>NSMutableArray</string>
		</dict>
		<dict>
			<key>$classes</key><array><string>NSNibOutletConnector</string></array>
			<key>$classname</key><string>NSNibOutletConnector</string>
		</dict>
		<string>RosemaryDelegate</string>
	</array>
	<key>$top</key>
	<dict>
		<key>IB.objectdata</key><dict><key>CF$UID</key><integer>1</integer></dict>
	</dict>
	<key>$version</key>
	<integer>100000</integer>
</dict>
</plist>
"####;

pub fn build_app(name: &str, source: &str, info: &str, nib: Option<&str>) -> Option<String> {
    if !can_build_x86_64() {
        return None;
    }
    let app = fixture_dir().join(format!("{name}.app"));
    let contents = app.join("Contents");
    let resources = contents.join("Resources");
    std::fs::create_dir_all(contents.join("MacOS")).ok()?;
    std::fs::create_dir_all(&resources).ok()?;
    std::fs::write(contents.join("Info.plist"), info).ok()?;
    if let Some(nib) = nib {
        std::fs::write(resources.join("MainMenu.nib"), nib).ok()?;
    }

    let src = fixture_dir().join(format!("{name}.m"));
    std::fs::write(&src, source).ok()?;
    let out = contents.join("MacOS").join(name);
    let status = Command::new("cc")
        .args([
            "-arch",
            "x86_64",
            "-x",
            "objective-c",
            "-framework",
            "Cocoa",
        ])
        .arg("-o")
        .arg(&out)
        .arg(&src)
        .status()
        .ok()?;
    status.success().then(|| out.to_string_lossy().into_owned())
}

/// Build [`APPKIT_M`] into a `.app` whose `Info.plist` names the nib, or `None`
/// if this host cannot.
pub fn appkit_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            build_app(
                "appkitmain",
                APPKIT_M,
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
	<key>CFBundleExecutable</key><string>appkitmain</string>
	<key>CFBundleIdentifier</key><string>org.rosemary.appkitmain</string>
	<key>NSPrincipalClass</key><string>NSApplication</string>
	<key>NSMainNibFile</key><string>MainMenu</string>
</dict>
</plist>
"#,
                Some(MAIN_NIB),
            )
        })
        .clone()
}

pub const GLOBALS_C: &str = r#"
#include <CoreFoundation/CoreFoundation.h>
#include <stdio.h>

int main(void) {
    printf("mode %ld\n", (long)CFStringGetLength(kCFRunLoopDefaultMode));
    printf("common %ld\n", (long)CFStringGetLength(kCFRunLoopCommonModes));
    printf("null allocator %d\n", kCFAllocatorDefault == NULL);
    CFStringRef made =
        CFStringCreateWithCString(kCFAllocatorDefault, "abc", kCFStringEncodingUTF8);
    printf("made %ld\n", (long)CFStringGetLength(made));
    CFRelease(made);
    return 0;
}
"#;

pub fn globals_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("cfglobals", GLOBALS_C, &["-framework", "CoreFoundation"]))
        .clone()
}

/// Skip the calling test with an explanatory note.
#[macro_export]
macro_rules! skip {
    ($($arg:tt)*) => {{
        eprintln!("skipping {}: {}", module_path!(), format!($($arg)*));
        return;
    }};
}

pub mod steam {
    use std::path::{Path, PathBuf};

    /// The generator's output, or `None` when this checkout has not generated
    /// it - it is derived from headers Valve ships and is not checked in.
    pub fn generated() -> Option<PathBuf> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tools/steamclient/generated")
            .canonicalize()
            .ok()?;
        (dir.join("steamclient_dispatch.bin").exists()
            && dir.join("steamclient.dylib").exists()
            && dir.join("steamclient_methods.h").exists())
        .then_some(dir)
    }

    /// The dispatch id the generator gave `name`, read from the header the
    /// guest half compiles against rather than assumed.
    pub fn method_id(header: &str, name: &str) -> u32 {
        let needle = format!("STEAM_METHOD_{name} = ");
        let line = header
            .lines()
            .find(|l| l.trim_start().starts_with(&needle))
            .unwrap_or_else(|| panic!("no dispatch id for {name}"));
        line.trim_start()[needle.len()..]
            .trim_end_matches(',')
            .parse()
            .expect("dispatch id")
    }

    /// One call, as the generated dylib makes it.
    pub fn call(id: u32, params: &mut [u8]) -> i32 {
        // SAFETY: each caller builds the packed struct `id` names, laid out as
        // the manifest records it.
        unsafe { rosemary::steam::dispatch(id, params.as_mut_ptr().cast()) }
    }

    /// The interface pointer every params struct starts with, and the rest of
    /// the struct after it.
    pub fn params_with(iface: *mut std::ffi::c_void, rest: &[u8]) -> Vec<u8> {
        let mut buf = (iface as usize as u64).to_le_bytes().to_vec();
        buf.extend_from_slice(rest);
        buf
    }

    /// `CreateInterface(version)`, through the bridge.
    pub fn create_interface(version: &str) -> (*mut std::ffi::c_void, i32) {
        let name = std::ffi::CString::new(version).unwrap();
        let mut code: i32 = -1;
        let mut params = Vec::new();
        params.extend((name.as_ptr() as usize as u64).to_le_bytes());
        params.extend((&mut code as *mut i32 as usize as u64).to_le_bytes());
        params.extend(0u64.to_le_bytes());
        // 2 is `create_interface` in the generator's `BUILTIN_DISPATCH`.
        assert_eq!(
            call(2, &mut params),
            0,
            "CreateInterface({version}) was refused"
        );
        let found = u64::from_le_bytes(params[16..24].try_into().unwrap());
        (found as *mut std::ffi::c_void, code)
    }
}

/// A JIT's call-site patch, as Mono makes one: code emitted into a `MAP_JIT`
/// arena calls one stub, runs, and is then rewritten in place to call another -
/// once by a store from guest code and once by a host `memcpy` - with a new
/// function emitted beside it on the same page in between.
pub const PATCHED_CALL_C: &str = r#"
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>

typedef int (*fn)(void);

static void emit_ret(uint8_t *at, int value) {
    at[0] = 0xb8; /* mov eax, imm32 */
    memcpy(at + 1, &value, 4);
    at[5] = 0xc3; /* ret */
}

static int32_t rel(uint8_t *site, uint8_t *target) {
    return (int32_t)(target - (site + 5));
}

/* `volatile` so the store is a store the lifted code makes, not one folded
   into a memcpy the compiler chose. */
static void patch(uint8_t *site, uint8_t *target) {
    volatile int32_t *imm = (volatile int32_t *)(site + 1);
    *imm = rel(site, target);
}

int main(void) {
    uint8_t *code = mmap(NULL, 0x10000, PROT_READ | PROT_WRITE | PROT_EXEC,
                         MAP_PRIVATE | MAP_ANON | MAP_JIT, -1, 0);
    if (code == MAP_FAILED) {
        perror("mmap");
        return 1;
    }
    uint8_t *caller = code, *a = code + 0x100, *b = code + 0x200, *c = code + 0x300;
    emit_ret(a, 1);
    emit_ret(b, 2);
    caller[0] = 0xe8; /* call rel32 */
    int32_t r = rel(caller, a);
    memcpy(caller + 1, &r, 4);
    caller[5] = 0xc3;

    fn call = (fn)caller;
    int before = 0;
    for (int i = 0; i < 3; i++) before += call();

    /* New code beside the old, on the same page: must not disturb it. */
    emit_ret(c, 3);
    int beside = call() + ((fn)c)();

    patch(caller, b);
    int after = 0;
    for (int i = 0; i < 3; i++) after += call();

    r = rel(caller, c);
    memcpy(caller + 1, &r, 4);
    int again = call();

    printf("before %d beside %d after %d again %d\n", before, beside, after, again);
    return 0;
}
"#;

/// Build [`PATCHED_CALL_C`], or `None` if this host cannot.
pub fn patched_call_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("patched_call", PATCHED_CALL_C, &["-O1"]))
        .clone()
}
