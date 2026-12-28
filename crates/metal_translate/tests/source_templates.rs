//! The C++ templates shader generators such as ANGLE lean on: each shader is
//! compared with the one a programmer would write without them.

use metal_translate::{TargetProfile, translate_msl};

fn words(source: &str) -> Vec<u32> {
    let translated = translate_msl(source, &TargetProfile::vulkan_1_3())
        .unwrap_or_else(|error| panic!("{error}\n{source}"));
    translated.entries[0].words.clone()
}

fn error(source: &str) -> String {
    translate_msl(source, &TargetProfile::vulkan_1_3())
        .unwrap_err()
        .to_string()
}

#[test]
fn template_arguments_are_deduced_through_vectors_and_matrices() {
    let source = |call: &str| {
        format!(
            "template <typename T, int N> T scaled(metal::vec<T, N> v) {{ return v.x * T(N); }}
            float scaled_plain(float3 v) {{ return v.x * 3.0; }}
            template <typename T, int C, int R>
            metal::vec<T, R> middle(metal::matrix<T, C, R> m) {{ return m[1]; }}
            float2 middle_plain(float3x2 m) {{ return m[1]; }}
            fragment float4 probe(float4 at [[position]]) {{
                float3x2 m = float3x2(at.xy, at.yz, at.zw);
                return {call};
            }}"
        )
    };
    assert_eq!(
        words(&source("float4(scaled(at.xyz), middle(m), 1.0)")),
        words(&source(
            "float4(scaled_plain(at.xyz), middle_plain(m), 1.0)"
        ))
    );
}

#[test]
fn a_default_type_argument_depends_on_the_deduced_ones() {
    let generic = "template <typename X, typename Y,
            typename Z = metal::conditional_t<metal::is_scalar_v<Y>, X, Y>>
        Z add(X x, Y y) {
            using U = metal::make_unsigned_t<Z>;
            return as_type<Z>(U(Z(x)) + U(Z(y)));
        }
        fragment int4 probe(float4 at [[position]]) { return add(int(at.x), int4(1, 2, 3, 4)); }";
    let plain = "int4 add(int x, int4 y) { return as_type<int4>(uint4(int4(x)) + uint4(int4(y))); }
        fragment int4 probe(float4 at [[position]]) { return add(int(at.x), int4(1, 2, 3, 4)); }";
    assert_eq!(words(generic), words(plain));
}

#[test]
fn the_more_specialized_template_is_called() {
    let source = |name: &str| {
        format!(
            "template <typename T> float rank(T a) {{ return 1.0; }}
            template <typename T, int N> float rank(metal::vec<T, N> a) {{ return 2.0; }}
            template <typename T> float rank(metal::vec<T, 3> a) {{ return 3.0; }}
            float one(float a) {{ return 1.0; }}
            float two(float2 a) {{ return 2.0; }}
            float three(float3 a) {{ return 3.0; }}
            fragment float4 probe(float4 at [[position]]) {{ return {name}; }}"
        )
    };
    assert_eq!(
        words(&source(
            "float4(rank(at.x), rank(at.xy), rank(at.xyz), 1.0)"
        )),
        words(&source("float4(one(at.x), two(at.xy), three(at.xyz), 1.0)"))
    );
}

#[test]
fn numeric_limits_apply_to_each_lane() {
    let source = |limit: &str| {
        format!("fragment int4 probe(float4 at [[position]]) {{ return max(int4(at), {limit}); }}")
    };
    assert_eq!(
        words(&source("metal::numeric_limits<int4>::min()")),
        words(&source("int4(metal::numeric_limits<int>::min())"))
    );
}

/// The shader's instructions, less the branches and labels between them, with
/// its values numbered in the order they appear.
fn straight_line(source: &str) -> Vec<Vec<usize>> {
    const HEADER_WORDS: usize = 5;
    const FUNCTION: u32 = 54;
    const LABEL: u32 = 248;
    const BRANCH: u32 = 249;
    let words = words(source);
    let mut seen = Vec::new();
    let mut instructions = Vec::new();
    let mut at = HEADER_WORDS;
    let mut in_function = false;
    while at < words.len() {
        let (length, opcode) = ((words[at] >> 16) as usize, words[at] & 0xffff);
        in_function |= opcode == FUNCTION;
        if in_function && opcode != LABEL && opcode != BRANCH {
            let mut instruction = vec![opcode as usize];
            for word in &words[at + 1..at + length] {
                let number = seen.iter().position(|seen| seen == word);
                instruction.push(number.unwrap_or(seen.len()));
                if number.is_none() {
                    seen.push(*word);
                }
            }
            instructions.push(instruction);
        }
        at += length;
    }
    instructions
}

