//! What Apple's GPU driver does for programs older than its hardware, which it
//! decides from the main executable - this runtime's, not the guest's. See
//! `rosemary::compat`.
#![cfg(target_os = "macos")]

mod common;

/// Draws a surface's depth with one program, then the same surface with another
/// that computes the same position, and counts the samples that agree.
const TWO_PASSES: &str = r##"
#define GL_SILENCE_DEPRECATION
#include <OpenGL/OpenGL.h>
#include <OpenGL/gl.h>
#include <OpenGL/glext.h>
#include <stdio.h>
#include <string.h>

#define CHECK(test) do { if (!(test)) { printf("line %d: %s\n", __LINE__, #test); return 1; } } while (0)
#define SIZE 256
#define CELLS 40

#define HEAD "#version 120\nuniform vec4 m[4];\nuniform vec4 sway;\n"
#define POSITION \
    "vec4 p = gl_Vertex;\n" \
    "p.xyz += sway.xyz * sin(p.yzx * sway.w + sway.x);\n" \
    "vec4 w = m[0] * p.x + m[1] * p.y + m[2] * p.z + m[3];\n"

static const char *depth_shaders[] = {
    HEAD "void main() {" POSITION "gl_Position = w; }",
    "#version 120\nvoid main() { gl_FragColor = vec4(1.0); }",
};
// Terms it shares with the position tempt the compiler to contract both.
static const char *light_shaders[] = {
    HEAD "varying vec3 lit;\nvoid main() {" POSITION
    "vec3 l = m[0].xyz * p.x + m[1].xyz * p.y;\n"
    "lit = l * inversesqrt(dot(l, l)) + m[2].xyz * p.z; gl_Position = w; }",
    "#version 120\nvarying vec3 lit;\nvoid main() { gl_FragColor = vec4(lit, 1.0); }",
};

static GLuint link(const char **sources) {
    GLuint program = glCreateProgram();
    for (int i = 0; i < 2; i++) {
        GLuint shader = glCreateShader(i ? GL_FRAGMENT_SHADER : GL_VERTEX_SHADER);
        glShaderSource(shader, 1, &sources[i], NULL);
        glCompileShader(shader);
        glAttachShader(program, shader);
    }
    glLinkProgram(program);
    GLint linked = 0;
    glGetProgramiv(program, GL_LINK_STATUS, &linked);
    return linked ? program : 0;
}

static void draw(GLuint program) {
    static const GLfloat matrix[16] = {
        .731f, .127f, .0913f, .213f, -.1931f, .877f, .1371f, .1177f,
        .0831f, -.219f, .317f, .0719f, .0171f, -.0233f, .1f, 1.37f,
    };
    static const GLfloat sway[4] = {.137f, .0913f, .171f, 3.7f};
    static const int corners[6][2] = {{0, 0}, {1, 0}, {0, 1}, {1, 0}, {1, 1}, {0, 1}};
    glUseProgram(program);
    glUniform4fv(glGetUniformLocation(program, "m"), 4, matrix);
    glUniform4fv(glGetUniformLocation(program, "sway"), 1, sway);
    glBegin(GL_TRIANGLES);
    for (int i = 0; i < CELLS * CELLS * 6; i++) {
        float x = (i / 6 % CELLS + corners[i % 6][0]) * 2.f / CELLS - 1;
        float y = (i / 6 / CELLS + corners[i % 6][1]) * 2.f / CELLS - 1;
        glVertex3f(x, y, x * y * .37f);
    }
    glEnd();
}

static GLuint samples(GLuint program) {
    GLuint query, passed = 0;
    glGenQueries(1, &query);
    glBeginQuery(GL_SAMPLES_PASSED, query);
    draw(program);
    glEndQuery(GL_SAMPLES_PASSED);
    glGetQueryObjectuiv(query, GL_QUERY_RESULT, &passed);
    return passed;
}

static void attach(GLenum format, GLenum attachment) {
    GLuint buffer;
    glGenRenderbuffersEXT(1, &buffer);
    glBindRenderbufferEXT(GL_RENDERBUFFER_EXT, buffer);
    glRenderbufferStorageEXT(GL_RENDERBUFFER_EXT, format, SIZE, SIZE);
    glFramebufferRenderbufferEXT(GL_FRAMEBUFFER_EXT, attachment, GL_RENDERBUFFER_EXT, buffer);
}

