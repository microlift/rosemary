use test::{black_box, Bencher};

use crate::PosixRegexBuilder;

const PATTERN: &[u8] = br"^([[:alpha:]]+)[[:space:]]+([[:digit:]]+)$";
const INPUT: &[u8] = b"rosemary 42";
const LOG_PATTERN: &[u8] = br"(INFO|WARN|ERROR)[[:space:]]+([[:alpha:]_][[:alnum:]_-]*)[[:space:]]+([[:digit:]]+)[[:space:]]+([[:alpha:]]+)";
const LOG_CORPUS: &[u8] = b"\
INFO worker_01 42 ready
WARN worker_02 7 retrying
ERROR worker_03 503 failed
INFO scheduler 18 running
WARN cache_01 12 stale
";

#[bench]
fn compile_pattern(b: &mut Bencher) {
    b.iter(|| {
        let regex = PosixRegexBuilder::new(black_box(PATTERN))
            .with_default_classes()
            .extended(true)
            .compile()
            .unwrap();
        black_box(regex);
    });
}

#[bench]
fn match_pattern(b: &mut Bencher) {
    let regex = PosixRegexBuilder::new(PATTERN)
        .with_default_classes()
        .extended(true)
        .compile()
        .unwrap();

    b.iter(|| {
        black_box(regex.matches(black_box(INPUT), Some(1)));
    });
}

#[bench]
fn match_structured_log_corpus(b: &mut Bencher) {
    let regex = PosixRegexBuilder::new(LOG_PATTERN)
        .with_default_classes()
        .extended(true)
        .compile()
        .unwrap();

    b.iter(|| {
        black_box(regex.matches(black_box(LOG_CORPUS), Some(5)));
    });
}