/// What a generator passes for an `out` or `inout` argument.
const INOUT: &str = "template <typename T> struct InOut {
        T mTemp;
        thread T &mDest;
        ~InOut() { mDest = mTemp; }
        InOut(thread T &dest) : mTemp(dest), mDest(dest) {}
        operator thread T &() thread { return mTemp; }
    };
    template <typename T> InOut<T> inout(thread T &dest) { return InOut<T>(dest); }
    void change(thread float &a, thread float &b) { a += 1.0; b = a * 2.0; }";

#[test]
fn an_inout_temporary_copies_back_when_the_call_ends() {
    let wrapped = format!(
        "{INOUT}
        fragment float4 probe(float4 at [[position]]) {{
            float x = at.x;
            change(inout(x), inout(x));
            return float4(x);
        }}"
    );
    // Destruction is in reverse, so the first argument's copy is stored last.
    let plain = format!(
        "{INOUT}
        fragment float4 probe(float4 at [[position]]) {{
            float x = at.x;
            float first = x;
            float second = x;
            change(first, second);
            x = second;
            x = first;
            return float4(x);
        }}"
    );
    assert_eq!(straight_line(&wrapped), straight_line(&plain));
}

#[test]
fn a_temporary_in_a_skipped_operand_is_refused() {
    let source = format!(
        "{INOUT}
        bool test(thread float &a) {{ a += 1.0; return a > 2.0; }}
        fragment float4 probe(float4 at [[position]]) {{
            float x = at.x;
            bool both = at.y > 1.0 && test(inout(x));
            return float4(x, both ? 1.0 : 0.0, 0.0, 1.0);
        }}"
    );
    assert!(error(&source).contains("conditionally evaluated"));
}

const ENVIRONMENT: &str = "template <typename T> struct Env {
        thread T *texture;
        thread metal::sampler *sampler;
    };
    struct Envs { metal::array<Env<metal::texture2d<float>>, 2> slots; };
    template <typename T> thread T *address(thread T &ref) { return &ref; }
    template <typename T> auto look(thread Env<metal::texture2d<T>> &env, float2 at) {
        return env.texture->sample(*env.sampler, at);
    }";

#[test]
fn texture_pointers_assigned_after_declaration_name_their_textures() {
    let bundled = format!(
        "{ENVIRONMENT}
        fragment float4 probe(metal::array<metal::texture2d<float>, 2> t [[texture(3)]],
            sampler s [[sampler(0)]], float4 at [[position]]) {{
            Envs envs;
            envs.slots[0].texture = address(t[0]);
            envs.slots[0].sampler = address(s);
            envs.slots[1].texture = address(t[1]);
            envs.slots[1].sampler = &s;
            return look(envs.slots[1], at.xy);
        }}"
    );
    let translated = translate_msl(&bundled, &TargetProfile::vulkan_1_3()).unwrap();
    let textures: Vec<_> = translated.entries[0]
        .resources
        .iter()
        .map(|binding| binding.metal_index)
        .collect();
    assert!(textures.contains(&4), "{textures:?}");
}

#[test]
fn a_texture_pointer_assigned_on_one_path_is_refused() {
    let source = format!(
        "{ENVIRONMENT}
        fragment float4 probe(texture2d<float> a [[texture(0)]], texture2d<float> b [[texture(1)]],
            sampler s [[sampler(0)]], float4 at [[position]]) {{
            Env<metal::texture2d<float>> env;
            env.sampler = &s;
            env.texture = &a;
            if (at.x > 1.0) {{ env.texture = &b; }}
            return look(env, at.xy);
        }}"
    );
    assert!(error(&source).contains("only some paths"));
}

#[test]
fn an_operand_calling_a_function_that_writes_is_evaluated_only_when_reached() {
    let source = |condition: &str| {
        format!(
            "bool bump(thread float &x) {{ x += 1.0; return x > 1.0; }}
            fragment float4 probe(float4 at [[position]]) {{
                float x = at.x;
                bool result = at.y > 1.0;
                {condition}
                return float4(x, result ? 1.0 : 0.0, 0.0, 1.0);
            }}"
        )
    };
    let words = words(&source("result = result && bump(x);"));
    let branches = |words: &[u32]| {
        const BRANCH_CONDITIONAL: u32 = 250;
        let mut at = 5;
        let mut count = 0;
        while at < words.len() {
            count += usize::from(words[at] & 0xffff == BRANCH_CONDITIONAL);
            at += (words[at] >> 16) as usize;
        }
        count
    };
    assert_eq!(branches(&words), 1);
}