int main(void) {
    CGLPixelFormatAttribute attributes[] = {
        kCGLPFAAccelerated, kCGLPFADepthSize, (CGLPixelFormatAttribute)24, 0
    };
    CGLPixelFormatObj pixel_format = NULL;
    GLint count;
    CGLContextObj context;
    CGLChoosePixelFormat(attributes, &pixel_format, &count);
    if (!pixel_format) { puts("no apple gpu"); return 0; }
    CHECK(CGLCreateContext(pixel_format, NULL, &context) == kCGLNoError);
    CGLSetCurrentContext(context);
    if (strncmp((const char *)glGetString(GL_RENDERER), "Apple M", 7)) { puts("no apple gpu"); return 0; }

    GLuint framebuffer;
    glGenFramebuffersEXT(1, &framebuffer);
    glBindFramebufferEXT(GL_FRAMEBUFFER_EXT, framebuffer);
    attach(GL_RGBA8, GL_COLOR_ATTACHMENT0_EXT);
    attach(GL_DEPTH_COMPONENT24, GL_DEPTH_ATTACHMENT_EXT);
    CHECK(glCheckFramebufferStatusEXT(GL_FRAMEBUFFER_EXT) == GL_FRAMEBUFFER_COMPLETE_EXT);
    glViewport(0, 0, SIZE, SIZE);
    glClear(GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT);
    glEnable(GL_DEPTH_TEST);

    GLuint depth = link(depth_shaders), light = link(light_shaders);
    CHECK(depth && light);
    draw(depth);
    glDepthFunc(GL_EQUAL);
    GLuint visible = samples(depth), lit = samples(light);
    CHECK(glGetError() == GL_NO_ERROR);
    CHECK(visible > 0);
    puts(lit == visible ? "passes agree" : "passes disagree");
    return 0;
}
"##;

#[test]
fn an_old_programs_passes_agree_on_depth() {
    let options = ["-framework", "OpenGL", "-mmacosx-version-min=10.9"];
    let Some(path) = common::build_x86_64("gpu_compat_passes", TWO_PASSES, &options) else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = common::run_guest_env(&[("ROSEMARY_PREFIX", "off")], &path, &[]);
    assert_eq!(status, Some(0), "stdout: {out}\nstderr: {err}");
    if out == "no apple gpu\n" {
        skip!("the driver's compatibility options are Apple silicon's")
    }
    assert_eq!(out, "passes agree\n", "stderr: {err}");
}

/// Runs its argument, or with none says whether the option is set.
const OPTION: &str = r#"
#include <crt_externs.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/wait.h>

int main(int argc, char **argv) {
    const char *option = getenv("MTL_COMPAT_INVARIANT");
    printf("%s\n", option ? option : "unset");
    fflush(stdout);
    if (argc < 2) return 0;
    pid_t pid;
    int status;
    if (posix_spawn(&pid, argv[1], NULL, NULL, argv + 1, *_NSGetEnviron())) return 1;
    return waitpid(pid, &status, 0) == pid ? WEXITSTATUS(status) : 2;
}
"#;

fn option_fixture(name: &str, min_os: &str) -> Option<String> {
    let min_os = format!("-mmacosx-version-min={min_os}");
    common::build_x86_64(name, OPTION, &[&min_os])
}

#[test]
fn driver_options_follow_the_program_not_its_parent() {
    let (Some(old), Some(new)) = (
        option_fixture("gpu_compat_old", "10.15.3"),
        option_fixture("gpu_compat_new", "10.15.4"),
    ) else {
        skip!("cannot build x86_64 fixtures")
    };
    let run = |env: &[(&str, &str)], path: &str, args: &[&str]| {
        let env = [&[("ROSEMARY_PREFIX", "off")], env].concat();
        let (status, out, err) = common::run_guest_env(&env, path, args);
        assert_eq!(status, Some(0), "stdout: {out}\nstderr: {err}");
        out
    };
    assert_eq!(run(&[], &old, &[&new]), "1\nunset\n");
    assert_eq!(run(&[], &new, &[&old]), "unset\n1\n");
    // The user's own choice is theirs, and is inherited like any variable.
    let chosen = [("MTL_COMPAT_INVARIANT", "0")];
    assert_eq!(run(&chosen, &old, &[&new]), "0\n0\n");
}
